//! Shared lifecycle of buyer-approved, expiring one-shot alerts. The server
//! uses the reviewed artifact ID for the decision, including a quiet result.
//! A spent decision can never be edited, re-enabled or fired a second time.
use super::{
    MIN_COOLDOWN_SECONDS, StoredTrigger, TRIGGER_COLUMNS, TriggerKind, check_limit, physical_offer,
    port_savings, trigger_from_row, trigger_not_found,
};
use crate::{
    ApiError, AppState,
    desk::{
        DeskActor, DeskRole,
        artifacts::DeskArtifact,
        audit::{self, ActorMode, AuditEvent, AuditKind},
        audit_unavailable, conflict,
        feed::{self, FeedEventKind, FeedMessage, FeedScope},
        orchestrator::port_voyage::Source,
        proactive::{
            booking, push,
            reactor::{WakeBudget, wake_budget},
        },
        routes::{CONTROL_LOCK, append_audit, user_event},
    },
};
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use sqlx::{Connection, PgConnection};
use uuid::Uuid;

// Deleting a spent alert still revokes queued pushes. A stale settings
// client must not turn a previous fire into a cancellation on reload. Never
// recover amounts or terms, or accept an active state, from an audit row.
async fn deleted_status(
    conn: &mut PgConnection,
    actor: DeskActor,
    id: Uuid,
    kind: TriggerKind,
) -> Result<Option<String>, ApiError> {
    sqlx::query_scalar(
        "SELECT CASE WHEN payload->'trigger'->>'watch_status' IN ('fired','already_met','expired')
                 THEN payload->'trigger'->>'watch_status' ELSE 'inactive' END
           FROM public.desk_audit_events
          WHERE user_id=$1 AND organization_id=$2 AND kind='trigger_deleted'
            AND payload->'trigger'->>'kind'=$4 AND payload->'trigger'->>'id'=$3::uuid::text
          LIMIT 1",
    )
    .bind(actor.user_id)
    .bind(actor.organization_id)
    .bind(id)
    .bind(kind.as_str())
    .fetch_optional(conn)
    .await
    .map_err(|_| ApiError::database())
}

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

/// Restore exactly one alert's state without returning old prices or
/// admitting spent one-shots to the capped list of active alerts.
pub(super) async fn decision(
    conn: &mut PgConnection,
    actor: DeskActor,
    id: Uuid,
    kind: TriggerKind,
) -> Result<Option<Value>, ApiError> {
    let state: Option<Decision> = sqlx::query_as(
        "SELECT enabled, last_fired_at, expires_at, config ? 'decision' AS already_met
           FROM public.desk_proactive_triggers
          WHERE user_id=$1 AND organization_id=$2 AND id=$3 AND kind=$4",
    )
    .bind(actor.user_id)
    .bind(actor.organization_id)
    .bind(id)
    .bind(kind.as_str())
    .fetch_optional(&mut *conn)
    .await
    .map_err(|_| ApiError::database())?;
    let status = match state {
        Some(row) => Some(row.status(Utc::now()).to_owned()),
        None => deleted_status(conn, actor, id, kind).await?,
    };
    Ok(status.map(|status| json!({"id":id,"watch_status":status})))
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
    if trigger.kind == TriggerKind::PortSavings
        && let Some(voyage) = port_savings::display(&trigger.config)
    {
        row["voyage"] = json!(voyage);
    }
    row["enabled"] = json!(status == "active");
    row["watch_status"] = json!(status);
    row["expires_at"] = json!(trigger.expires_at);
}

/// Authenticated commands hold the user lock. Look up an existing decision
/// before inspecting the current feature flag, chat or watch revision.
pub(super) async fn prior(
    conn: &mut PgConnection,
    actor: DeskActor,
    id: Uuid,
    kind: TriggerKind,
) -> Result<Option<StoredTrigger>, ApiError> {
    let database = |_| ApiError::database();
    let query = format!(
        "SELECT {TRIGGER_COLUMNS} FROM public.desk_proactive_triggers t
         WHERE t.id=$1 AND t.user_id=$2 AND t.organization_id=$3 FOR UPDATE"
    );
    if let Some(existing) = sqlx::query(sqlx::AssertSqlSafe(query))
        .bind(id)
        .bind(actor.user_id)
        .bind(actor.organization_id)
        .fetch_optional(&mut *conn)
        .await
        .map_err(database)?
    {
        let stored = trigger_from_row(&existing)?;
        if stored.kind != kind {
            return Err(conflict(
                "TRIGGER_CHANGED",
                "This alert already has a different decision.",
            ));
        }
        return Ok(Some(stored));
    }
    if deleted_status(conn, actor, id, kind).await?.is_some() {
        return Err(conflict("TRIGGER_REMOVED", "This alert was cancelled."));
    }
    Ok(None)
}

pub(super) struct Approval {
    pub id: Uuid,
    pub kind: TriggerKind,
    pub config: Value,
    pub deadline: DateTime<Utc>,
    pub decision_at: DateTime<Utc>,
}

pub(super) async fn insert(
    conn: &mut PgConnection,
    actor: DeskActor,
    approval: Approval,
) -> Result<StoredTrigger, ApiError> {
    let Approval {
        id,
        kind,
        config,
        deadline,
        decision_at,
    } = approval;
    let met = config["decision"].is_object();
    if !met {
        check_limit(conn, &actor).await?;
    }
    let database = |_| ApiError::database();
    let sql = format!(
        "INSERT INTO public.desk_proactive_triggers AS t
         (id,user_id,organization_id,kind,config,enabled,cooldown_seconds,expires_at,created_at,updated_at)
         VALUES ($1,$2,$3,$9,$4,$5,$6,$7,$8,$8) RETURNING {TRIGGER_COLUMNS}"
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
        .bind(kind.as_str())
        .fetch_one(&mut *conn)
        .await
        .map_err(database)?;
    let trigger = trigger_from_row(&row)?;

    let event = user_event(
        &actor,
        AuditKind::TriggerCreated,
        json!({"trigger":{"id":id,"kind":kind,"expires_at":deadline,
            "watch_status":trigger.to_json()["watch_status"]}}),
    );
    append_audit(&mut *conn, event).await?;
    Ok(trigger)
}

/// Only the owner's latest, single, completed response can be approved.
/// Compare the private evidence with the public terms for this exact card.
pub(super) async fn saved_card(
    conn: &mut PgConnection,
    actor: DeskActor,
    id: Uuid,
    kind: TriggerKind,
) -> Result<(DeskArtifact, Option<Source>), ApiError> {
    let (artifact_type, changed): (&str, fn() -> ApiError) = match kind {
        TriggerKind::PortSavings => ("port_comparison", port_savings::changed),
        TriggerKind::PhysicalOffer => ("physical_offer_draft", physical_offer::changed),
        _ => return Err(trigger_not_found()),
    };
    let records: Vec<(Value, Option<Value>, bool)> = sqlx::query_as(
        "SELECT e.artifacts->0, e.content->'turn_evidence'->0->'voyage_source',
         coalesce(d.status='open' AND e.mode IN ('type','dictate','call')
           AND e.content->>'stopped' IS NULL AND e.content->'guard'->'replaced'='false'::jsonb
           AND jsonb_array_length(e.artifacts)=1
           AND jsonb_typeof(e.content->'turn_evidence')='array'
           AND e.content->'turn_evidence'->1 IS NULL
           AND CASE WHEN coalesce(e.artifacts->0->'voyage_linked', 'false'::jsonb)='false'::jsonb
             THEN e.artifacts->0->'voyage' IS NULL
               AND e.content->'turn_evidence'->0->'voyage' IS NULL
               AND e.content->'turn_evidence'->0->'voyage_source' IS NULL
             ELSE $4='port_comparison' AND e.artifacts->0->'voyage_linked'='true'::jsonb
               AND jsonb_typeof(e.artifacts->0->'voyage')='object'
               AND e.artifacts->0->'voyage'=e.content->'turn_evidence'->0->'voyage'
               AND jsonb_typeof(e.content->'turn_evidence'->0->'voyage_source')='object' END
           AND CASE WHEN $4='physical_offer_draft' THEN
               e.content->'turn_evidence'=jsonb_build_array(jsonb_build_object('physical_offer',e.artifacts->0->'terms'))
               ELSE e.content->'turn_evidence'->0->'port_comparison'=e.artifacts->0->'comparison' END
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
          AND e.artifacts->0->>'artifact_type'=$4 AND e.artifacts->0->>'artifact_id'=$3
        LIMIT 2 FOR SHARE OF d",
    )
    .bind(actor.user_id)
    .bind(actor.organization_id)
    .bind(id.to_string())
    .bind(artifact_type)
    .fetch_all(conn)
    .await
    .map_err(|_| ApiError::database())?;
    let [(card, source, current)] = records.as_slice() else {
        return Err(trigger_not_found());
    };
    if !current {
        return Err(changed());
    }
    let source = source
        .clone()
        .map(serde_json::from_value)
        .transpose()
        .map_err(|_| changed())?;
    Ok((
        serde_json::from_value(card.clone()).map_err(|_| changed())?,
        source,
    ))
}

pub(super) struct Opportunity {
    pub until: DateTime<Utc>,
    pub summary: String,
    pub card: DeskArtifact,
}

pub(in crate::desk) fn eligible(app: &AppState, actor: DeskActor, kind: TriggerKind) -> bool {
    match kind {
        TriggerKind::PortSavings => port_savings::enabled(app, actor),
        TriggerKind::PhysicalOffer => physical_offer::eligible(&app.config.phase2.desk, actor),
        _ => false,
    }
}

/// Never wait behind an administrator while holding the buyer lock. The
/// shared transaction lock keeps the pause and cap stable until commit.
pub(super) async fn controls_ready(conn: &mut PgConnection) -> Result<bool, ApiError> {
    sqlx::query_scalar("SELECT pg_try_advisory_xact_lock_shared($1)")
        .bind(CONTROL_LOCK)
        .fetch_one(conn)
        .await
        .map_err(|_| ApiError::database())
}

/// The newest alert of a buyer at the page boundary can be just beyond
/// that boundary. Read at most one more page for these same buyers. Only
/// live, enabled one-shots are candidates and nothing here moves the cursor.
pub(in crate::desk) async fn beyond_page(
    conn: &mut PgConnection,
    page: &[Uuid],
    kinds: &[&str],
    now: DateTime<Utc>,
    limit: i64,
) -> Result<Vec<(DeskActor, StoredTrigger)>, ApiError> {
    let sql = format!(
        "WITH owners AS (
            SELECT DISTINCT user_id, organization_id FROM public.desk_proactive_triggers
             WHERE id=ANY($1::uuid[]) AND enabled AND kind NOT IN ('port_savings','physical_offer')
         )
         SELECT {TRIGGER_COLUMNS} FROM owners o
         JOIN public.desk_proactive_triggers t ON t.user_id=o.user_id AND t.organization_id=o.organization_id
         JOIN public.users u ON u.id=t.user_id AND u.organization_id=t.organization_id
         WHERE t.enabled AND t.last_fired_at IS NULL AND t.id<>ALL($1::uuid[])
           AND t.kind=ANY($2::text[]) AND t.expires_at>GREATEST($3,statement_timestamp())
           AND u.role='BUYER' AND u.status='APPROVED' AND u.offboarded_at IS NULL
           AND u.email_verified AND NOT u.must_change_password
         ORDER BY t.expires_at,t.created_at,t.id LIMIT $4"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(page)
        .bind(kinds)
        .bind(now)
        .bind(limit)
        .fetch_all(conn)
        .await
        .map_err(|_| ApiError::database())?;
    rows.iter()
        .map(|row| {
            let trigger = trigger_from_row(row)?;
            let actor = DeskActor {
                user_id: trigger.user_id,
                organization_id: trigger.organization_id,
                role: DeskRole::Buyer,
            };
            Ok((actor, trigger))
        })
        .collect()
}

/// A scan selects candidates, never their prices or authority. Only the
/// transaction winning the claim can publish.
pub(in crate::desk) async fn evaluate(
    app: &AppState,
    actor: DeskActor,
    trigger: StoredTrigger,
    now: DateTime<Utc>,
) -> Result<(), ApiError> {
    if !eligible(app, actor, trigger.kind)
        || trigger.user_id != actor.user_id
        || trigger.organization_id != actor.organization_id
        || !trigger.enabled
        || trigger.config.get("decision").is_some()
        || trigger.last_fired_at.is_some()
        || trigger.expires_at.is_none_or(|expiry| now >= expiry)
    {
        return Ok(());
    }
    let id = trigger.id;
    let kind = trigger.kind;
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
            push::dispatch_one_shot(app, actor, kind, id, event_id, until);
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
    // desk_events.created_at defaults to transaction time. A pass spanning
    // UTC midnight must compete for a new day's budget on the next tick.
    let day = Utc::now().date_naive();
    let mut tx = conn
        .begin_with("BEGIN ISOLATION LEVEL READ COMMITTED READ WRITE")
        .await
        .map_err(database)?;
    if !controls_ready(&mut tx).await? {
        return Ok(None);
    }
    // Leave a capped or paused alert armed. It must qualify again on
    // a later pass, and existing imminent bookings keep their reserved wakes.
    let now = now.max(Utc::now());
    let WakeBudget::Available { remaining } = wake_budget(&mut tx, actor, now).await? else {
        return Ok(None);
    };
    // A save, cancellation, profile edit or offboarding in progress wins
    // this pass. Reject stale scan rows and read the market after locking.
    let locked: Option<Uuid> = sqlx::query_scalar(
        "SELECT t.id FROM public.desk_proactive_triggers t
         JOIN public.users u ON u.id=t.user_id AND u.organization_id=t.organization_id
         JOIN public.organizations g ON g.id=t.organization_id
         WHERE t.id=$1 AND t.user_id=$2 AND t.organization_id=$3
           AND t.kind=$8 AND t.enabled AND t.last_fired_at IS NULL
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
    .bind(trigger.kind.as_str())
    .fetch_optional(&mut *tx)
    .await
    .map_err(database)?;
    if locked.is_none() {
        return Ok(None);
    }
    let observed = now.max(Utc::now());
    // Booking changes lock the buyer FOR UPDATE. Count the imminent
    // deadlines after locking this buyer, including any just saved.
    if app.config.phase2.desk.watches_enabled
        && booking::reserve_for_closing(&mut tx, actor, observed, remaining).await?
    {
        return Ok(None);
    }
    let opportunity = match trigger.kind {
        TriggerKind::PortSavings => {
            port_savings::opportunity(&mut tx, app, actor, trigger, observed).await?
        }
        TriggerKind::PhysicalOffer => {
            physical_offer::opportunity(&mut tx, app, actor, trigger, observed).await?
        }
        _ => return Ok(None),
    };
    let Some(Opportunity {
        until,
        summary,
        card,
    }) = opportunity
    else {
        return Ok(None);
    };
    let fired = observed.max(Utc::now());
    if fired >= until || until > deadline {
        return Ok(None);
    }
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
    let event = feed::append_feed_event(
        &mut tx,
        &actor,
        FeedEventKind::ProactiveCard,
        &summary,
        std::slice::from_ref(&card),
    )
    .await?;
    audit::append(&mut tx, AuditEvent {
        kind: AuditKind::ProactiveCardSent,
        mode: ActorMode::Proactive,
        user_id: Some(actor.user_id),
        organization_id: Some(actor.organization_id),
        thread_id: event["thread_id"].as_str().and_then(|id| id.parse().ok()),
        payload: json!({"trigger_id":trigger.id, "trigger_kind":trigger.kind,"event_id":event["id"]}),
    }).await.map_err(|_| audit_unavailable())?;
    // A slow feed or audit lock can outlive an ask. Roll back the claim as
    // well as the event in that case, leaving no stale one-shot decision.
    let confirmed = match &card {
        DeskArtifact::ProactiveOpportunity {
            physical_offer_alert: Some(notice),
            port_savings: None,
            ..
        } => physical_offer::recheck(&mut tx, app, actor, notice).await?,
        DeskArtifact::ProactiveOpportunity {
            port_savings: Some(notice),
            physical_offer_alert: None,
            ..
        } => {
            port_savings::recheck(
                &mut tx,
                app,
                actor,
                &notice.comparison,
                notice.expires_at,
                &trigger.config,
            )
            .await?
        }
        _ => None,
    };
    let final_check = Utc::now();
    if confirmed != Some(until) || final_check >= until || final_check.date_naive() != day {
        return Ok(None);
    }
    tx.commit().await.map_err(database)?;
    Ok(Some((event, until)))
}
