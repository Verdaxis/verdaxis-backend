//! One optional observation in an already scheduled buyer brief. Settlement
//! records tell us when volume was recorded, never when a ship called. A
//! calendar ask says nothing about monthly lifts or a supplier commitment.
use super::ReactorSettings;
use crate::{
    ApiError, AppState, ProductPolicy,
    desk::{
        DeskActor, DeskRole, amounts, artifacts::AnnualAvailability, feed, profile,
        tools::market::OfferSearch,
    },
    market::visibility::{
        OrderQuery, PublicOrderFilters, TradeEvidenceFilters, VisibilityClock, bind_order_query,
        bind_trade_query, order_query_sql, trade_query_sql,
    },
    market_matching::{DEMO_ACTIVITY_BUYER_ORG_ID, DEMO_ACTIVITY_SELLER_ORG_ID},
};
use chrono::{DateTime, Datelike, Months, Utc};
use rust_decimal::Decimal;
use serde_json::{Value, json};
use sqlx::{
    Connection, PgConnection, Row,
    postgres::{PgArguments, PgRow},
    query::Query,
};
use uuid::Uuid;

const DEMO_ORGS: [Uuid; 2] = [DEMO_ACTIVITY_BUYER_ORG_ID, DEMO_ACTIVITY_SELLER_ORG_ID];
const MAX_AGE_MINUTES: i32 = 24 * 60;

fn quote_age(profile: &Value) -> Result<i32, ApiError> {
    let age = profile::procurement_preferences(profile)?.max_quote_age_minutes;
    Ok(age.map_or(MAX_AGE_MINUTES, |minutes| {
        (minutes as i32).min(MAX_AGE_MINUTES)
    }))
}

fn supported(product: &ProductPolicy) -> bool {
    product.execution_mode == "ORDERBOOK" && product.qualification_profile == "scalar"
}

/// Compare the coming full calendar window with the last twelve *complete*
/// months. Never extrapolate from this month or count the payment twice.
struct Period {
    start: DateTime<Utc>,
    end: DateTime<Utc>,
    recent: DateTime<Utc>,
    window: String,
}

fn period(now: DateTime<Utc>) -> Option<Period> {
    let end = now
        .date_naive()
        .with_day(1)?
        .and_hms_opt(0, 0, 0)?
        .and_utc();
    let year = now.year().checked_add(1)?;
    (1..=9999).contains(&year).then_some(Period {
        start: end.checked_sub_months(Months::new(12))?,
        recent: end.checked_sub_months(Months::new(3))?,
        end,
        window: format!("{year:04}-CAL"),
    })
}

// The shared trade relation checks the immutable catalog snapshot. Its time
// filters use confirmation, so apply our date bounds here on delivery. Cap
// the input and suppress the comparison entirely on overflow. IN preserves
// one row per trade even for duplicate values in an old preferences list.
const HISTORY: &str = "
    , delivered AS MATERIALIZED (
        SELECT t.product_id, t.delivery_point_id, t.market_product, t.delivery_point_name,
               t.final_quantity_mt, t.delivered_at
          FROM eligible_trades t
         WHERE t.buyer_user_id=$7 AND t.buyer_id=$8
           AND t.buyer_provenance='REAL' AND t.seller_provenance='REAL'
           AND t.seller_id<>ALL($17::uuid[])
           AND t.status IN ('DELIVERED','PAID')
           AND t.delivered_at >= $9 AND t.delivered_at < $10
           AND t.confirmed_at <= t.delivered_at
           AND t.final_quantity_mt > 0 AND t.final_quantity_mt <= t.quantity_mt
           AND (t.product_id, t.delivery_point_id) IN (
             SELECT * FROM unnest($12::uuid[], $13::uuid[]))
           AND NOT EXISTS (SELECT 1 FROM trade_freezes f WHERE f.trade_id=t.id AND f.status='ACTIVE')
         LIMIT 4097
    ), totals AS (
        SELECT product_id, delivery_point_id, market_product, delivery_point_name,
               sum(final_quantity_mt) AS recorded,
               count(DISTINCT date_trunc('month', delivered_at AT TIME ZONE 'UTC')) AS months
          FROM delivered WHERE (SELECT count(*) FROM delivered) <= 4096
         GROUP BY product_id, delivery_point_id, market_product, delivery_point_name
        HAVING count(DISTINCT date_trunc('month', delivered_at AT TIME ZONE 'UTC')) >= 3
           AND max(delivered_at) >= $11
    )
    SELECT t.*, p.compliance_posture
      FROM totals t
      JOIN public.trader_desk_profiles p ON p.user_id=$7 AND p.organization_id=$8 AND p.role='BUYER'
      JOIN users u ON u.id=p.user_id AND u.organization_id=p.organization_id
      JOIN organizations buyer ON buyer.id=p.organization_id
     WHERE u.status='APPROVED' AND u.role='BUYER' AND u.offboarded_at IS NULL
       AND buyer.provenance='REAL' AND buyer.verification_status='APPROVED'
       AND t.market_product=ANY(p.preferred_products) AND t.delivery_point_name=ANY(p.preferred_hubs)
       AND NOT EXISTS (
          SELECT 1 FROM public.desk_events e
           WHERE e.thread_id=$14 AND e.user_id=$7 AND e.organization_id=$8
             AND e.created_at >= $16 AND e.mode='proactive' AND e.kind='proactive_card'
             AND e.artifacts->0->>'trigger_kind'='morning_brief'
             AND e.artifacts->0->'annual_availability'->>'availability_window'=$15
             AND e.artifacts->0->'annual_availability'->>'market_product'=t.market_product
             AND e.artifacts->0->'annual_availability'->>'delivery_point'=t.delivery_point_name)
     ORDER BY months DESC, recorded DESC, t.market_product, t.delivery_point_name";

// The brief ranks lanes by recorded use and then size. An explicit recheck
// ranks offers by price. Both must apply the same screen *before* the limit.
// Only static SQL is composed here. All market and user values are bound.
macro_rules! screened {
    ($columns:literal, $tail:literal) => {
        concat!(
            "SELECT least(o.expires_at, o.updated_at + make_interval(mins => $17)) AS valid_until, ",
            $columns,
            "
      FROM eligible_orders o
      JOIN unnest($14::uuid[], $15::uuid[]) WITH ORDINALITY
           AS candidate(product_id, point_id, ordinal)
        ON (o.product_id, o.delivery_point_id) = (candidate.product_id, candidate.point_id)
      JOIN products p ON p.id=o.product_id AND p.unit='MT'
      JOIN organizations seller ON seller.id=o.organization_id
      JOIN users owner ON owner.id=o.owner_user_id AND owner.organization_id=o.organization_id
      JOIN organizations buyer ON buyer.id=$20 AND buyer.provenance='REAL'
           AND buyer.verification_status='APPROVED'
      JOIN users u ON u.id=$18 AND u.organization_id=buyer.id AND u.role='BUYER'
           AND u.status='APPROVED' AND u.offboarded_at IS NULL
     WHERE o.provenance='REAL' AND seller.provenance='REAL'
       AND seller.verification_status='APPROVED' AND o.organization_id<>buyer.id
       AND o.organization_id<>ALL($16::uuid[])
       AND owner.id<>$18 AND owner.role='SUPPLIER' AND owner.status='APPROVED'
       AND owner.offboarded_at IS NULL AND owner.kyc_status='APPROVED'
       AND owner.kyc_organization_id=o.organization_id
       AND NOT o.off_spec AND o.fame_terms IS NULL AND o.lng_terms IS NULL
       AND o.delivery_window_start IS NULL AND o.delivery_window_end IS NULL
       AND o.remaining_quantity_mt >= p.min_lot_size AND p.min_lot_size > 0
       AND o.price_per_mt_usd BETWEEN 0.01 AND $19
       AND o.created_at <= $2 AND o.updated_at BETWEEN o.created_at AND $2
       AND o.expires_at > greatest($2, clock_timestamp())
       AND o.updated_at + make_interval(mins => $17) > greatest($2, clock_timestamp()) ",
            $tail
        )
    };
}

const OFFER: &str = screened!(
    "candidate.ordinal, o.remaining_quantity_mt",
    "ORDER BY candidate.ordinal, o.remaining_quantity_mt DESC, o.updated_at DESC, o.id LIMIT 1"
);

// For a direct volume reply, reserve one place on the price page for the
// best single ask across the entire screened lane. Keep the displayed rows
// in normal price order so the first row still identifies the cheapest ask.
macro_rules! price_page {
    ($priority:literal) => {
        concat!(
            ", picked AS (",
            screened!(
                "o.delivery_point_name, o.price_per_mt_usd, o.remaining_quantity_mt,
                 o.certification_scheme, o.provenance, o.acceptance_ordinal",
                "AND (NOT $21::boolean OR (coalesce(o.certification_declared, false)
                      AND length(btrim(coalesce(o.certification_scheme, ''))) > 0))"
            ),
            " ORDER BY ",
            $priority,
            " o.price_per_mt_usd, o.remaining_quantity_mt, o.acceptance_ordinal LIMIT $22)
             SELECT valid_until, delivery_point_name, price_per_mt_usd::text AS price,
                    remaining_quantity_mt::text AS quantity, certification_scheme,
                    provenance::text AS provenance
               FROM picked ORDER BY price_per_mt_usd, remaining_quantity_mt, acceptance_ordinal"
        )
    };
}
const SEARCH: &str = price_page!("");
const VOLUME_SEARCH: &str = price_page!(
    "(row_number() OVER (ORDER BY least(o.remaining_quantity_mt, $23::numeric) DESC,
        o.price_per_mt_usd, o.remaining_quantity_mt, o.acceptance_ordinal) = 1) DESC,"
);

fn bind_screen<'q>(
    book: &'q OrderQuery,
    app: &AppState,
    actor: DeskActor,
    now: DateTime<Utc>,
    window: &str,
    age: i32,
    lanes: impl Iterator<Item = (Uuid, Uuid)>,
) -> Result<Query<'q, sqlx::Postgres, PgArguments>, ApiError> {
    let (products, points): (Vec<_>, Vec<_>) = lanes.unzip();
    let filters = PublicOrderFilters {
        side: Some("ASK"),
        product_id: products
            .first()
            .copied()
            .filter(|p| products.iter().all(|id| id == p)),
        availability_window: Some(window),
        ..Default::default()
    };
    Ok(bind_order_query(
        book,
        &app.policy,
        &VisibilityClock::at(now),
        &app.config,
        &filters,
    )
    .map_err(|_| ApiError::database())?
    .bind(products)
    .bind(points)
    .bind(DEMO_ORGS.as_slice())
    .bind(age)
    .bind(actor.user_id)
    .bind(amounts::MAX_PRICE_USD)
    .bind(actor.organization_id))
}

/// A buyer can explicitly recheck a future calendar window without enrolling
/// in a brief. Never pull personal delivery history into an offer search.
pub(crate) async fn screened_offers(
    conn: &mut PgConnection,
    app: &AppState,
    actor: DeskActor,
    now: DateTime<Utc>,
    search: &OfferSearch,
    need: Option<Decimal>,
) -> Result<Option<(Vec<PgRow>, i32)>, ApiError> {
    let future = search
        .window
        .strip_suffix("-CAL")
        .and_then(|year| year.parse::<i32>().ok())
        .is_some_and(|year| year > now.year());
    if !future
        || actor.role != DeskRole::Buyer
        || !app.config.phase2.desk.procurement_configured()
        || !app
            .policy
            .products
            .iter()
            .any(|p| p.id == search.product_id && supported(p))
    {
        return Ok(None);
    }
    // An empty screened result is final. Only a search outside this
    // category should run the ordinary public market query.
    if DEMO_ORGS.contains(&actor.organization_id) {
        return Ok(Some((Vec::new(), MAX_AGE_MINUTES)));
    }
    let age = quote_age(&profile::read_profile(conn, &actor).await?)?;
    if search.points.is_empty() {
        return Ok(Some((Vec::new(), age)));
    }
    let book = order_query_sql(if need.is_some() {
        VOLUME_SEARCH
    } else {
        SEARCH
    });
    let lanes = search.points.iter().map(|(id, _)| (search.product_id, *id));
    let mut query = bind_screen(&book, app, actor, now, &search.window, age, lanes)?
        .bind(search.certified_only)
        .bind(search.limit);
    if let Some(need) = need {
        query = query.bind(need);
    }
    let rows = query
        .fetch_all(conn)
        .await
        .map_err(|_| ApiError::database())?;
    Ok(Some((rows, age)))
}

pub(super) async fn read(
    conn: &mut PgConnection,
    app: &AppState,
    actor: DeskActor,
    settings: &ReactorSettings,
    now: DateTime<Utc>,
) -> Option<Box<AnnualAvailability>> {
    if DEMO_ORGS.contains(&actor.organization_id) {
        return None;
    }
    let policy = &app.policy;
    // The four spot lines are a display limit. Compare every preferred
    // lane (at most 8 × 8) in one history read and one offer read.
    let mut markets: Vec<_> = settings
        .preferred_products
        .iter()
        .take(profile::MAX_PREFERENCES)
        .flat_map(|product| {
            settings
                .preferred_hubs
                .iter()
                .take(profile::MAX_PREFERENCES)
                .map(move |point| (product, point))
        })
        .filter_map(|(product, point)| {
            let p = crate::desk::check_market(policy, product, point).ok()?;
            let point = policy.points.iter().find(|entry| &entry.name == point)?;
            supported(p).then_some((p.id, point.id))
        })
        .collect();
    markets.sort_unstable();
    markets.dedup();
    if markets.is_empty() {
        return None;
    }
    // A read-only savepoint keeps both timeouts and optional query errors
    // local. The ordinary brief must still commit on a missing or slow book.
    let mut snapshot = conn.begin().await.ok()?;
    let insight = compare(&mut snapshot, app, actor, now, markets).await;
    snapshot.rollback().await.ok()?;
    insight.map(Box::new)
}

async fn compare(
    conn: &mut PgConnection,
    app: &AppState,
    actor: DeskActor,
    now: DateTime<Utc>,
    markets: Vec<(Uuid, Uuid)>,
) -> Option<AnnualAvailability> {
    sqlx::query("SELECT set_config('statement_timeout','750ms',true), set_config('lock_timeout','100ms',true)")
        .execute(&mut *conn).await.ok()?;
    let period = period(now)?;
    let (products, points): (Vec<_>, Vec<_>) = markets.into_iter().unzip();
    let excluded = vec![
        actor.organization_id,
        DEMO_ACTIVITY_BUYER_ORG_ID,
        DEMO_ACTIVITY_SELLER_ORG_ID,
    ];
    let history = trade_query_sql(HISTORY);
    let rows = bind_trade_query(&history, &app.policy, &TradeEvidenceFilters::default())
        .ok()?
        .bind(actor.user_id)
        .bind(actor.organization_id)
        .bind(period.start)
        .bind(period.end)
        .bind(period.recent)
        .bind(products)
        .bind(points)
        .bind(feed::feed_thread_id(actor.user_id, actor.organization_id))
        .bind(period.window.as_str())
        .bind(period.end.with_month(1)?)
        .bind(&excluded)
        .fetch_all(&mut *conn)
        .await
        .ok()?;
    let posture: Value = rows.first()?.try_get("compliance_posture").ok()?;
    let age = quote_age(&json!({"compliance_posture":posture})).ok()?;
    let lanes = rows
        .iter()
        .map(|row| {
            Some((
                row.try_get("product_id").ok()?,
                row.try_get("delivery_point_id").ok()?,
            ))
        })
        .collect::<Option<Vec<_>>>()?;
    let book = order_query_sql(OFFER);
    let offer = bind_screen(
        &book,
        app,
        actor,
        now,
        &period.window,
        age,
        lanes.into_iter(),
    )
    .ok()?
    .fetch_optional(&mut *conn)
    .await
    .ok()??;
    let ordinal = usize::try_from(offer.try_get::<i64, _>("ordinal").ok()?).ok()?;
    let lane = rows.get(ordinal.checked_sub(1)?)?;
    let expires_at = offer.try_get("valid_until").ok()?;
    if expires_at <= Utc::now() {
        return None;
    }
    Some(AnnualAvailability {
        market_product: lane.try_get("market_product").ok()?,
        delivery_point: lane.try_get("delivery_point_name").ok()?,
        availability_window: period.window,
        remaining_mt: amounts::plain_text(
            offer.try_get::<Decimal, _>("remaining_quantity_mt").ok()?,
        ),
        recorded_mt: amounts::plain_text(lane.try_get::<Decimal, _>("recorded").ok()?),
        delivery_months: u8::try_from(lane.try_get::<i64, _>("months").ok()?).ok()?,
        period_start: period.start,
        period_end: period.end,
        observed_at: now,
        expires_at,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compares_complete_utc_months_across_leap_days_and_the_new_year() {
        for (now, end, start, recent, window) in [
            (
                "2028-02-29",
                "2028-02-01",
                "2027-02-01",
                "2027-11-01",
                "2029-CAL",
            ),
            (
                "2029-01-01",
                "2029-01-01",
                "2028-01-01",
                "2028-10-01",
                "2030-CAL",
            ),
        ] {
            let p = period(format!("{now}T23:59:59Z").parse().unwrap()).unwrap();
            assert_eq!(p.end.date_naive().to_string(), end);
            assert_eq!(p.start.date_naive().to_string(), start);
            assert_eq!(p.recent.date_naive().to_string(), recent);
            assert_eq!(p.window, window);
        }
    }
}
