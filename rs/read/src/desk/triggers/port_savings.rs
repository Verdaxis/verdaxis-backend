//! A buyer can ask once about a saved comparison. The comparison ID names
//! the decision, including an immediate result. A retry can neither change
//! the deadline nor re-enable a spent or cancelled decision.
use super::{
    MIN_COOLDOWN_SECONDS, StoredTrigger, TRIGGER_COLUMNS, TriggerKind, check_limit, owned_triggers,
    trigger_from_row, trigger_not_found,
};
use crate::{
    ApiError, AppState,
    auth::AuthenticatedTransaction,
    desk::{
        DeskActor, amounts,
        artifacts::{DeskArtifact, Provenance},
        audit::{self, ActorMode, AuditEvent, AuditKind},
        audit_unavailable, conflict,
        feed::{self, FeedEventKind, FeedMessage, FeedScope},
        invalid_request,
        orchestrator::DeskRuntime,
        proactive::{
            booking, push,
            reactor::{WakeBudget, wake_budget},
        },
        routes::{
            CONTROL_LOCK, Gate, append_audit, authenticated, body, desk_actor, respond, user_event,
        },
        tools::port_comparison::{self, Baseline, Evidence, Terms},
    },
};
use axum::{
    extract::{Path, Request, State},
    http::{HeaderValue, header},
    response::Response,
};
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::{Connection, PgConnection};
use uuid::Uuid;

pub(super) const PATH: &str = "/api/desk/triggers/from-comparison/{artifact_id}";

/// The historical comparison shown to the buyer belongs to one opportunity,
/// even after the underlying offer disappears or the saved alert is removed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Notice {
    pub trigger_id: Uuid,
    pub expires_at: DateTime<Utc>,
    pub comparison: Evidence,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baseline: Option<Baseline>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Start {
    expires_at: String,
}

pub(super) fn immutable() -> ApiError {
    invalid_request(
        "Start a one-time alert from a saved port comparison. To change it, cancel the old alert first.",
    )
}

fn changed() -> ApiError {
    conflict(
        "PORT_COMPARISON_CHANGED",
        "Recheck the comparison and its costs before starting an alert.",
    )
}

fn has_target(terms: &Terms) -> bool {
    terms
        .min_net_savings_usd
        .as_deref()
        .and_then(amounts::parse_exact)
        .is_some_and(|value| value > rust_decimal::Decimal::ZERO)
}

fn enabled(app: &AppState, actor: DeskActor) -> bool {
    let desk = &app.config.phase2.desk;
    desk.proactive_enabled && port_comparison::eligible(desk, actor)
}

// Audit tombstones establish cancellation only. Do not read prices or buyer
// terms to restore a terminal state. All identifiers are scoped to this owner.
const REMOVED: &str = "EXISTS(SELECT FROM public.desk_audit_events
    WHERE user_id=$1 AND organization_id=$2 AND kind='trigger_deleted'
      AND payload->'trigger'->>'kind'='port_savings' AND payload->'trigger'->>'id'=$3::uuid::text)";

#[derive(sqlx::FromRow)]
struct Decision {
    enabled: bool,
    last_fired_at: Option<DateTime<Utc>>,
    expires_at: Option<DateTime<Utc>>,
    already_met: bool,
}

impl Decision {
    fn status(&self, now: DateTime<Utc>) -> &'static str {
        if self.last_fired_at.is_some() {
            "fired"
        } else if !self.enabled && self.already_met {
            "already_met"
        } else if self.expires_at.is_some_and(|deadline| deadline <= now) {
            "expired"
        } else if self.enabled && self.expires_at.is_some() {
            "active"
        } else {
            "inactive"
        }
    }
}

/// Restore exactly one comparison's state without returning old prices or
/// admitting spent one-shots to the capped list of active alerts.
pub(super) async fn decision(
    conn: &mut PgConnection,
    actor: DeskActor,
    id: Uuid,
) -> Result<Option<Value>, ApiError> {
    let sql = format!(
        "SELECT enabled, last_fired_at, expires_at, config ? 'decision' AS already_met
           FROM public.desk_proactive_triggers
          WHERE user_id=$1 AND organization_id=$2 AND id=$3 AND kind='port_savings'
          UNION ALL SELECT false,NULL,NULL,false WHERE {REMOVED} LIMIT 1"
    );
    let state: Option<Decision> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(actor.user_id)
        .bind(actor.organization_id)
        .bind(id)
        .fetch_optional(conn)
        .await
        .map_err(|_| ApiError::database())?;
    Ok(state.map(|row| json!({"id":id,"watch_status":row.status(Utc::now())})))
}

pub(super) fn project(trigger: &StoredTrigger, row: &mut Value, now: DateTime<Utc>) {
    let status = Decision {
        enabled: trigger.enabled,
        last_fired_at: trigger.last_fired_at,
        expires_at: trigger.expires_at,
        already_met: trigger.config["decision"].is_object(),
    }
    .status(now);
    row["config"] = trigger.config["terms"].clone();
    row["enabled"] = json!(status == "active");
    row["watch_status"] = json!(status);
    row["expires_at"] = json!(trigger.expires_at);
}

fn receipt(trigger: &StoredTrigger, deadline: DateTime<Utc>) -> Result<Value, ApiError> {
    if trigger.kind != TriggerKind::PortSavings || trigger.expires_at != Some(deadline) {
        return Err(conflict(
            "TRIGGER_CHANGED",
            "This comparison already has a different decision.",
        ));
    }
    let mut response = json!({"trigger":trigger.to_json()});
    if response["trigger"]["watch_status"] == "already_met" {
        response["comparison"] = trigger.config["decision"].clone();
    }
    Ok(response)
}

pub(super) async fn save(
    State(runtime): State<DeskRuntime>,
    Path(id): Path<Uuid>,
    request: Request,
) -> Response {
    let app = runtime.app.clone();
    let headers = request.headers().clone();
    let input = body::<Start>(request).await;
    let result = authenticated(
        &runtime,
        &headers,
        "POST",
        PATH,
        Gate::ActiveTrader,
        move |tx| {
            Box::pin(async move {
                let actor = desk_actor(tx)?;
                if !enabled(&app, actor) {
                    return Err(conflict(
                        "PORT_SAVINGS_UNAVAILABLE",
                        "Port alerts are unavailable for this account.",
                    ));
                }
                save_in(tx, &app, actor, id, input?).await
            })
        },
    )
    .await;
    let mut response = respond(result);
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store"),
    );
    response
}

/// The application takes a user lock before entering this transaction. Other
/// saves, cancellations and chat submissions for this owner must wait for it.
async fn save_in(
    tx: &mut AuthenticatedTransaction<'_>,
    app: &AppState,
    actor: DeskActor,
    id: Uuid,
    input: Start,
) -> Result<Value, ApiError> {
    let deadline = parse_deadline(&input.expires_at)?;
    let database = |_| ApiError::database();
    let query = format!(
        "SELECT {TRIGGER_COLUMNS} FROM public.desk_proactive_triggers t
         WHERE t.id=$1 AND t.user_id=$2 AND t.organization_id=$3 FOR UPDATE"
    );
    if let Some(existing) = sqlx::query(sqlx::AssertSqlSafe(query))
        .bind(id)
        .bind(actor.user_id)
        .bind(actor.organization_id)
        .fetch_optional(tx.connection())
        .await
        .map_err(database)?
    {
        return receipt(&trigger_from_row(&existing)?, deadline);
    }
    let deleted: bool = sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT {REMOVED}")))
        .bind(actor.user_id)
        .bind(actor.organization_id)
        .bind(id)
        .fetch_one(tx.connection())
        .await
        .map_err(database)?;
    if deleted {
        return Err(conflict("TRIGGER_REMOVED", "This alert was cancelled."));
    }
    let (terms, observed) = saved_terms(tx.connection(), actor, id).await?;
    if !has_target(&terms) {
        return Err(invalid_request(
            "Choose a positive net savings target in USD before starting an alert.",
        ));
    }
    let now = Utc::now();
    if deadline <= now || deadline > now + Duration::hours(24) {
        return Err(invalid_request(
            "Choose a future alert deadline within 24 hours.",
        ));
    }
    // A slow tab must not silently add time to what the buyer reviewed.
    // Retries above are receipts for an earlier decision, never new starts.
    if observed > now || deadline - observed > Duration::hours(24) {
        return Err(changed());
    }
    for row in owned_triggers(tx.connection(), &actor).await? {
        if row.kind == TriggerKind::PortSavings {
            let other: Terms =
                serde_json::from_value(row.config["terms"].clone()).map_err(|_| changed())?;
            if same_route(&terms, &other) {
                return Err(conflict(
                    "TRIGGER_EXISTS",
                    "An alert already covers these ports, fuel and quantity. Cancel it before changing the costs.",
                ));
            }
        }
    }

    let comparison = port_comparison::read(tx.connection(), app, actor, Utc::now(), terms).await?;
    let decision_at = Utc::now();
    if deadline <= decision_at {
        return Err(changed());
    }
    let met = comparison.qualifies(decision_at);
    let mut config = json!({"terms":comparison.terms});
    if met {
        // A successful comparison is already the answer. Store it once for a
        // lost HTTP reply. It never acquires a wake or an active alert slot.
        config["decision"] = json!(comparison);
    } else {
        check_limit(tx.connection(), &actor).await?;
        config["baseline"] = json!(comparison.baseline(decision_at));
    }

    let sql = format!(
        "INSERT INTO public.desk_proactive_triggers AS t
         (id,user_id,organization_id,kind,config,enabled,cooldown_seconds,expires_at,created_at,updated_at)
         VALUES ($1,$2,$3,'port_savings',$4,$5,$6,$7,$8,$8) RETURNING {TRIGGER_COLUMNS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(actor.user_id)
        .bind(actor.organization_id)
        .bind(config)
        .bind(!met)
        .bind(MIN_COOLDOWN_SECONDS)
        .bind(deadline)
        .bind(decision_at)
        .fetch_one(tx.connection())
        .await
        .map_err(database)?;
    let trigger = trigger_from_row(&row)?;
    let result = receipt(&trigger, deadline)?;
    let event = user_event(
        &actor,
        AuditKind::TriggerCreated,
        json!({"trigger":{"id":id,"kind":"port_savings","expires_at":deadline,
            "watch_status":result["trigger"]["watch_status"]}}),
    );
    append_audit(tx.connection(), event).await?;
    Ok(result)
}

fn parse_deadline(text: &str) -> Result<DateTime<Utc>, ApiError> {
    // PostgreSQL stores microseconds. Reject a finer request rather than
    // truncate it and make an otherwise identical retry look like an edit.
    DateTime::parse_from_rfc3339(text)
        .ok()
        .filter(|value| {
            (text.ends_with('Z') || text.ends_with("+00:00"))
                && value.timestamp_subsec_nanos().is_multiple_of(1_000)
        })
        .map(|value| value.with_timezone(&Utc))
        .ok_or_else(|| invalid_request("Specify the UTC alert deadline."))
}

fn same_route(left: &Terms, right: &Terms) -> bool {
    left.market_product == right.market_product
        && left.planned_port == right.planned_port
        && left.alternate_port == right.alternate_port
        && amounts::parse_exact(&left.quantity_mt) == amounts::parse_exact(&right.quantity_mt)
}

/// The user's click chooses one saved artifact. A correction in this thread
/// makes the earlier comparison ineligible even if its quotes are still fresh.
/// A named voyage can change independently. Only fixed buyer assumptions
/// may back this one-shot alert, never a snapshot of a mutable voyage.
async fn saved_terms(
    conn: &mut PgConnection,
    actor: DeskActor,
    id: Uuid,
) -> Result<(Terms, DateTime<Utc>), ApiError> {
    let records: Vec<(Value, bool)> = sqlx::query_as(
        "SELECT e.artifacts->0,
         coalesce(d.status='open' AND e.mode IN ('type','dictate')
           AND e.content->>'stopped' IS NULL AND e.content->'guard'->'replaced'='false'::jsonb
           AND jsonb_array_length(e.artifacts)=1
           AND coalesce(e.artifacts->0->'voyage_linked', 'false'::jsonb)='false'::jsonb
           AND e.content->'turn_evidence'->1 IS NULL
           AND e.content->'turn_evidence'->0->>'voyage_source' IS NULL
           AND e.content->'turn_evidence'->0->'port_comparison'=e.artifacts->0->'comparison'
           AND NOT EXISTS (SELECT 1 FROM public.desk_events later
               WHERE later.thread_id=e.thread_id AND later.seq>e.seq)
           AND EXISTS (SELECT 1 FROM public.desk_turn_attempts a
               JOIN public.desk_events source ON source.id=a.user_event_id AND source.thread_id=a.thread_id
               WHERE source.id::text=e.content->>'reply_to' AND source.seq=e.seq-1
                 AND source.kind IN ('user_text','user_voice') AND source.mode=e.mode
                 AND source.content->>'attached_untrusted_text' IS NULL
                 AND source.user_id=e.user_id AND source.organization_id=e.organization_id
                 AND a.thread_id=e.thread_id
                 AND a.user_id=e.user_id AND a.organization_id=e.organization_id
                 AND a.status='completed'), false)
        FROM public.desk_events e JOIN public.desk_threads d ON d.id=e.thread_id
          AND d.user_id=e.user_id AND d.organization_id=e.organization_id
        WHERE e.user_id=$1 AND e.organization_id=$2 AND e.kind='assistant_turn'
          AND e.artifacts->0->>'artifact_type'='port_comparison' AND e.artifacts->0->>'artifact_id'=$3
        LIMIT 2 FOR SHARE OF d",
    )
    .bind(actor.user_id)
    .bind(actor.organization_id)
    .bind(id.to_string())
    .fetch_all(conn)
    .await
    .map_err(|_| ApiError::database())?;
    let [(card, current)] = records.as_slice() else {
        return Err(trigger_not_found());
    };
    if !current {
        return Err(changed());
    }
    let DeskArtifact::PortComparison { comparison, .. } =
        serde_json::from_value(card.clone()).map_err(|_| changed())?
    else {
        return Err(changed());
    };
    if comparison.availability_window != "SPOT" {
        return Err(changed());
    }
    Ok((comparison.terms, comparison.as_of))
}

pub(in crate::desk) fn validity(
    comparison: &Evidence,
    deadline: DateTime<Utc>,
    now: DateTime<Utc>,
) -> Option<DateTime<Utc>> {
    if now >= deadline || !comparison.qualifies(now) {
        return None;
    }
    Some(
        deadline
            .min(comparison.planned.as_ref()?.expires_at)
            .min(comparison.alternate.as_ref()?.expires_at),
    )
}

/// Use the regular bounded market scan. It selects candidates, never their
/// prices or authority. Only the transaction winning the claim can publish.
pub(in crate::desk) async fn evaluate(
    app: &AppState,
    actor: DeskActor,
    trigger: StoredTrigger,
    now: DateTime<Utc>,
) -> Result<(), ApiError> {
    if !enabled(app, actor)
        || trigger.kind != TriggerKind::PortSavings
        || trigger.user_id != actor.user_id
        || trigger.organization_id != actor.organization_id
        || !trigger.enabled
        || trigger.last_fired_at.is_some()
        || trigger.expires_at.is_none_or(|expiry| now >= expiry)
    {
        return Ok(());
    }
    let id = trigger.id;
    let state = app.clone();
    let posted = crate::run_admitted(app, move |conn| {
        Box::pin(async move { store(conn, &state, actor, &trigger, now).await })
    })
    .await?;
    if let Some((event, until)) = posted {
        let event_id = event["id"].as_str().and_then(|s| s.parse().ok());
        app.desk_feed
            .publish(FeedScope::of(&actor), FeedMessage::ProactiveCard { event });
        if let Some(event_id) = event_id {
            push::dispatch_port_savings(app, actor, id, event_id, until);
        }
    }
    Ok(())
}

async fn store(
    conn: &mut PgConnection,
    app: &AppState,
    actor: DeskActor,
    trigger: &StoredTrigger,
    now: DateTime<Utc>,
) -> Result<Option<(Value, DateTime<Utc>)>, ApiError> {
    let Some(deadline) = trigger.expires_at else {
        return Ok(None);
    };
    let database = |_| ApiError::database();
    let mut tx = conn
        .begin_with("BEGIN ISOLATION LEVEL READ COMMITTED READ WRITE")
        .await
        .map_err(database)?;
    let controls: bool = sqlx::query_scalar("SELECT pg_try_advisory_xact_lock_shared($1)")
        .bind(CONTROL_LOCK)
        .fetch_one(&mut *tx)
        .await
        .map_err(database)?;
    if !controls {
        return Ok(None);
    }
    // Leave a capped or paused comparison armed. It must qualify again on
    // a later pass, and existing imminent bookings keep their reserved wakes.
    let now = now.max(Utc::now());
    let WakeBudget::Available { remaining } = wake_budget(&mut tx, actor, now).await? else {
        return Ok(None);
    };
    if app.config.phase2.desk.watches_enabled
        && booking::reserve_for_closing(&mut tx, actor, now, remaining).await?
    {
        return Ok(None);
    }
    // A save, cancellation, profile edit or offboarding in progress wins
    // this pass. Reject stale scan rows and read the two asks after locking.
    let locked: Option<Uuid> = sqlx::query_scalar(
        "SELECT t.id FROM public.desk_proactive_triggers t
         JOIN public.users u ON u.id=t.user_id AND u.organization_id=t.organization_id
         JOIN public.organizations g ON g.id=t.organization_id
         WHERE t.id=$1 AND t.user_id=$2 AND t.organization_id=$3
           AND t.kind='port_savings' AND t.enabled AND t.last_fired_at IS NULL
           AND t.config=$4 AND t.expires_at=$5 AND t.updated_at=$6
           AND t.expires_at>GREATEST($7,clock_timestamp())
           AND u.status='APPROVED' AND u.role='BUYER' AND NOT u.must_change_password
           AND u.offboarded_at IS NULL AND g.verification_status='APPROVED' AND g.provenance='REAL'
         FOR UPDATE OF t SKIP LOCKED FOR SHARE OF u, g SKIP LOCKED",
    )
    .bind(trigger.id)
    .bind(actor.user_id)
    .bind(actor.organization_id)
    .bind(&trigger.config)
    .bind(deadline)
    .bind(trigger.updated_at)
    .bind(now)
    .fetch_optional(&mut *tx)
    .await
    .map_err(database)?;
    if locked.is_none() {
        return Ok(None);
    }
    let terms: Terms =
        serde_json::from_value(trigger.config["terms"].clone()).map_err(|_| changed())?;
    if !has_target(&terms) {
        return Ok(None);
    }
    let comparison = port_comparison::read(&mut tx, app, actor, now.max(Utc::now()), terms).await?;
    let fired = now.max(Utc::now());
    let Some(until) = validity(&comparison, deadline, fired) else {
        return Ok(None);
    };
    let Some(result) = &comparison.result else {
        return Ok(None);
    };
    let summary = format!(
        "At {} UTC, {} was USD {} cheaper than {} for {} MT after your costs. Recheck both offers before deciding.",
        comparison.as_of.format("%Y-%m-%d %H:%M:%S"),
        comparison.terms.alternate_port,
        result.net_savings_usd,
        comparison.terms.planned_port,
        comparison.terms.quantity_mt
    );
    let claimed = sqlx::query(
        "UPDATE public.desk_proactive_triggers SET enabled=false, last_fired_at=$2, updated_at=$2
          WHERE id=$1 AND enabled AND last_fired_at IS NULL AND clock_timestamp()<$3",
    )
    .bind(trigger.id)
    .bind(fired)
    .bind(until)
    .execute(&mut *tx)
    .await
    .map_err(database)?;
    if claimed.rows_affected() != 1 {
        return Ok(None);
    }
    let card = DeskArtifact::ProactiveOpportunity {
        artifact_id: Uuid::new_v4(),
        trigger_kind: trigger.kind.as_str().to_owned(),
        headline: "Port comparison".to_owned(),
        summary: summary.clone(),
        morning_brief: None,
        annual_availability: None,
        price_alert: None,
        savings_usd_per_mt: None,
        recommended_proposal_id: None,
        provenance: Provenance::Live,
        port_savings: Some(Box::new(Notice {
            trigger_id: trigger.id,
            expires_at: deadline,
            baseline: Baseline::verified(
                &trigger.config["baseline"],
                trigger.created_at,
                &comparison,
                &app.policy,
            ),
            comparison,
        })),
    };
    let event = feed::append_feed_event(
        &mut tx,
        &actor,
        FeedEventKind::ProactiveCard,
        &summary,
        &[card],
    )
    .await?;
    audit::append(&mut tx, AuditEvent {
        kind: AuditKind::ProactiveCardSent,
        mode: ActorMode::Proactive,
        user_id: Some(actor.user_id),
        organization_id: Some(actor.organization_id),
        thread_id: event["thread_id"].as_str().and_then(|id| id.parse().ok()),
        payload: json!({"trigger_id":trigger.id, "trigger_kind":"port_savings","event_id":event["id"]}),
    }).await.map_err(|_| audit_unavailable())?;
    // A slow feed or audit lock can outlive an ask. Roll back the claim as
    // well as the event in that case, leaving no stale one-shot decision.
    if Utc::now() >= until {
        return Ok(None);
    }
    tx.commit().await.map_err(database)?;
    Ok(Some((event, until)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_shot_requires_an_unambiguous_exact_deadline() {
        let expected = parse_deadline("2027-01-01T00:00:00.123000Z").unwrap();
        assert_eq!(
            parse_deadline("2027-01-01T00:00:00.123+00:00").unwrap(),
            expected
        );
        for bad in [
            "2027-02-29T00:00:00Z",
            "2027-01-01T00:00:00.1230001Z",
            "2027-01-01T00:00:00",
            "2027-01-01T08:00:00+08:00",
        ] {
            assert!(parse_deadline(bad).is_err(), "{bad}");
        }
        assert!(
            serde_json::from_value::<Start>(json!({"expires_at":expected,"config":{}})).is_err()
        );
    }

    #[test]
    fn the_deadline_excludes_its_boundary_and_cannot_change_a_terminal_receipt() {
        let now = Utc::now();
        let mut row = StoredTrigger {
            id: Uuid::new_v4(),
            user_id: Uuid::new_v4(),
            organization_id: Uuid::new_v4(),
            kind: TriggerKind::PortSavings,
            config: json!({"terms":{"quantity_mt":"500"}}),
            enabled: true,
            cooldown_seconds: MIN_COOLDOWN_SECONDS,
            last_fired_at: None,
            expires_at: Some(now),
            created_at: now - Duration::minutes(5),
            updated_at: now,
        };
        let mut view = Value::Null;
        project(&row, &mut view, now - Duration::microseconds(1));
        assert_eq!(view["watch_status"], "active");
        project(&row, &mut view, now);
        assert_eq!(view["watch_status"], "expired");
        assert_eq!(view["enabled"], false);
        row.enabled = false;
        row.config["decision"] = json!({"as_of":row.created_at});
        let saved = receipt(&row, now).unwrap();
        assert_eq!(saved["trigger"]["watch_status"], "already_met");
        assert_eq!(saved["comparison"], row.config["decision"]);
        assert_eq!(saved["trigger"]["config"], row.config["terms"]);
        assert!(receipt(&row, now + Duration::seconds(1)).is_err());
        row.config = json!({"terms":{"quantity_mt":"500"}});
        row.last_fired_at = Some(row.created_at);
        assert_eq!(row.to_json()["watch_status"], "fired");
        assert!(receipt(&row, now).unwrap().get("comparison").is_none());
    }
}
