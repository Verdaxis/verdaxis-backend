//! A timed restart is authorized by confirming one immutable chat review.
//! Its durable authority is the owner's pause audit event, valid only while
//! the mandate remains at that exact paused revision. An intervening pause,
//! resume, cancellation or revoke consumes it. Trading terms stay immutable.
use super::*;
use crate::desk::{audit::ActorMode, profile, routes};
use sqlx::Connection;

pub(super) const PATH: &str = "/api/desk/mandates/pause-from-chat/{artifact_id}";

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Approval {
    webauthn_assertion: Option<WebAuthnAssertion>,
}

fn stale() -> ApiError {
    conflict("MANDATE_CHANGED", "Review the current rule and pause time.")
}

pub(super) async fn confirm(
    State(runtime): State<DeskRuntime>,
    Path(id): Path<Uuid>,
    request: Request,
) -> Response {
    let headers = request.headers().clone();
    let parsed = routes::optional_body::<Approval>(request).await;
    let settings = WebAuthnSettings::from_app(&runtime.app);
    let enabled = runtime.app.config.phase2.desk.proactive_enabled;
    routes::respond(
        authenticated(
            &runtime,
            &headers,
            "POST",
            PATH,
            Gate::ActiveTrader,
            move |tx| {
                Box::pin(async move {
                    require_proactive(enabled)?;
                    let actor = desk_actor(tx)?;
                    approve(tx.connection(), actor, id, parsed?, settings).await
                })
            },
        )
        .await,
    )
}

async fn approve(
    conn: &mut PgConnection,
    actor: DeskActor,
    id: Uuid,
    body: Approval,
    settings: Option<WebAuthnSettings>,
) -> Result<Value, ApiError> {
    let card:Value=sqlx::query_scalar(
        "SELECT card FROM public.desk_events e CROSS JOIN LATERAL jsonb_array_elements(e.artifacts) card
         WHERE e.user_id=$1 AND e.organization_id=$2 AND e.kind='assistant_turn' AND e.mode='type'
           AND card->>'artifact_type'='mandate_pause' AND card->>'artifact_id'=$3 LIMIT 1"
    ).bind(actor.user_id).bind(actor.organization_id).bind(id.to_string())
    .fetch_optional(&mut *conn).await.map_err(|_|ApiError::database())?.ok_or_else(mandate_not_found)?;
    let DeskArtifact::MandatePause {
        mandate, resume_at, ..
    } = serde_json::from_value(card).map_err(|_| stale())?
    else {
        return Err(stale());
    };
    let rule: Uuid = serde_json::from_value(mandate["id"].clone()).map_err(|_| stale())?;
    let stored = lock_owned_mandate(&mut *conn, &actor, rule)
        .await?
        .ok_or_else(mandate_not_found)?;
    require_kind(actor.role, stored.kind)?;
    if stored.status() == MandateStatus::Paused
        && let Some(payload) = latest_pause(conn, &stored).await?
        && payload["artifact_id"] == json!(id)
    {
        let mut value = stored.to_json();
        if let Some(time) = payload["resume_at"].as_str() {
            value["resume_at"] = json!(time);
        }
        return Ok(json!({"mandate":value}));
    }
    if stored.status() != MandateStatus::Active || stored.to_json() != mandate {
        return Err(stale());
    }

    let mut credential = None;
    if let Some(time) = &resume_at {
        let at = time.parse::<DateTime<Utc>>().map_err(|_| stale())?;
        if at <= Utc::now()
            || at >= stored.expires_at
            || at.to_rfc3339_opts(SecondsFormat::Secs, true) != *time
        {
            return Err(stale());
        }
        if let StepUp::Verified { credential_id } = require_step_up(
            conn,
            settings.as_ref(),
            actor.user_id,
            StepUpPurpose::ActivateMandate,
            &format!("pause-until:{id}"),
            body.webauthn_assertion.as_ref(),
        )
        .await?
        {
            credential = Some(credential_id);
        }
    }
    let changed = update_status(conn, rule, MandateStatus::Paused).await?;
    if resume_at.as_deref().is_some_and(|at| {
        at <= changed
            .updated_at
            .to_rfc3339_opts(SecondsFormat::Secs, true)
            .as_str()
    }) {
        return Err(stale());
    }
    let mut value = changed.to_json();
    let payload = json!({"mandate_id":rule,"status":"paused","artifact_id":id,
        "paused_revision":changed.revision(),"resume_at":resume_at,"credential":credential,
        "reviewed":value,"terms_digest":stored.terms_digest});
    append_audit(conn, user_event(&actor, AuditKind::MandatePaused, payload)).await?;
    if let Some(time) = resume_at {
        value["resume_at"] = json!(time);
    }
    Ok(json!({"mandate":value}))
}

async fn latest_pause(
    conn: &mut PgConnection,
    row: &StoredMandate,
) -> Result<Option<Value>, ApiError> {
    sqlx::query_scalar("SELECT payload FROM public.desk_audit_events
        WHERE kind='mandate_paused' AND actor_mode='user_click' AND user_id=$1 AND organization_id=$2
          AND payload->>'mandate_id'=$3 AND payload->>'paused_revision'=$4
        ORDER BY id DESC LIMIT 1")
        .bind(row.user_id).bind(row.organization_id).bind(row.id.to_string()).bind(row.revision())
        .fetch_optional(conn).await.map_err(|_|ApiError::database())
}

// One query per page, even with several paused rules. Use exact microsecond
// revisions rather than the last event for a label or market.
pub(in crate::desk) async fn project(
    conn: &mut PgConnection,
    actor: &DeskActor,
    rows: &[StoredMandate],
) -> Result<Vec<Value>, ApiError> {
    let mut values: Vec<_> = rows.iter().map(StoredMandate::to_json).collect();
    simulation::attach_progress(conn, actor, rows, &mut values).await?;
    let ids: Vec<_> = rows
        .iter()
        .filter(|r| r.status() == MandateStatus::Paused)
        .map(|r| r.id.to_string())
        .collect();
    if !ids.is_empty() {
        let revisions: Vec<_> = rows
            .iter()
            .filter(|r| r.status() == MandateStatus::Paused)
            .map(StoredMandate::revision)
            .collect();
        let times: Vec<(String,String,String)> = sqlx::query_as(
            "SELECT payload->>'mandate_id',payload->>'paused_revision',payload->>'resume_at'
             FROM public.desk_audit_events WHERE user_id=$1 AND organization_id=$2 AND kind='mandate_paused'
             AND actor_mode='user_click' AND payload->>'mandate_id'=ANY($3) AND payload->>'resume_at' IS NOT NULL
             AND payload->>'paused_revision'=ANY($4)")
            .bind(actor.user_id).bind(actor.organization_id).bind(ids).bind(revisions)
            .fetch_all(conn).await.map_err(|_|ApiError::database())?;
        for value in &mut values {
            if value["status"] == "paused"
                && let Some((_, _, time)) = times
                    .iter()
                    .find(|(id, rev, _)| value["id"] == *id && value["updated_at"] == *rev)
            {
                value["resume_at"] = json!(time);
            }
        }
    }
    Ok(values)
}

// Moving the revision while keeping the paused state cancels a timed restart.
// An old tab cannot cancel a newer timer or accidentally pause a resumed rule.
pub(super) async fn cancel(
    conn: &mut PgConnection,
    actor: &DeskActor,
    row: &StoredMandate,
    expected: &str,
) -> Result<Value, ApiError> {
    if row.status() != MandateStatus::Paused || row.revision() != expected {
        return Err(stale());
    }
    if latest_pause(conn, row)
        .await?
        .is_some_and(|p| p["resume_at"].is_string())
    {
        let kept = update_status(conn, row.id, MandateStatus::Paused).await?;
        append_audit(
            conn,
            user_event(
                actor,
                AuditKind::MandatePaused,
                json!({"mandate_id":row.id,"status":"paused","cancelled_restart":true}),
            ),
        )
        .await?;
        return Ok(json!({"mandate":kept.to_json()}));
    }
    Ok(json!({"mandate":row.to_json()}))
}

pub async fn resume_due(app: &crate::AppState, now: DateTime<Utc>) -> Result<usize, ApiError> {
    let desk = &app.config.phase2.desk;
    if !desk.enabled || !desk.proactive_enabled {
        return Ok(0);
    }
    let candidates:Vec<(Uuid,Uuid,Uuid,String)>=crate::run_admitted(app,move|conn|Box::pin(async move{
        sqlx::query_as(
            "SELECT m.id,m.user_id,m.organization_id,u.role::text
             FROM public.desk_mandates m JOIN public.users u ON u.id=m.user_id AND u.organization_id=m.organization_id
             JOIN public.desk_audit_events a ON a.user_id=m.user_id AND a.organization_id=m.organization_id
             AND a.kind='mandate_paused' AND a.actor_mode='user_click'
             AND a.payload->>'mandate_id'=m.id::text
             AND a.payload->>'paused_revision'=to_char(m.updated_at AT TIME ZONE 'UTC','YYYY-MM-DD\"T\"HH24:MI:SS.US\"Z\"')
             WHERE m.status='paused' AND m.expires_at>$1 AND a.payload->>'resume_at'<=$2
             AND u.role::text IN ('BUYER','SUPPLIER')
             ORDER BY a.payload->>'resume_at', m.id LIMIT 64")
            .bind(now).bind(now.to_rfc3339_opts(SecondsFormat::Secs,true))
            .fetch_all(conn).await.map_err(|_|ApiError::database())
    })).await?;
    let mut count = 0;
    for (id, user_id, organization_id, role) in candidates {
        let Some(role) = DeskRole::from_user_role(Some(&role)) else {
            continue;
        };
        let actor = DeskActor {
            user_id,
            organization_id,
            role,
        };
        if crate::run_admitted(app, move |conn| Box::pin(restart(conn, actor, id, now))).await? {
            count += 1;
        }
    }
    Ok(count)
}

async fn restart(
    conn: &mut PgConnection,
    actor: DeskActor,
    id: Uuid,
    now: DateTime<Utc>,
) -> Result<bool, ApiError> {
    let database = |_| ApiError::database();
    let mut tx = conn
        .begin_with("BEGIN READ WRITE")
        .await
        .map_err(database)?;
    // Keep the ordinary user -> mandate lock order. Do not let the worker
    // reissue trading authority after a sign-out, credential or role change.
    type OwnerStatusRow = (bool, Option<DateTime<Utc>>, Option<DateTime<Utc>>);
    let owner: Option<OwnerStatusRow> = sqlx::query_as(
        "SELECT status::text='APPROVED' AND offboarded_at IS NULL AND email_verified AND NOT must_change_password
         AND role::text=$3,password_changed_at,authentication_revoked_at
         FROM public.users WHERE id=$1 AND organization_id=$2 FOR UPDATE SKIP LOCKED",
    )
    .bind(actor.user_id)
    .bind(actor.organization_id)
    .bind(actor.role.as_str())
    .fetch_optional(&mut *tx)
    .await
    .map_err(database)?;
    let Some((approved, password, revoked)) = owner else {
        return Ok(false);
    };
    let Some(row) = lock_owned_mandate(&mut tx, &actor, id).await? else {
        return Ok(false);
    };
    if row.status() != MandateStatus::Paused || row.expires_at <= now {
        return Ok(false);
    }
    let Some(payload) = latest_pause(&mut tx, &row).await? else {
        return Ok(false);
    };
    let Some(at) = payload["resume_at"]
        .as_str()
        .and_then(|s| s.parse::<DateTime<Utc>>().ok())
    else {
        return Ok(false);
    };
    if at > now {
        return Ok(false);
    }
    let credential = payload["credential"].as_str();
    let credential_ok:bool=sqlx::query_scalar(
        "SELECT CASE WHEN $2::text IS NULL THEN count(*)=0 ELSE count(*) FILTER (WHERE id::text=$2)=1 END
         FROM public.desk_webauthn_credentials WHERE user_id=$1 AND revoked_at IS NULL")
        .bind(actor.user_id).bind(credential).fetch_one(&mut *tx).await.map_err(database)?;
    let valid = approved
        && credential_ok
        && kind_for_role(actor.role) == row.kind
        && ![password, revoked]
            .into_iter()
            .flatten()
            .any(|time| time >= row.updated_at)
        && payload["reviewed"] == row.to_json()
        && payload["terms_digest"] == row.terms_digest
        && profile::pause_reason(&mut tx, actor.user_id, actor.organization_id)
            .await?
            .is_none();
    let (status, kind) = if valid {
        (MandateStatus::Active, AuditKind::MandateResumed)
    } else {
        (MandateStatus::Paused, AuditKind::MandatePaused)
    };
    update_status(&mut tx, id, status).await?;
    let mut event = user_event(
        &actor,
        kind,
        json!({"mandate_id":id,"status":status_text(status),"scheduled":true,
        "artifact_id":payload["artifact_id"],"resume_at":at}),
    );
    event.mode = ActorMode::Proactive;
    append_audit(&mut tx, event).await?;
    tx.commit().await.map_err(database)?;
    Ok(valid)
}
