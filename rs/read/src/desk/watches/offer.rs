//! A buyer can name one saved physical requirement. Candidate matching is
//! separate from pricing so two voyages with the same name stay ambiguous.
use super::{Watch, book, open_watches, spread::physical};
use crate::{
    ApiError, AppState,
    desk::{DeskActor, DeskRole, amounts::plain_text, triggers::physical_offer::changed},
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::PgConnection;
use uuid::Uuid;

#[derive(Debug, Clone)]
pub(in crate::desk) struct Candidate {
    pub id: Uuid,
    pub revision: i32,
    pub vessel: String,
    pub port: String,
    pub product: String,
    pub delivery_window: String,
    pub quantity_mt: String,
    pub cutoff_at: DateTime<Utc>,
    pub timezone: String,
}

impl Candidate {
    fn from_watch(watch: Watch) -> Option<Self> {
        let t = watch.terms;
        if watch.status != "active" || !t.physical() || t.cutoff_at <= Utc::now() {
            return None;
        }
        Some(Self {
            id: watch.id,
            revision: watch.revision,
            vessel: t.vessel,
            port: t.port,
            product: t.product,
            delivery_window: t.delivery_window,
            quantity_mt: t.quantity_mt,
            cutoff_at: t.cutoff_at,
            timezone: t.timezone,
        })
    }
}

pub(in crate::desk) async fn candidates(
    conn: &mut PgConnection,
    actor: DeskActor,
) -> Result<Vec<Candidate>, ApiError> {
    if actor.role != DeskRole::Buyer {
        return Ok(vec![]);
    }
    Ok(open_watches(conn, actor)
        .await?
        .into_iter()
        .filter_map(Candidate::from_watch)
        .collect())
}

/// The same public amounts and timestamps as the optional booking recap.
/// No seller, order, inferred fee, swap or berth date enters the alert.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Quote {
    pub market_product: String,
    pub delivery_point: String,
    pub availability_window: String,
    pub quantity_mt: String,
    pub as_of: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
    pub max_age_minutes: i32,
    pub ask_usd_per_mt: String,
    pub available_mt: String,
}

pub(in crate::desk) struct Observation {
    pub voyage: Candidate,
    pub market_product: String,
    pub delivery_point: String,
    pub quote: Option<Quote>,
}

/// No fuzzy conversions here. A date or an offshore delivery window is
/// not SPOT. Always use the live owner's original quantity and cutoff.
pub(in crate::desk) async fn observe(
    conn: &mut PgConnection,
    app: &AppState,
    actor: DeskActor,
    id: Uuid,
    now: DateTime<Utc>,
) -> Result<Observation, ApiError> {
    let sql = format!(
        "{} AND w.id=$3 AND w.status='active'
                  AND w.cutoff_at= (r.terms->>'cutoff_at')::timestamptz
                  AND w.cutoff_at>GREATEST($4,clock_timestamp())",
        super::OWNER_WATCHES
    );
    let watch: Watch = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(actor.user_id)
        .bind(actor.organization_id)
        .bind(id)
        .bind(now)
        .fetch_optional(&mut *conn)
        .await
        .map_err(|_| ApiError::database())?
        .ok_or_else(changed)?;
    if !watch.terms.physical() {
        return Err(changed());
    }
    let (product, point, window) =
        book::market_key(&app.policy, &watch.terms).ok_or_else(changed)?;
    if window != "SPOT" {
        return Err(changed());
    }
    let market = physical::market(&app.policy, &watch, now).ok_or_else(changed)?;
    let mut voyage = Candidate::from_watch(watch).ok_or_else(changed)?;
    voyage.quantity_mt = plain_text(market.quantity);
    let screen = market.read(conn, app, actor, now).await?;
    if screen.transient {
        return Err(changed());
    }
    let quote = market.quote(screen, now, product, point, voyage.cutoff_at);
    Ok(Observation {
        voyage,
        market_product: product.to_owned(),
        delivery_point: point.to_owned(),
        quote,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::desk::watches::tests::{physical_watch, watch};

    #[test]
    fn named_candidates_exclude_hedges_and_inactive_watches_without_hiding_ambiguity() {
        let mut hedged = watch();
        hedged.terms.cutoff_at = Utc::now() + chrono::Duration::days(2);
        assert!(Candidate::from_watch(hedged).is_none());
        for status in ["paused", "stopped", "expired"] {
            let mut inactive = physical_watch();
            inactive.terms.cutoff_at = Utc::now() + chrono::Duration::days(2);
            inactive.status = status.into();
            assert!(Candidate::from_watch(inactive).is_none());
        }
        let mut expired = physical_watch();
        expired.terms.cutoff_at = Utc::now();
        assert!(Candidate::from_watch(expired).is_none());
        let mut physical = physical_watch();
        physical.terms.cutoff_at = Utc::now() + chrono::Duration::days(2);
        let current = Candidate::from_watch(physical).unwrap();
        assert_eq!(current.vessel, "Aurora");
        assert_eq!(current.delivery_window, "Friday afternoon");
    }
}
