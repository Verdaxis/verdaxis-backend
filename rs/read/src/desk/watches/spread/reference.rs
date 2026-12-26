//! Time-limited comparison using a buyer's assumed swap exit and costs.
//! A physical offer alone never produces a firm two-sided alert.
use super::*;
use crate::desk::{
    feed::{FeedMessage, FeedScope},
    proactive::{push, scan::PassStop},
};
use sqlx::Connection;

#[derive(Debug, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub(super) struct Reference {
    exit_bid_usd_per_mt: String,
    delivery_usd_per_mt: String,
    other_costs_usd_per_mt: String,
}

#[derive(Clone, Copy)]
pub(super) enum Revision {
    Bid(Decimal),
    Delivery(super::evidence::Charge),
    Deadline,
}

impl Reference {
    // Ephemeral equality check only. Never use a price from a previous
    // chat turn to construct an update or a calculation.
    pub(super) fn identity(value: &Value) -> Option<[u8; 32]> {
        let mut terms: Self = serde_json::from_value(value.clone()).ok()?;
        terms.normalize().ok()?;
        Some(Sha256::digest(serde_json::to_vec(&terms).ok()?).into())
    }

    pub(super) fn revised(
        active: Value,
        change: Revision,
        quantity_mt: &str,
    ) -> Result<Self, ApiError> {
        let mut terms: Self = serde_json::from_value(active).map_err(|_| ApiError::internal())?;
        match change {
            Revision::Deadline => {}
            Revision::Bid(bid) => terms.exit_bid_usd_per_mt = amounts::plain_text(bid),
            Revision::Delivery(charge) => {
                let tonnes = amounts::parse_exact(quantity_mt).ok_or_else(ApiError::internal)?;
                let rate = charge.per_tonne(tonnes).ok_or_else(|| {
                    invalid_request("Use an exact delivery rate in USD per tonne.")
                })?;
                terms.delivery_usd_per_mt = amounts::plain_text(rate);
            }
        }
        terms.validate()?;
        Ok(terms)
    }

    pub(super) fn same_bid(&self, current: &Value) -> bool {
        current["exit_bid_usd_per_mt"]
            .as_str()
            .and_then(amounts::parse_exact)
            .is_some_and(|bid| Some(bid) == amounts::parse_exact(&self.exit_bid_usd_per_mt))
    }

    pub(super) fn from_text(text: &str, quantity_mt: &str) -> Option<Self> {
        let [
            exit_bid_usd_per_mt,
            delivery_usd_per_mt,
            other_costs_usd_per_mt,
        ] = super::evidence::values(text, quantity_mt)?.map(amounts::plain_text);
        let terms = Self {
            exit_bid_usd_per_mt,
            delivery_usd_per_mt,
            other_costs_usd_per_mt,
        };
        terms.validate().ok()?;
        Some(terms)
    }

    pub(super) fn validate(&self) -> Result<(), ApiError> {
        for (value, zero) in [
            (&self.exit_bid_usd_per_mt, false),
            (&self.delivery_usd_per_mt, true),
            (&self.other_costs_usd_per_mt, true),
        ] {
            if !valid_decimal_shape(value)
                || !amounts::parse_exact(value).is_some_and(|n| {
                    (n > Decimal::ZERO || (zero && n == Decimal::ZERO))
                        && n <= amounts::MAX_PRICE_USD
                })
            {
                return Err(invalid_request(
                    "Use a positive bid and nonnegative costs in USD per tonne.",
                ));
            }
        }
        Ok(())
    }
    pub(super) fn normalize(&mut self) -> Result<(), ApiError> {
        self.validate()?;
        // Decimal spelling alone must not extend the expiry or re-arm an alert.
        for price in [
            &mut self.exit_bid_usd_per_mt,
            &mut self.delivery_usd_per_mt,
            &mut self.other_costs_usd_per_mt,
        ] {
            *price =
                amounts::plain_text(amounts::parse_exact(price).ok_or_else(ApiError::internal)?);
        }
        Ok(())
    }
}

pub(super) struct Snapshot {
    pub(super) body: Value,
    pub(super) identity: Option<(Uuid, i64)>,
    pub(super) valid_until: Option<DateTime<Utc>>,
}

pub(super) fn no_offer() -> Value {
    json!({"state":"waiting","reason":"no_offer"})
}

pub(super) async fn snapshot(
    conn: &mut PgConnection,
    app: &AppState,
    actor: DeskActor,
    watch: &Watch,
    row: &Monitor,
    now: DateTime<Utc>,
) -> Result<Snapshot, ApiError> {
    let unavailable = || Snapshot {
        body: no_offer(),
        identity: None,
        valid_until: None,
    };
    let Some(end) = row.reference_until.filter(|&end| end > now) else {
        return Ok(unavailable());
    };
    let Some(quote) = physical::best(conn, app, actor, watch, now).await? else {
        return Ok(unavailable());
    };
    let until = end
        .min(quote.expires_at)
        .min(watch.terms.cutoff_at)
        .min(now + Duration::seconds(15));
    if until <= now {
        return Ok(unavailable());
    }
    let mut request = row
        .reference_terms
        .clone()
        .filter(|r| r.is_object())
        .ok_or_else(ApiError::internal)?;
    request["physical_ask_usd_per_mt"] = json!(quote.ask);
    request["expected_revision"] = json!(watch.revision);
    let parsed: review::ReviewRequest =
        serde_json::from_value(request.clone()).map_err(|_| ApiError::internal())?;
    let reviewed = json!(reviewed(watch, &parsed, now)?);
    Ok(Snapshot {
        identity: Some((quote.id, quote.version)),
        valid_until: Some(until),
        body: json!({
            "state":if reviewed["target_met"]==true {"inside"} else {"outside"},
            "observed_at":now,"valid_until":until,
            "physical_ask_usd_per_mt":quote.ask,"available_mt":quote.available_mt,
            "delivery_usd_per_mt":request["delivery_usd_per_mt"],
            "other_costs_usd_per_mt":request["other_costs_usd_per_mt"],
            "exit_bid_usd_per_mt":request["exit_bid_usd_per_mt"],
            "spread_usd_per_mt":reviewed["spread_usd_per_mt"],
            "effective_usd_per_mt":reviewed["effective_usd_per_mt"],
            "effective_total_usd":reviewed["effective_total_usd"]
        }),
    })
}

#[derive(sqlx::FromRow)]
struct Candidate {
    subscription_id: Uuid,
    user_id: Uuid,
    organization_id: Uuid,
}

// Reserve a page before reading any accounts or market data. A bad row
// goes to the back of the queue even if its price check rolls back. Other
// replicas can claim the next page, and a crashed worker loses its claim
// after the normal interval. No locks are held between these transactions.
pub(in crate::desk) async fn pass(
    app: &AppState,
    stop: &PassStop,
    force: bool,
) -> Result<usize, ApiError> {
    let options = &app.config.phase2.desk;
    if !options.enabled
        || !options.watches_enabled
        || !options.book_watches_enabled
        || stop.requested(app)
    {
        return Ok(0);
    }
    let due: Vec<Candidate> = crate::run_admitted(app, move |conn| {
        Box::pin(async move {
            let mut tx = conn
                .begin_with("BEGIN ISOLATION LEVEL READ COMMITTED READ WRITE")
                .await
                .map_err(database)?;
            let due = sqlx::query_as(
                "WITH due AS (
                    SELECT watch_id FROM public.desk_spread_monitors candidate
                    WHERE enabled AND mode='book'
                      AND ($1 OR checked_at IS NULL OR checked_at<=now()-interval '4 seconds')
                      AND NOT EXISTS (
                          SELECT 1 FROM public.desk_spread_watches w
                          WHERE w.id=candidate.watch_id AND w.user_id=candidate.user_id
                            AND w.organization_id=candidate.organization_id
                            AND w.status='active' AND w.cutoff_at>now() AND candidate.reference_until>now()
                            AND w.coverage_hold_id IS NOT NULL AND w.coverage_confirmed_at IS NULL
                      )
                    ORDER BY checked_at NULLS FIRST,watch_id LIMIT 100 FOR UPDATE SKIP LOCKED
                 )
                 UPDATE public.desk_spread_monitors m SET checked_at=statement_timestamp()
                 FROM due WHERE m.watch_id=due.watch_id
                 RETURNING m.subscription_id, m.user_id, m.organization_id",
            )
            .bind(force)
            .fetch_all(&mut *tx)
            .await
            .map_err(database)?;
            tx.commit().await.map_err(database)?;
            Ok(due)
        })
    })
    .await?;
    // A slow check should not hold up an entire page. Limit concurrent
    // database work to a quarter of the available read capacity and two
    // checks at most. Each still requires admission and its own transaction.
    use futures_util::{StreamExt, stream};
    let width = (app.reads.available_permits() / 4).clamp(1, 2);
    let pending = stream::iter(due)
        .map(|candidate| async move {
            if stop.requested(app) {
                return Ok(false);
            }
            let actor = DeskActor {
                user_id: candidate.user_id,
                organization_id: candidate.organization_id,
                role: DeskRole::Buyer,
            };
            let id = candidate.subscription_id;
            let state = app.clone();
            let result = crate::run_admitted(app, move |conn| {
                Box::pin(async move { refresh(conn, &state, actor, id).await })
            })
            .await;
            if let Some(event) = result? {
                app.desk_feed
                    .publish(FeedScope::of(&actor), FeedMessage::ProactiveCard { event });
                return Ok(true);
            }
            Ok(false)
        })
        .buffer_unordered(width);
    futures_util::pin_mut!(pending);
    let mut posted = 0;
    let mut failure = None;
    while let Some(result) = pending.next().await {
        match result {
            Ok(sent) => posted += usize::from(sent),
            Err(err) => failure = Some(err),
        }
    }
    failure.map_or(Ok(posted), Err)
}

async fn refresh(
    conn: &mut PgConnection,
    app: &AppState,
    actor: DeskActor,
    id: Uuid,
) -> Result<Option<Value>, ApiError> {
    let mut tx = conn
        .begin_with("BEGIN ISOLATION LEVEL READ COMMITTED READ WRITE")
        .await
        .map_err(database)?;
    let approved: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM public.users WHERE id=$1 AND organization_id=$2
         AND status::text='APPROVED' AND role::text='BUYER' AND offboarded_at IS NULL
         AND NOT must_change_password FOR SHARE)",
    )
    .bind(actor.user_id)
    .bind(actor.organization_id)
    .fetch_one(&mut *tx)
    .await
    .map_err(database)?;
    controls(&mut tx).await?;
    // A second page reservation may have overtaken this one. Pricing starts
    // here under the row lock, so the first worker to reach the row can
    // always check fresh data. A new consent rotates the subscription ID.
    // The latch deduplicates overlapping checks on the same subscription.
    let row:Option<Monitor>=sqlx::query_as(
        "SELECT watch_id, subscription_id, watch_revision, enabled, version,
           swap_seq, supply_seq, swap_quote, supply_quote, latched, episode, mode, reference_terms, reference_until
           FROM public.desk_spread_monitors
          WHERE subscription_id=$1 AND user_id=$2 AND organization_id=$3 AND enabled AND mode='book'
          FOR UPDATE SKIP LOCKED"
    ).bind(id).bind(actor.user_id).bind(actor.organization_id)
      .fetch_optional(&mut *tx).await.map_err(database)?;
    let Some(mut row) = row else {
        return Ok(None);
    };
    let now = db_now(&mut tx).await?;
    if !approved
        || eligible(&app.config.phase2.desk, actor)
        || row.reference_until.is_none_or(|until| until <= now)
    {
        revoke(&mut tx, actor, row.watch_id).await?;
        tx.commit().await.map_err(database)?;
        return Ok(None);
    }
    let watch = load(&mut tx, actor, row.watch_id).await?;
    if watch.status != "active" || !row.live("book", &watch, now) || watch.terms.cutoff_at <= now {
        revoke(&mut tx, actor, row.watch_id).await?;
        tx.commit().await.map_err(database)?;
        return Ok(None);
    }
    if watch.coverage_hold_id.is_some() {
        // Do not consume the alert, change the latch or extend consent.
        tx.commit().await.map_err(database)?;
        return Ok(None);
    }
    let prior = (row.latched, row.episode);
    let (event, until) = if profile::pause_reason(&mut tx, actor.user_id, actor.organization_id)
        .await?
        .is_none()
    {
        let quote = snapshot(&mut tx, app, actor, &watch, &row, now).await?;
        let event = alerts::evaluate(
            &mut tx,
            actor,
            &watch,
            &mut row,
            now,
            alerts::Prices::Book(app, &quote),
        )
        .await?;
        (event, quote.valid_until)
    } else {
        (None, None)
    };
    if prior != (row.latched, row.episode) {
        sqlx::query(
            "UPDATE public.desk_spread_monitors SET latched=$2,episode=$3,
                 updated_at=clock_timestamp() WHERE subscription_id=$1",
        )
        .bind(id)
        .bind(row.latched)
        .bind(row.episode)
        .execute(&mut *tx)
        .await
        .map_err(database)?;
    }
    tx.commit().await.map_err(database)?;
    if let (Some(event), Some(until)) = (&event, until) {
        push::dispatch_watch(app, actor, event, until);
    }
    Ok(event)
}
