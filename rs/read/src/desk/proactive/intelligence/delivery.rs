//! Two short transactions straddle inference. The first leaves a durable,
//! private receipt even when Vela stays silent or the provider times out.
//! Only the second consumes a wake.
use crate::{
    ApiError, AppState,
    desk::{
        DeskActor, DeskRole,
        artifacts::DeskArtifact,
        audit::{self, ActorMode, AuditEvent, AuditKind},
        audit_unavailable,
        feed::{self, FeedEventKind, FeedMessage, FeedScope},
        proactive::{
            booking,
            reactor::{WakeBudget, in_quiet_hours, wake_budget},
        },
    },
};
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::{Connection, PgConnection};
use uuid::Uuid;

const BEGIN: &str = "BEGIN ISOLATION LEVEL READ COMMITTED READ WRITE";

#[derive(PartialEq)]
struct Consent {
    profile_version: DateTime<Utc>,
    chinese: bool,
}

pub(super) struct Reservation {
    actor: DeskActor,
    consent: Consent,
    review_id: i64,
    pub(super) outreach: Vec<(DateTime<Utc>, Value)>,
    pub(super) prior: Option<(DateTime<Utc>, Value)>,
}

impl Reservation {
    pub(super) fn chinese(&self) -> bool {
        self.consent.chinese
    }
}

// Use the same wake lock as booking and market alerts, including for a
// silent review. This serializes the scan of recent receipts with append
// across replicas. A concurrent edit or offboarding wins this pass.
async fn eligible(
    conn: &mut PgConnection,
    actor: DeskActor,
    watches: bool,
) -> Result<Option<Consent>, ApiError> {
    if actor.role != DeskRole::Buyer {
        return Ok(None);
    }
    let now = Utc::now();
    let WakeBudget::Available { remaining } = wake_budget(conn, actor, now).await? else {
        return Ok(None);
    };
    let row: Option<(DateTime<Utc>, Value, bool)> = sqlx::query_as(
        "SELECT p.updated_at, p.quiet_hours,
                coalesce(p.brief_schedule->>'intelligence_language'='zh',false)
         FROM public.trader_desk_profiles p
         JOIN public.users u ON u.id=p.user_id AND u.organization_id=p.organization_id
         JOIN public.organizations g ON g.id=p.organization_id
         WHERE p.user_id=$1 AND p.organization_id=$2 AND p.role='BUYER'
           AND u.status='APPROVED' AND u.role='BUYER' AND NOT u.must_change_password
           AND u.offboarded_at IS NULL AND g.verification_status='APPROVED'
           AND p.brief_schedule->'intelligence_enabled'='true'::jsonb AND p.daily_budget_cents>0
         FOR SHARE OF u, g, p SKIP LOCKED",
    )
    .bind(actor.user_id)
    .bind(actor.organization_id)
    .fetch_optional(&mut *conn)
    .await
    .map_err(|_| ApiError::database())?;
    let Some((profile_version, quiet, chinese)) = row else {
        return Ok(None);
    };
    let observed = Utc::now();
    if observed.date_naive() != now.date_naive()
        || in_quiet_hours(&quiet, observed)
        || (watches && booking::reserve_for_closing(conn, actor, observed, remaining).await?)
    {
        return Ok(None);
    }
    Ok(Some(Consent {
        profile_version,
        chinese,
    }))
}

pub(super) async fn reserve(
    app: &AppState,
    actor: DeskActor,
    digest: String,
    asks: Value,
) -> Result<Option<Reservation>, ApiError> {
    let watches = app.config.phase2.desk.watches_enabled;
    crate::run_admitted(app, move |conn| {
        Box::pin(reserve_on(conn, actor, watches, digest, asks))
    })
    .await
}

async fn reserve_on(
    conn: &mut PgConnection,
    actor: DeskActor,
    watches: bool,
    digest: String,
    asks: Value,
) -> Result<Option<Reservation>, ApiError> {
    let mut tx = conn
        .begin_with(BEGIN)
        .await
        .map_err(|_| ApiError::database())?;
    let Some(consent) = eligible(&mut tx, actor, watches).await? else {
        return Ok(None);
    };
    let recent: bool = sqlx::query_scalar(
        "SELECT EXISTS (
            SELECT 1 FROM public.desk_audit_events
            WHERE user_id=$1 AND organization_id=$2 AND at > statement_timestamp() - interval '24 hours'
              AND ((kind='intelligence_review_started'
                    AND (at > statement_timestamp() - interval '1 hour' OR payload->>'digest'=$3))
               OR (kind='proactive_card_sent' AND payload->>'trigger_kind'='procurement_insight'))
        )",
    )
    .bind(actor.user_id)
    .bind(actor.organization_id)
    .bind(&digest)
    .fetch_one(&mut *tx)
    .await
    .map_err(|_| ApiError::database())?;
    if recent {
        return Ok(None);
    }
    let prior = sqlx::query_as(
        "SELECT at, payload->'asks' FROM public.desk_audit_events
        WHERE user_id=$1 AND organization_id=$2 AND kind='intelligence_review_started'
          AND at > statement_timestamp() - interval '7 days' AND payload ? 'asks'
        ORDER BY at DESC, id DESC LIMIT 1",
    )
    .bind(actor.user_id)
    .bind(actor.organization_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|_| ApiError::database())?;
    // Only delivered insights count as conversations. Silent reviews and
    // failed deliveries must never become "last time I flagged this".
    let outreach = sqlx::query_as(
        "SELECT at, payload->'outreach' FROM public.desk_audit_events
         WHERE user_id=$1 AND organization_id=$2 AND kind='proactive_card_sent'
           AND payload->>'trigger_kind'='procurement_insight' AND payload ? 'outreach'
           AND at > statement_timestamp() - interval '7 days'
         ORDER BY at DESC,id DESC LIMIT 7",
    )
    .bind(actor.user_id)
    .bind(actor.organization_id)
    .fetch_all(&mut *tx)
    .await
    .map_err(|_| ApiError::database())?;
    let review_id = audit::append(
        &mut tx,
        AuditEvent {
            kind: AuditKind::IntelligenceReviewStarted,
            mode: ActorMode::Proactive,
            user_id: Some(actor.user_id),
            organization_id: Some(actor.organization_id),
            thread_id: None,
            payload: json!({"digest": digest, "asks": asks}),
        },
    )
    .await
    .map_err(|_| audit_unavailable())?;
    tx.commit().await.map_err(|_| ApiError::database())?;
    Ok(Some(Reservation {
        actor,
        consent,
        review_id,
        prior,
        outreach,
    }))
}

fn observation_key(observation: &str) -> String {
    let normalized = observation
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase();
    Sha256::digest(normalized.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

pub(super) async fn deliver(
    app: &AppState,
    reservation: Reservation,
    insight: super::Insight,
) -> Result<bool, ApiError> {
    let actor = reservation.actor;
    let watches = app.config.phase2.desk.watches_enabled;
    let event = crate::run_admitted(app, move |conn| {
        Box::pin(store(conn, reservation, watches, insight))
    })
    .await?;
    let Some(event) = event else { return Ok(false) };
    app.desk_feed
        .publish(FeedScope::of(&actor), FeedMessage::ProactiveCard { event });
    Ok(true)
}

async fn store(
    conn: &mut PgConnection,
    reservation: Reservation,
    watches: bool,
    insight: super::Insight,
) -> Result<Option<Value>, ApiError> {
    let super::Insight {
        topic,
        observation,
        question,
        offer,
        booking,
        memory,
    } = insight;
    let Reservation {
        actor,
        consent,
        review_id,
        ..
    } = reservation;
    let mut tx = conn
        .begin_with(BEGIN)
        .await
        .map_err(|_| ApiError::database())?;
    if eligible(&mut tx, actor, watches).await? != Some(consent) {
        return Ok(None);
    }
    // The question can change without the underlying fact changing.
    let key = observation_key(&observation);
    let allowed: bool = sqlx::query_scalar(
        "SELECT EXISTS (
            SELECT 1 FROM public.desk_audit_events
            WHERE id=$3 AND user_id=$1 AND organization_id=$2 AND kind='intelligence_review_started'
              AND at > statement_timestamp() - interval '5 minutes'
        ) AND NOT EXISTS (
            SELECT 1 FROM public.desk_audit_events
            WHERE user_id=$1 AND organization_id=$2 AND kind='proactive_card_sent'
              AND payload->>'trigger_kind'='procurement_insight'
              AND at > statement_timestamp() - interval '7 days'
              AND (at > statement_timestamp() - interval '24 hours' OR payload->>'observation_digest'=$4)
        )",
    )
    .bind(actor.user_id)
    .bind(actor.organization_id)
    .bind(review_id)
    .bind(&key)
    .fetch_one(&mut *tx)
    .await
    .map_err(|_| ApiError::database())?;
    if !allowed {
        return Ok(None);
    }
    let text = format!("{observation} {question}");
    let artifact = DeskArtifact::ProcurementInsight {
        artifact_id: Uuid::new_v4(),
        topic,
        observation,
        question,
        offer,
        booking,
    };
    let event = feed::append_feed_event(
        &mut tx,
        &actor,
        FeedEventKind::ProactiveCard,
        &text,
        &[artifact],
    )
    .await?;
    audit::append(
        &mut tx,
        AuditEvent {
            kind: AuditKind::ProactiveCardSent,
            mode: ActorMode::Proactive,
            user_id: Some(actor.user_id),
            organization_id: Some(actor.organization_id),
            thread_id: Some(feed::feed_thread_id(actor.user_id, actor.organization_id)),
            payload: json!({
                "trigger_kind": "procurement_insight", "outreach":memory,
                "event_id": event["id"], "review_id": review_id, "observation_digest": key,
            }),
        },
    )
    .await
    .map_err(|_| audit_unavailable())?;
    tx.commit().await.map_err(|_| ApiError::database())?;
    Ok(Some(event))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dedup_ignores_spacing_and_case_but_keeps_price_changes() {
        assert_eq!(
            observation_key("  New BID\n$625"),
            observation_key("New bid $625")
        );
        assert_ne!(
            observation_key("New bid $625"),
            observation_key("New bid $625.50")
        );
    }
}
