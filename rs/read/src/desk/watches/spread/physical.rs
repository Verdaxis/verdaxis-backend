//! One public, live ask large enough for the whole stem. This is an
//! indicative reference only. Neither a delivery slot nor the buyer's
//! incremental charges are supplied by the order book.
use chrono::{DateTime, Months, Utc};
use rust_decimal::Decimal;
use sqlx::{PgConnection, Row};
use std::sync::LazyLock;
use uuid::Uuid;

use super::super::{Watch, book, offer::Quote, valid_decimal_shape};
use crate::{
    ApiError, AppState, MarketPolicy,
    desk::{
        DeskActor, DeskRole,
        amounts::{self, plain_text},
        tools::port_comparison::{self, AskResult, AskScreen},
    },
    market::{
        visibility::{
            OrderQuery, PublicOrderFilters, VisibilityClock, bind_order_query, order_query_sql,
        },
        windows,
    },
    market_matching::{DEMO_ACTIVITY_BUYER_ORG_ID, DEMO_ACTIVITY_SELLER_ORG_ID},
    order_write::TradeQuantity,
};

/// Order identity is private evidence used to detect a changed price or
/// remainder. Only the amounts and deadline may be displayed.
pub(super) struct Offer {
    pub(super) id: Uuid,
    pub(super) ask: String,
    pub(super) expires_at: DateTime<Utc>,
    pub(super) available_mt: String,
    pub(super) version: i64,
}

pub(in crate::desk::watches) struct Market {
    product: Uuid,
    point: Uuid,
    window: String,
    pub(in crate::desk::watches) quantity: Decimal,
    window_end: DateTime<Utc>,
}

impl Market {
    pub(in crate::desk::watches) async fn read(
        &self,
        conn: &mut PgConnection,
        app: &AppState,
        actor: DeskActor,
        now: DateTime<Utc>,
    ) -> Result<AskResult<1>, ApiError> {
        port_comparison::full_asks(
            conn,
            app,
            actor,
            now,
            AskScreen {
                product: self.product,
                points: [self.point],
                quantity: self.quantity,
                window: &self.window,
            },
        )
        .await
    }

    pub(in crate::desk::watches) fn quote(
        &self,
        screen: AskResult<1>,
        now: DateTime<Utc>,
        product: &str,
        point: &str,
        cutoff: DateTime<Utc>,
    ) -> Option<Quote> {
        let [offer] = screen.asks;
        let (_, ask) = offer?;
        Some(Quote {
            market_product: product.to_owned(),
            delivery_point: point.to_owned(),
            availability_window: self.window.clone(),
            quantity_mt: plain_text(self.quantity),
            as_of: now,
            updated_at: ask.updated_at,
            expires_at: ask.expires_at.min(cutoff).min(self.window_end),
            max_age_minutes: screen.max_age_minutes,
            ask_usd_per_mt: ask.ask_usd_per_mt,
            available_mt: ask.available_mt,
        })
    }
}

pub(in crate::desk::watches) fn market(
    policy: &MarketPolicy,
    watch: &Watch,
    now: DateTime<Utc>,
) -> Option<Market> {
    let (code, point, window) = book::market_key(policy, &watch.terms)?;
    let product = policy.products.iter().find(|p| p.code == code)?;
    // FAME and LNG need a typed buyer declaration before comparing terms.
    if product.qualification_profile != "scalar" {
        return None;
    }
    let point = policy.points.iter().find(|p| p.name == point)?;
    if !valid_decimal_shape(&watch.terms.quantity_mt) {
        return None;
    }
    let quantity = amounts::parse_exact(&watch.terms.quantity_mt)?.normalize();
    TradeQuantity::checked(quantity).ok()?;
    Some(Market {
        product: product.id,
        point: point.id,
        window_end: window_end(&window, now)?,
        window,
        quantity,
    })
}

pub(super) fn supported(policy: &MarketPolicy, watch: &Watch, now: DateTime<Utc>) -> bool {
    !watch.terms.physical() && market(policy, watch, now).is_some()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(in crate::desk::watches) enum OfferStatus {
    NeedsWindow,
    Unsupported,
    NoMatch,
    Unavailable,
}

pub(in crate::desk::watches) fn missing_market(window: &str) -> OfferStatus {
    if windows::is_canonical_window(&window.to_ascii_uppercase()) {
        OfferStatus::Unsupported
    } else {
        OfferStatus::NeedsWindow
    }
}

/// Private, optional quote on opening a physical booking reminder. Reuse
/// exact-window resolution without arming a monitor or fetching a swap leg.
pub(in crate::desk::watches) async fn recap(
    app: &AppState,
    actor: DeskActor,
    watch: &Watch,
    (product, point, _window): (&str, &str, String),
) -> Result<(DateTime<Utc>, serde_json::Value), OfferStatus> {
    let now = Utc::now();
    if !watch.terms.physical()
        || watch.status != "active"
        || watch.terms.cutoff_at <= now
        || !port_comparison::eligible(&app.config.phase2.desk, actor)
    {
        return Err(OfferStatus::Unavailable);
    }
    let market = market(&app.policy, watch, now).ok_or(OfferStatus::Unsupported)?;
    let state = app.clone();
    let read = crate::run_admitted(app, move |conn| {
        Box::pin(async move {
            let screen = market.read(conn, &state, actor, now).await?;
            Ok((market, screen))
        })
    });
    let (market, screen) = tokio::time::timeout(std::time::Duration::from_secs(2), read)
        .await
        .map_err(|_| OfferStatus::Unavailable)?
        .map_err(|error| {
            if error.status == axum::http::StatusCode::UNPROCESSABLE_ENTITY {
                OfferStatus::Unsupported
            } else {
                OfferStatus::Unavailable
            }
        })?;
    if screen.transient {
        return Err(OfferStatus::Unavailable);
    }
    let quote = market
        .quote(screen, now, product, point, watch.terms.cutoff_at)
        .ok_or(OfferStatus::NoMatch)?;
    if quote.expires_at <= Utc::now() {
        return Err(OfferStatus::Unavailable);
    }
    Ok((quote.expires_at, serde_json::json!(quote)))
}

/// Use the same UTC date as the market board. A live order cannot extend
/// a calendar contract into the next month, quarter or year. The SQL book
/// accepts ASCII year digits only, even though the display parser accepts more.
fn window_end(window: &str, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
    if window == windows::SPOT_WINDOW {
        return Some(DateTime::<Utc>::MAX_UTC);
    }
    if !window.is_ascii() {
        return None;
    }
    let months = if window.ends_with("-CAL") {
        12
    } else if window.contains("-Q") {
        3
    } else {
        1
    };
    let today = now.date_naive();
    windows::window_start_date(window, today)
        .ok()
        .and_then(|start| start.checked_add_months(Months::new(months)))
        .filter(|end| today < *end)?
        .and_hms_opt(0, 0, 0)
        .map(|end| end.and_utc())
}

// The shared relation applies the policy lane, active catalog, KYC,
// owner admission, scalar declarations, off-spec and open-status checks.
// Its public read permits DEMO, ownerless and no-expiry rows. Exclude all
// three here. Rank individual remainders before limiting, never add two
// smaller asks or let an undersized best price hide a deeper full-size one.
const ASK: &str = "
    SELECT o.id, o.version::bigint AS version, o.price_per_mt_usd,
           o.remaining_quantity_mt,
           least(o.expires_at, o.updated_at + make_interval(mins => $18)) AS valid_until,
           (o.created_at <= o.updated_at AND o.updated_at <= $2
            AND ($19::timestamptz IS NULL OR o.updated_at > $19)) IS TRUE AS observed
      FROM eligible_orders o
      JOIN products commodity ON commodity.id=o.product_id AND commodity.unit='MT'
      JOIN organizations seller ON seller.id=o.organization_id
      JOIN users owner ON owner.id=o.owner_user_id
     WHERE o.provenance='REAL' AND seller.provenance='REAL'
       AND seller.verification_status='APPROVED'
       AND o.organization_id<>ALL($14::uuid[]) AND o.owner_user_id<>$15
       AND owner.offboarded_at IS NULL
       AND (owner.role='SUPPLIER' OR o.creation_method='MARKET_SUPPORT')
       AND o.remaining_quantity_mt >= $16 AND o.price_per_mt_usd BETWEEN 0.01 AND $17
       AND $16 >= commodity.min_lot_size AND commodity.min_lot_size > 0
       AND o.expires_at > greatest($2, clock_timestamp())
       AND o.updated_at + make_interval(mins => $18) > greatest($2, clock_timestamp())
       AND o.delivery_window_start IS NULL AND o.delivery_window_end IS NULL
     ORDER BY o.price_per_mt_usd, o.acceptance_ordinal, o.id
     LIMIT 1";

pub(super) async fn best(
    conn: &mut PgConnection,
    app: &AppState,
    actor: DeskActor,
    watch: &Watch,
    now: DateTime<Utc>,
) -> Result<Option<Offer>, ApiError> {
    if watch.terms.physical() {
        return Ok(None);
    }
    let Some(market) = market(&app.policy, watch, now) else {
        return Ok(None);
    };
    if actor.role != DeskRole::Buyer || watch.status != "active" || watch.terms.cutoff_at <= now {
        return Ok(None);
    }
    // The quote lifetime is independent of the approved exit bid. Read it
    // again on each poll so editing the buyer profile takes effect at once.
    let max_age_minutes = match port_comparison::quote_age_limit(
        conn,
        actor,
        market.product,
        market.quantity,
    )
    .await
    {
        Ok(age) => age,
        Err(e) if e.status == axum::http::StatusCode::UNPROCESSABLE_ENTITY => return Ok(None),
        Err(e) => return Err(e),
    };
    static QUERY: LazyLock<OrderQuery> = LazyLock::new(|| order_query_sql(ASK));
    let filters = PublicOrderFilters {
        side: Some("ASK"),
        product_id: Some(market.product),
        delivery_point_id: Some(market.point),
        availability_window: Some(&market.window),
        ..Default::default()
    };
    let row = bind_order_query(
        &QUERY,
        &app.policy,
        &VisibilityClock::at(now),
        &app.config,
        &filters,
    )
    .map_err(|_| ApiError::internal())?
    .bind(vec![
        actor.organization_id,
        DEMO_ACTIVITY_BUYER_ORG_ID,
        DEMO_ACTIVITY_SELLER_ORG_ID,
    ])
    .bind(actor.user_id)
    .bind(market.quantity)
    .bind(amounts::MAX_PRICE_USD)
    .bind(max_age_minutes)
    .bind(watch.coverage_confirmed_at)
    .fetch_optional(conn)
    .await
    .map_err(|_| ApiError::database())?;
    let Some(row) = row else { return Ok(None) };
    let bad = |_| ApiError::internal();
    // At READ COMMITTED a seller may improve or amend the best offer after
    // we captured the eligibility clock. Never promote a deeper offer just
    // because its cheaper competitor changed during this check. Waiting for
    // the next snapshot also keeps this race from rearming a crossing.
    let expires_at = market
        .window_end
        .min(row.try_get("valid_until").map_err(bad)?);
    if !row.try_get::<bool, _>("observed").map_err(bad)? || expires_at <= Utc::now() {
        return Ok(None);
    }
    Ok(Some(Offer {
        id: row.try_get("id").map_err(bad)?,
        ask: plain_text(row.try_get("price_per_mt_usd").map_err(bad)?),
        available_mt: plain_text(row.try_get("remaining_quantity_mt").map_err(bad)?),
        expires_at,
        version: row.try_get("version").map_err(bad)?,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::desk::watches::tests::watch;

    #[test]
    fn only_an_exact_scalar_market_and_trade_size_are_supported() {
        assert_eq!(missing_market("2028-04-21"), OfferStatus::NeedsWindow);
        assert_eq!(missing_market("Friday"), OfferStatus::NeedsWindow);
        assert_eq!(missing_market("Spot"), OfferStatus::Unsupported);
        assert_eq!(missing_market("2028-Q2"), OfferStatus::Unsupported);
        let mut policy: MarketPolicy = serde_json::from_str(include_str!(
            "../../../../../../deploy/rust/market-policy.json"
        ))
        .unwrap();
        let now = "2028-04-01T00:00:00Z".parse().unwrap();
        let mut w = watch();
        w.terms.port = "Singapore".into();
        w.terms.product = "Bio Methanol".into();
        assert!(!supported(&policy, &w, now));
        for window in [
            "2028-03",
            "2028-Q1",
            "2027-CAL",
            "0000-01",
            "2028-13",
            "２０２８-05",
        ] {
            w.terms.delivery_window = window.into();
            assert!(!supported(&policy, &w, now), "{window}");
        }
        w.terms.delivery_window = "Spot".into();
        for size in ["0.01", "250.500000", "100000.000000"] {
            w.terms.quantity_mt = size.into();
            assert!(supported(&policy, &w, now), "{size}");
        }
        for size in [
            "0",
            "0.001",
            "250.501",
            "100000.01",
            "250.5000000",
            " 250",
            "1e2",
        ] {
            w.terms.quantity_mt = size.into();
            assert!(!supported(&policy, &w, now));
        }
        w.terms.quantity_mt = "250".into();
        let p = policy
            .products
            .iter_mut()
            .find(|p| p.name == w.terms.product)
            .unwrap();
        p.qualification_profile = "lng_v1".into();
        assert!(!supported(&policy, &w, now));
    }

    #[test]
    fn old_calendar_windows_expire_even_if_an_order_does_not() {
        let now = "2028-04-01T00:00:00Z".parse().unwrap();
        for (window, end) in [
            ("2028-04", "2028-05-01T00:00:00Z"),
            ("2028-Q2", "2028-07-01T00:00:00Z"),
            ("2028-CAL", "2029-01-01T00:00:00Z"),
            ("2029-01", "2029-02-01T00:00:00Z"),
        ] {
            let end = end.parse().unwrap();
            assert_eq!(window_end(window, now), Some(end));
            assert_eq!(
                window_end(window, end - chrono::Duration::microseconds(1)),
                Some(end)
            );
            assert_eq!(window_end(window, end), None);
        }
    }
}
