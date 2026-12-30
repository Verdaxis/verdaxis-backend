//! The `/api/desk/*` user routes and the `/api/auth/admin/desk/*` admin routes.
//!
//! Every user route verifies the bearer token, then runs in one READ WRITE
//! transaction that locks the user's row, requires the BUYER or SUPPLIER role
//! (403 `TRADER_REQUIRED`) and, except for capabilities, refuses a paused desk
//! (423 `DESK_PAUSED`). Admin routes require the administrator role. The
//! voice ticket route and the voice socket (`voice::gateway`) are mounted
//! only while voice is on. The passkey (`webauthn`), mandate (`mandates`),
//! trigger (`triggers`), feed (`feed`) and push (`proactive::push`) routes
//! live in their modules and are merged here.
use std::{
    future::Future,
    net::{IpAddr, SocketAddr},
    pin::Pin,
    sync::Arc,
};

use axum::{
    Router,
    body::to_bytes,
    extract::{Path, Query, Request, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{delete, get, post},
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use sqlx::{PgConnection, Row};
use uuid::{Uuid, Variant, Version};

use super::artifacts::{ExecutedVia, ProposalStatus};
use super::audit::{self, ActorMode, AuditEvent, AuditKind};
use super::confirm::{self, ConfirmRequest};
use super::feed::feed_thread_id;
use super::orchestrator::{self, DeskRuntime, TurnBody};
use super::profile::{self, ControlUpdate, ProfileUpdate, SupplyProfile, SupplyProfileInput};
use super::tools::proposals;
use super::webauthn::{
    StepUp, StepUpPurpose, WebAuthnAssertion, WebAuthnSettings, require_step_up,
};
use super::{
    DeskActor, audit_unavailable, conflict, invalid_request, is_bounded_text, not_found, refusal,
};
use crate::{
    ApiError, ApiErrorKind, MarketPolicy,
    auth::{
        AuthenticatedError, AuthenticatedRequest, AuthenticatedTransaction, VerifiedAccess,
        request::RequestError, run_authenticated, verify_authorization,
    },
    business::membership::require_admin,
};

pub const CAPABILITIES: &str = "/api/desk/capabilities";
pub const PROFILE: &str = "/api/desk/profile";
pub const SUPPLY_PROFILES: &str = "/api/desk/supply-profiles";
pub const SUPPLY_PROFILE: &str = "/api/desk/supply-profiles/{profile_id}";
pub const MEMORY: &str = "/api/desk/memory";
pub const MEMORY_ITEM: &str = "/api/desk/memory/{memory_id}";
pub const THREADS: &str = "/api/desk/threads";
pub const THREAD_EVENTS: &str = "/api/desk/threads/{thread_id}/events";
pub const THREAD_TURNS: &str = "/api/desk/threads/{thread_id}/turns";
pub const PROPOSALS: &str = "/api/desk/proposals";
pub const PROPOSAL: &str = "/api/desk/proposals/{proposal_id}";
pub const PROPOSAL_CONFIRM: &str = "/api/desk/proposals/{proposal_id}/confirm";
pub const PROPOSAL_DISCARD: &str = "/api/desk/proposals/{proposal_id}/discard";
pub const LADDER_CONFIRM_ALL: &str = "/api/desk/ladders/{ladder_group_id}/confirm-all";
pub use super::voice::gateway::{VOICE_TICKET, VOICE_WS};
pub const ADMIN_CONTROLS: &str = "/api/auth/admin/desk/controls";
pub const ADMIN_AUDIT: &str = "/api/auth/admin/desk/audit";
pub const ADMIN_AUDIT_VERIFY: &str = "/api/auth/admin/desk/audit/verify";

/// A turn body holds up to 24,000 characters; JSON escapes can use up to
/// twelve bytes for one character.
const BODY_BYTES: usize = 320 * 1024;
const DEFAULT_PAGE: i64 = 50;
const MAX_PAGE: i64 = 200;
// Only conversation history supports larger pages. Older clients rely on a
// short page ending the thread, so the byte cut applies only above MAX_PAGE.
const MAX_EVENT_PAGE: i64 = 1_000;
const MAX_RECENT_PAGE: i64 = 100;
const EVENT_PAGE_BYTES: usize = 2 * 1024 * 1024;
/// ASCII `DESKCTRL`: serializes control changes, also for absent rows.
pub(super) const CONTROL_LOCK: i64 = i64::from_be_bytes(*b"DESKCTRL");

pub fn user_routes(runtime: DeskRuntime) -> Router {
    let routes = Router::new()
        .route(CAPABILITIES, get(capabilities))
        .route(PROFILE, get(read_profile).put(update_profile))
        .route(
            SUPPLY_PROFILES,
            get(list_supply_profiles).post(create_supply_profile),
        )
        .route(SUPPLY_PROFILE, delete(archive_supply_profile))
        .route(MEMORY, get(list_memory))
        .route(MEMORY_ITEM, delete(delete_memory))
        .route(THREADS, get(list_threads).post(create_thread))
        .route(THREAD_EVENTS, get(thread_events))
        .route(THREAD_TURNS, post(run_turn))
        .route(PROPOSALS, get(list_proposals))
        .route(PROPOSAL, get(read_proposal))
        .route(PROPOSAL_CONFIRM, post(confirm_proposal))
        .route(PROPOSAL_DISCARD, post(discard_proposal))
        .route(LADDER_CONFIRM_ALL, post(confirm_ladder))
        .merge(super::webauthn::user_routes())
        .merge(super::mandates::user_routes())
        .merge(super::triggers::user_routes())
        .merge(super::feed::user_routes())
        .merge(super::proactive::push::user_routes());
    let routes = if runtime.app.config.phase2.desk.enabled
        && runtime.app.config.phase2.desk.watches_enabled
    {
        // Keep the buyer's opt-out route usable through a pricing rollback.
        // The handlers still check both capability and account scope.
        routes
            .merge(super::watches::user_routes())
            .merge(super::watches::spread::routes(
                runtime.app.config.phase2.desk.spreads_configured(),
            ))
    } else {
        routes
    };
    let routes = if runtime.voice.is_some() {
        routes
            .route(VOICE_TICKET, post(super::voice::gateway::voice_ticket))
            .route(VOICE_WS, get(super::voice::gateway::voice_socket))
    } else {
        routes
    };
    routes.with_state(runtime)
}

/// The runtime applies its shared administrator quota to this router.
pub fn admin_routes(runtime: DeskRuntime) -> Router {
    Router::new()
        .route(ADMIN_CONTROLS, get(list_controls).put(set_control))
        .route(ADMIN_AUDIT, get(list_audit))
        .route(ADMIN_AUDIT_VERIFY, get(verify_audit))
        .with_state(runtime)
}

// ---- shared request handling ----------------------------------------------------

/// Faults never show database text; they read as a temporary outage.
pub(super) fn api_response(error: ApiError) -> Response {
    if matches!(
        error.kind,
        ApiErrorKind::Database | ApiErrorKind::Unexpected
    ) {
        let unavailable = refusal(
            StatusCode::SERVICE_UNAVAILABLE,
            "DESK_UNAVAILABLE",
            "The desk is unavailable.",
        );
        return unavailable.into_response();
    }
    error.into_response()
}

pub(super) fn respond(result: Result<Value, Response>) -> Response {
    match result {
        Ok(value) => axum::Json(value).into_response(),
        Err(response) => response,
    }
}

pub(super) fn created(result: Result<Value, Response>) -> Response {
    match result {
        Ok(value) => (StatusCode::CREATED, axum::Json(value)).into_response(),
        Err(response) => response,
    }
}

fn auth_failure(error: AuthenticatedError) -> Response {
    match error {
        AuthenticatedError::Authentication(error) => {
            RequestError::Authentication(error).into_response()
        }
        AuthenticatedError::Database(error) => api_response(error),
        AuthenticatedError::AmbiguousCommit => refusal(
            StatusCode::SERVICE_UNAVAILABLE,
            "COMMIT_OUTCOME_UNKNOWN",
            "The transaction outcome is unknown.",
        )
        .into_response(),
    }
}

/// Check the bearer token. The account is checked in the transaction. The
/// refusal is boxed because a `Response` is large.
pub(super) fn verify_access(
    runtime: &DeskRuntime,
    headers: &HeaderMap,
) -> Result<VerifiedAccess, Box<Response>> {
    let Some(settings) = runtime.app.phase2.as_ref() else {
        let unavailable = refusal(
            StatusCode::SERVICE_UNAVAILABLE,
            "DESK_UNAVAILABLE",
            "The desk is unavailable.",
        );
        return Err(Box::new(unavailable.into_response()));
    };
    let header = headers
        .get("authorization")
        .and_then(|value| value.to_str().ok());
    verify_authorization(header, &settings.verification, Utc::now())
        .map_err(|error| Box::new(RequestError::Authentication(error).into_response()))
}

/// Who may use a route.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Gate {
    /// A buyer or supplier, also while the desk is paused.
    Trader,
    /// A buyer or supplier while the desk is not paused.
    ActiveTrader,
    Admin,
}

/// Run `work` in one READ WRITE transaction for the account of `access`,
/// after the gate's role and pause checks.
pub(super) async fn authenticated_as<T, F>(
    runtime: &DeskRuntime,
    access: VerifiedAccess,
    method: &str,
    path: &str,
    gate: Gate,
    work: F,
) -> Result<T, Response>
where
    T: Send + 'static,
    F: for<'a> FnOnce(
            &'a mut AuthenticatedTransaction<'_>,
        ) -> Pin<Box<dyn Future<Output = Result<T, ApiError>> + Send + 'a>>
        + Send
        + 'static,
{
    run_authenticated(
        &runtime.app,
        access,
        AuthenticatedRequest::new(method, path, false),
        move |tx| {
            Box::pin(async move {
                match gate {
                    Gate::Admin => require_admin(tx.actor())?,
                    Gate::Trader => {
                        DeskActor::from_current(tx.actor())?;
                    }
                    Gate::ActiveTrader => {
                        let actor = DeskActor::from_current(tx.actor())?;
                        profile::ensure_not_paused(tx.connection(), &actor).await?;
                    }
                }
                work(tx).await
            })
        },
    )
    .await
    .map_err(auth_failure)
}

pub(super) async fn authenticated<T, F>(
    runtime: &DeskRuntime,
    headers: &HeaderMap,
    method: &str,
    path: &str,
    gate: Gate,
    work: F,
) -> Result<T, Response>
where
    T: Send + 'static,
    F: for<'a> FnOnce(
            &'a mut AuthenticatedTransaction<'_>,
        ) -> Pin<Box<dyn Future<Output = Result<T, ApiError>> + Send + 'a>>
        + Send
        + 'static,
{
    let access = verify_access(runtime, headers).map_err(|refused| *refused)?;
    authenticated_as(runtime, access, method, path, gate, work).await
}

/// The desk actor of an authenticated transaction.
pub(super) fn desk_actor(tx: &AuthenticatedTransaction<'_>) -> Result<DeskActor, ApiError> {
    DeskActor::from_current(tx.actor())
}

/// A JSON request body of type `T`, at most `BODY_BYTES` long.
pub(super) async fn body<T: DeserializeOwned>(request: Request) -> Result<T, ApiError> {
    let is_json = request
        .headers()
        .get("content-type")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .is_some_and(|value| value.trim().eq_ignore_ascii_case("application/json"));
    if !is_json {
        return Err(invalid_request("Send a JSON body."));
    }
    let bytes = to_bytes(request.into_body(), BODY_BYTES)
        .await
        .map_err(|_| invalid_request("The body is too large."))?;
    serde_json::from_slice(&bytes)
        .map_err(|_| invalid_request("The body does not match the request schema."))
}

/// A JSON body of type `T`, at most `BODY_BYTES` long; an empty body is
/// `T::default()`. A confirm, a revoke and a removal may have no body.
pub(super) async fn optional_body<T: DeserializeOwned + Default>(
    request: Request,
) -> Result<T, ApiError> {
    let is_json = request
        .headers()
        .get("content-type")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .is_some_and(|value| value.trim().eq_ignore_ascii_case("application/json"));
    let bytes = to_bytes(request.into_body(), BODY_BYTES)
        .await
        .map_err(|_| invalid_request("The body is too large."))?;
    if bytes.iter().all(u8::is_ascii_whitespace) {
        return Ok(T::default());
    }
    if !is_json {
        return Err(invalid_request("Send a JSON body."));
    }
    serde_json::from_slice(&bytes)
        .map_err(|_| invalid_request("The body does not match the request schema."))
}

pub(super) fn page_limit(limit: Option<i64>) -> Result<i64, ApiError> {
    let limit = limit.unwrap_or(DEFAULT_PAGE);
    if !(1..=MAX_PAGE).contains(&limit) {
        return Err(invalid_request("Use a limit from 1 to 200."));
    }
    Ok(limit)
}

pub(super) async fn append_audit(
    conn: &mut PgConnection,
    event: AuditEvent,
) -> Result<(), ApiError> {
    audit::append(conn, event)
        .await
        .map_err(|_| audit_unavailable())?;
    Ok(())
}

pub(super) fn user_event(actor: &DeskActor, kind: AuditKind, payload: Value) -> AuditEvent {
    AuditEvent {
        kind,
        mode: ActorMode::UserClick,
        user_id: Some(actor.user_id),
        organization_id: Some(actor.organization_id),
        thread_id: None,
        payload,
    }
}

// ---- capabilities and profile ------------------------------------------------------

/// `GET /api/desk/capabilities` uses the `Trader` gate, not `ActiveTrader`:
/// while a pause applies it still answers 200 with `paused: true` and the
/// operator's `pause_reason`, so the app can show why the desk is paused.
/// Every operational `/api/desk/*` route refuses with 423 `DESK_PAUSED`.
/// `proactive_enabled` is true only while the proactive switch is on and no
/// pause applies; `vapid_public_key` is present while Web Push is configured.
async fn capabilities(State(runtime): State<DeskRuntime>, headers: HeaderMap) -> Response {
    let intelligence = super::proactive::intelligence::configured(&runtime.app);
    let switches = CapabilitySwitches {
        enabled: runtime.app.config.phase2.desk.enabled,
        // True only while the voice socket is mounted.
        voice_enabled: runtime.voice.is_some(),
        proactive_switch: runtime.app.config.phase2.desk.proactive_enabled,
        watches: runtime.app.config.phase2.desk.enabled
            && runtime.app.config.phase2.desk.watches_enabled,
        vapid_public_key: runtime
            .app
            .desk_push
            .as_ref()
            .map(|push| push.public_key().to_owned()),
    };
    let config = runtime.app.config.clone();
    let result = authenticated(
        &runtime,
        &headers,
        "GET",
        CAPABILITIES,
        Gate::Trader,
        move |tx| {
            Box::pin(async move {
                let actor = desk_actor(tx)?;
                let eligible = super::tools::port_comparison::eligible(&config.phase2.desk, actor);
                let mut value = capabilities_in(tx, switches, eligible).await?;
                // Omitted on older servers. A false value means existing
                // physical reminders can be read, changed and stopped.
                if value["port_comparison_replies"] == true
                    && super::triggers::physical_offer::eligible(&config.phase2.desk, actor)
                {
                    value["physical_offer_alerts"] = json!(true);
                }
                if value["paused"] == false
                    && actor.role == super::DeskRole::Buyer
                    && config.phase2.desk.proactive_enabled
                    && config.phase2.desk.accumulation_enabled
                {
                    value["accumulation_strategies"] = json!(true);
                }
                if intelligence && actor.role == super::DeskRole::Buyer && value["paused"] == false
                {
                    value["intelligence_enabled"] = json!(true);
                }
                if value["watch_mode"] == "manual" {
                    if value["paused"] == false {
                        value["booking_attention"] = json!(true);
                    }
                    if config.phase2.desk.port_voyage_savings_configured()
                        && value["port_savings"] == true
                    {
                        value["port_voyage_savings"] = json!(true);
                    }
                    if config.phase2.desk.voyage_balances_configured() && value["paused"] == false {
                        value["voyage_balances"] = json!(true);
                    }
                    value["physical_voyages"] = json!(
                        config.phase2.desk.physical_voyages_enabled && value["paused"] == false
                    );
                }
                if value["paused"] == false
                    && actor.role == super::DeskRole::Buyer
                    && config.phase2.desk.procurement_configured()
                {
                    value["procurement_enabled"] = json!(true);
                    if config.phase2.desk.proactive_enabled {
                        value["annual_brief_replies"] = json!(true);
                    }
                }
                if value["paused"] == false
                    && super::watches::spread::eligible(&config.phase2.desk, actor)
                {
                    value["spread_monitoring"] = json!(true);
                } else if value["paused"] == false
                    && super::watches::spread::can_monitor(&config.phase2.desk, actor)
                {
                    value["book_monitoring"] = json!(true);
                }
                if value["spread_monitoring"] == true || value["book_monitoring"] == true {
                    value["spread_alert_context"] = json!(true);
                }
                Ok(value)
            })
        },
    )
    .await;
    respond(result)
}

/// The process settings that the capabilities answer reports.
struct CapabilitySwitches {
    enabled: bool,
    voice_enabled: bool,
    proactive_switch: bool,
    watches: bool,
    vapid_public_key: Option<String>,
}

async fn capabilities_in(
    tx: &mut AuthenticatedTransaction<'_>,
    switches: CapabilitySwitches,
    port_eligible: bool,
) -> Result<Value, ApiError> {
    let actor = desk_actor(tx)?;
    let pause_reason =
        profile::pause_reason(tx.connection(), actor.user_id, actor.organization_id).await?;
    let (has_passkey, has_push, approved_org, port_alerts, offer_alerts): (
        bool,
        bool,
        bool,
        bool,
        bool,
    ) = sqlx::query_as(
        "SELECT EXISTS (SELECT 1 FROM public.desk_webauthn_credentials \
         WHERE user_id = $1 AND revoked_at IS NULL), \
         EXISTS (SELECT 1 FROM public.desk_push_subscriptions \
         WHERE user_id = $1 AND revoked_at IS NULL),
         EXISTS (SELECT 1 FROM public.organizations
           WHERE id=$2 AND provenance='REAL' AND verification_status='APPROVED'),
         EXISTS (SELECT 1 FROM public.desk_proactive_triggers
           WHERE user_id=$1 AND organization_id=$2 AND kind='port_savings'
             AND enabled AND last_fired_at IS NULL AND expires_at>statement_timestamp()),
         EXISTS (SELECT 1 FROM public.desk_proactive_triggers
           WHERE user_id=$1 AND organization_id=$2 AND kind='physical_offer'
             AND enabled AND last_fired_at IS NULL AND expires_at>statement_timestamp())",
    )
    .bind(actor.user_id)
    .bind(actor.organization_id)
    .fetch_one(tx.connection())
    .await
    .map_err(|_| ApiError::database())?;
    let paused = pause_reason.is_some();
    let proactive_enabled = switches.enabled && switches.proactive_switch && !paused;
    let mut value = json!({
        "enabled": switches.enabled,
        "idempotent_thread_creation": true,
        "first_thread_guard": true,
        "clarification_guard": true,
        "typed_navigation": true,
        "voice_enabled": switches.voice_enabled,
        "proactive_enabled": proactive_enabled,
        "watch_mode": if switches.watches && actor.role == super::DeskRole::Buyer { "manual" } else { "off" },
        "paused": paused,
        "pause_reason": pause_reason,
        "role": actor.role.as_str(),
        "organization_id": actor.organization_id,
        "has_passkey": has_passkey,
        "has_push": has_push,
        "vapid_public_key": switches.vapid_public_key,
    });
    if switches.enabled && !paused && port_eligible && approved_org {
        value["port_comparison_replies"] = json!(true);
    }
    if proactive_enabled && port_eligible && approved_org {
        value["port_savings"] = json!(true);
    }
    // Stopping an alert still works if the buyer's market pilot was switched off.
    if !paused && actor.role == super::DeskRole::Buyer && offer_alerts {
        value["manage_physical_offer_alerts"] = json!(true);
    }
    if !paused && actor.role == super::DeskRole::Buyer && port_alerts {
        value["manage_port_savings"] = json!(true);
    }
    Ok(value)
}

async fn read_profile(State(runtime): State<DeskRuntime>, headers: HeaderMap) -> Response {
    let result = authenticated(
        &runtime,
        &headers,
        "GET",
        PROFILE,
        Gate::ActiveTrader,
        |tx| Box::pin(read_profile_in(tx)),
    )
    .await;
    respond(result)
}

async fn read_profile_in(tx: &mut AuthenticatedTransaction<'_>) -> Result<Value, ApiError> {
    let actor = desk_actor(tx)?;
    profile::read_profile(tx.connection(), &actor).await
}

async fn update_profile(State(runtime): State<DeskRuntime>, request: Request) -> Response {
    let headers = request.headers().clone();
    let parsed = body::<ProfileUpdate>(request).await;
    let policy = runtime.app.policy.clone();
    let procurement_enabled = runtime.app.config.phase2.desk.procurement_configured();
    let result = authenticated(
        &runtime,
        &headers,
        "PUT",
        PROFILE,
        Gate::ActiveTrader,
        move |tx| Box::pin(update_profile_in(tx, parsed, policy, procurement_enabled)),
    )
    .await;
    respond(result)
}

async fn update_profile_in(
    tx: &mut AuthenticatedTransaction<'_>,
    parsed: Result<ProfileUpdate, ApiError>,
    policy: Arc<MarketPolicy>,
    procurement_enabled: bool,
) -> Result<Value, ApiError> {
    let actor = desk_actor(tx)?;
    let update = parsed?;
    update.validate(&policy)?;
    let stored = profile::update_profile_with_procurement(
        tx.connection(),
        &actor,
        &update,
        procurement_enabled,
    )
    .await?;
    let event = user_event(
        &actor,
        AuditKind::ProfileUpdated,
        json!({"profile": stored}),
    );
    append_audit(tx.connection(), event).await?;
    Ok(stored)
}

// ---- supply profiles and memory ---------------------------------------------------

async fn list_supply_profiles(State(runtime): State<DeskRuntime>, headers: HeaderMap) -> Response {
    let result = authenticated(
        &runtime,
        &headers,
        "GET",
        SUPPLY_PROFILES,
        Gate::ActiveTrader,
        |tx| Box::pin(list_supply_profiles_in(tx)),
    )
    .await;
    respond(result)
}

async fn list_supply_profiles_in(tx: &mut AuthenticatedTransaction<'_>) -> Result<Value, ApiError> {
    let actor = desk_actor(tx)?;
    let profiles = profile::list_supply_profiles(tx.connection(), &actor).await?;
    let profiles: Vec<Value> = profiles.iter().map(SupplyProfile::to_json).collect();
    Ok(json!({"supply_profiles": profiles}))
}

async fn create_supply_profile(State(runtime): State<DeskRuntime>, request: Request) -> Response {
    let headers = request.headers().clone();
    let parsed = body::<SupplyProfileInput>(request).await;
    let policy = runtime.app.policy.clone();
    let result = authenticated(
        &runtime,
        &headers,
        "POST",
        SUPPLY_PROFILES,
        Gate::ActiveTrader,
        move |tx| Box::pin(create_supply_profile_in(tx, parsed, policy)),
    )
    .await;
    created(result)
}

async fn create_supply_profile_in(
    tx: &mut AuthenticatedTransaction<'_>,
    parsed: Result<SupplyProfileInput, ApiError>,
    policy: Arc<MarketPolicy>,
) -> Result<Value, ApiError> {
    let actor = desk_actor(tx)?;
    let input = parsed?;
    let stored = profile::create_supply_profile(tx.connection(), &actor, &input, &policy).await?;
    let payload = json!({"supply_profile": stored.to_json()});
    let event = user_event(&actor, AuditKind::SupplyProfileCreated, payload);
    append_audit(tx.connection(), event).await?;
    Ok(stored.to_json())
}

async fn archive_supply_profile(
    State(runtime): State<DeskRuntime>,
    Path(profile_id): Path<Uuid>,
    headers: HeaderMap,
) -> Response {
    let result = authenticated(
        &runtime,
        &headers,
        "DELETE",
        SUPPLY_PROFILE,
        Gate::ActiveTrader,
        move |tx| Box::pin(archive_supply_profile_in(tx, profile_id)),
    )
    .await;
    respond(result)
}

async fn archive_supply_profile_in(
    tx: &mut AuthenticatedTransaction<'_>,
    profile_id: Uuid,
) -> Result<Value, ApiError> {
    let actor = desk_actor(tx)?;
    let archived = profile::archive_supply_profile(tx.connection(), &actor, profile_id).await?;
    let payload = json!({"supply_profile_id": profile_id});
    let event = user_event(&actor, AuditKind::SupplyProfileArchived, payload);
    append_audit(tx.connection(), event).await?;
    Ok(json!({"archived": archived.to_json()}))
}

async fn list_memory(State(runtime): State<DeskRuntime>, headers: HeaderMap) -> Response {
    let result = authenticated(
        &runtime,
        &headers,
        "GET",
        MEMORY,
        Gate::ActiveTrader,
        |tx| Box::pin(list_memory_in(tx)),
    )
    .await;
    respond(result)
}

async fn list_memory_in(tx: &mut AuthenticatedTransaction<'_>) -> Result<Value, ApiError> {
    let actor = desk_actor(tx)?;
    let items = profile::list_memory(tx.connection(), &actor).await?;
    Ok(json!({"memory": items}))
}

async fn delete_memory(
    State(runtime): State<DeskRuntime>,
    Path(memory_id): Path<Uuid>,
    headers: HeaderMap,
) -> Response {
    let result = authenticated(
        &runtime,
        &headers,
        "DELETE",
        MEMORY_ITEM,
        Gate::ActiveTrader,
        move |tx| Box::pin(delete_memory_in(tx, memory_id)),
    )
    .await;
    respond(result)
}

async fn delete_memory_in(
    tx: &mut AuthenticatedTransaction<'_>,
    memory_id: Uuid,
) -> Result<Value, ApiError> {
    let actor = desk_actor(tx)?;
    let deleted = profile::delete_memory(tx.connection(), &actor, memory_id).await?;
    let event = user_event(
        &actor,
        AuditKind::MemoryDeleted,
        json!({"memory_id": memory_id}),
    );
    append_audit(tx.connection(), event).await?;
    Ok(json!({"deleted": deleted}))
}

// ---- threads, events and turns ----------------------------------------------------

const THREAD_JSON: &str = "jsonb_build_object('id', t.id, 'title', t.title, 'status', t.status, \
     'created_at', t.created_at, 'updated_at', t.updated_at)";

// Both first use and history count an empty ordinary chat. Older clients
// could chat in the feed, where only a non-proactive event counts.
const CHAT_TIME: &str = "CASE WHEN d.id = $4 THEN (SELECT e.created_at FROM public.desk_events e \
     WHERE e.thread_id = $4 AND e.user_id = $1 AND e.organization_id = $2 \
       AND e.mode <> 'proactive' ORDER BY e.seq DESC LIMIT 1) ELSE d.updated_at END";

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct ThreadBody {
    title: Option<String>,
    #[serde(default, deserialize_with = "client_thread_id")]
    client_thread_id: Option<Uuid>,
    #[serde(default, deserialize_with = "only_if_empty")]
    only_if_empty: bool,
}

fn only_if_empty<'de, D: serde::Deserializer<'de>>(input: D) -> Result<bool, D::Error> {
    if !bool::deserialize(input)? {
        return Err(serde::de::Error::custom("Expected true or omission."));
    }
    Ok(true)
}

// Only omission requests a server-generated ID. Reject null and keep the
// deterministic version 8 IDs used by the alerts feed out of client hands.
fn client_thread_id<'de, D: serde::Deserializer<'de>>(input: D) -> Result<Option<Uuid>, D::Error> {
    let id = Uuid::deserialize(input)?;
    if id.get_variant() != Variant::RFC4122 || id.get_version() != Some(Version::Random) {
        return Err(serde::de::Error::custom("Expected a version 4 UUID."));
    }
    Ok(Some(id))
}

async fn create_thread(State(runtime): State<DeskRuntime>, request: Request) -> Response {
    let headers = request.headers().clone();
    let parsed = body::<ThreadBody>(request).await;
    let result = authenticated(
        &runtime,
        &headers,
        "POST",
        THREADS,
        Gate::ActiveTrader,
        move |tx| Box::pin(create_thread_in(tx, parsed)),
    )
    .await;
    match result {
        Ok((status, thread)) => (status, axum::Json(thread)).into_response(),
        Err(response) => response,
    }
}

async fn create_thread_in(
    tx: &mut AuthenticatedTransaction<'_>,
    parsed: Result<ThreadBody, ApiError>,
) -> Result<(StatusCode, Value), ApiError> {
    let actor = desk_actor(tx)?;
    let thread = parsed?;
    if thread.only_if_empty && thread.client_thread_id.is_none() {
        return Err(invalid_request("First use requires a client thread ID."));
    }
    let title = match &thread.title {
        Some(title) if is_bounded_text(title, 120) => title.trim().to_owned(),
        Some(_) => return Err(invalid_request("A thread title has 1 to 120 characters.")),
        None => "Desk session".to_owned(),
    };
    let id = thread.client_thread_id.unwrap_or_else(Uuid::new_v4);
    let sql = format!(
        "INSERT INTO public.desk_threads AS t (id, user_id, organization_id, title) \
         VALUES ($1, $2, $3, $4) ON CONFLICT (id) DO NOTHING RETURNING {THREAD_JSON}"
    );
    let inserted: Option<Value> = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(actor.user_id)
        .bind(actor.organization_id)
        .bind(&title)
        .fetch_optional(tx.connection())
        .await
        .map_err(|_| ApiError::database())?;
    if let Some(created) = inserted {
        // The authenticated transaction holds the user's row FOR UPDATE.
        // Check only a new key, so replays and key conflicts keep their
        // existing meaning. A refusal rolls back this insert.
        if thread.only_if_empty {
            let sql = format!(
                "SELECT EXISTS (SELECT 1 FROM public.desk_threads d \
                 WHERE d.user_id = $1 AND d.organization_id = $2 AND d.id <> $3 \
                   AND d.status = 'open' AND ({CHAT_TIME}) IS NOT NULL)"
            );
            let started: bool = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
                .bind(actor.user_id)
                .bind(actor.organization_id)
                .bind(id)
                .bind(feed_thread_id(actor.user_id, actor.organization_id))
                .fetch_one(tx.connection())
                .await
                .map_err(|_| ApiError::database())?;
            if started {
                return Err(conflict(
                    "DESK_ALREADY_STARTED",
                    "Review the existing conversation before sending.",
                ));
            }
        }
        return Ok((StatusCode::CREATED, created));
    }
    if thread.client_thread_id.is_none() {
        return Err(ApiError::database());
    }
    // A separate READ COMMITTED statement sees a concurrent winner. A
    // replay never renames, reopens or moves the chat in the recent list.
    let sql = format!(
        "SELECT {THREAD_JSON} FROM public.desk_threads t \
         WHERE t.id = $1 AND t.user_id = $2 AND t.organization_id = $3 \
           AND t.status = 'open' AND t.title = $4"
    );
    let stored: Option<Value> = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(actor.user_id)
        .bind(actor.organization_id)
        .bind(title)
        .fetch_optional(tx.connection())
        .await
        .map_err(|_| ApiError::database())?;
    stored.map(|value| (StatusCode::OK, value)).ok_or_else(|| {
        conflict(
            "THREAD_REQUEST_CONFLICT",
            "This thread creation request cannot be reused.",
        )
    })
}

pub(super) type QueryResult<T> = Result<Query<T>, axum::extract::rejection::QueryRejection>;

pub(super) fn query_value<T>(query: QueryResult<T>) -> Result<T, ApiError> {
    let Query(value) = query.map_err(|_| invalid_request("The query is invalid."))?;
    Ok(value)
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct PageQuery {
    limit: Option<i64>,
}

async fn list_threads(
    State(runtime): State<DeskRuntime>,
    query: QueryResult<PageQuery>,
    headers: HeaderMap,
) -> Response {
    let query = query_value(query);
    let result = authenticated(
        &runtime,
        &headers,
        "GET",
        THREADS,
        Gate::ActiveTrader,
        move |tx| Box::pin(list_threads_in(tx, query)),
    )
    .await;
    respond(result)
}

async fn list_threads_in(
    tx: &mut AuthenticatedTransaction<'_>,
    query: Result<PageQuery, ApiError>,
) -> Result<Value, ApiError> {
    let actor = desk_actor(tx)?;
    let limit = page_limit(query?.limit)?;
    // Older clients could post real messages to the alerts thread. Keep
    // those conversations, ordered by the last chat rather than the last
    // notification. A thread containing only alerts has no chat timestamp.
    let feed_id = feed_thread_id(actor.user_id, actor.organization_id);
    let sql = format!(
        "SELECT {THREAD_JSON} || jsonb_build_object('recent_history', true, 'preview', ( \
           SELECT CASE WHEN e.kind = 'user_text' AND e.content->>'attached_untrusted_text' IS NULL \
             THEN left(btrim(e.content->>'text'), 72) END \
           FROM public.desk_events e \
           WHERE e.thread_id = t.id AND e.user_id = $1 AND e.organization_id = $2 \
             AND e.kind IN ('user_text','user_voice','user_forwarded') \
           ORDER BY e.seq LIMIT 1)) FROM ( \
         SELECT d.id, d.title, d.status, d.created_at, {CHAT_TIME} AS updated_at \
         FROM public.desk_threads d WHERE d.user_id = $1 AND d.organization_id = $2 \
         ) t WHERE t.updated_at IS NOT NULL \
         ORDER BY t.updated_at DESC, t.id DESC LIMIT $3"
    );
    let threads: Vec<Value> = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(actor.user_id)
        .bind(actor.organization_id)
        .bind(limit)
        .bind(feed_id)
        .fetch_all(tx.connection())
        .await
        .map_err(|_| ApiError::database())?;
    Ok(json!({"threads": threads}))
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct EventsQuery {
    after_seq: Option<i32>,
    before_seq: Option<i32>,
    recent: Option<bool>,
    limit: Option<i64>,
}

#[derive(Clone, Copy)]
struct HistoryPageOptions {
    watches: bool,
    limit: usize,
    keep_recent: bool,
}

async fn thread_events(
    State(runtime): State<DeskRuntime>,
    Path(thread_id): Path<Uuid>,
    query: QueryResult<EventsQuery>,
    headers: HeaderMap,
) -> Response {
    let query = query_value(query);
    // A legacy server can still honor one pair. Only a client advertising
    // both exact, single-valued headers accepts more than one.
    let exact = |key: &'static str, value: &[u8]| {
        headers
            .get_all(key)
            .iter()
            .map(|v| v.as_bytes())
            .eq([value])
    };
    let order_limit = if !exact("x-desk-earlier-order", b"1") {
        0
    } else if exact("x-desk-earlier-order-limit", b"4") {
        4
    } else {
        1
    };
    let orders = HistoryPageOptions {
        watches: runtime.app.config.phase2.desk.enabled
            && runtime.app.config.phase2.desk.watches_enabled,
        limit: order_limit,
        keep_recent: order_limit == 4 && exact("x-desk-keep-recent", b"1"),
    };
    let result = authenticated(
        &runtime,
        &headers,
        "GET",
        THREAD_EVENTS,
        Gate::ActiveTrader,
        move |tx| Box::pin(thread_events_in(tx, thread_id, query, orders)),
    )
    .await;
    let mut response = respond(result);
    response.headers_mut().append(
        header::VARY,
        HeaderValue::from_static("X-Desk-Earlier-Order"),
    );
    response.headers_mut().append(
        header::VARY,
        HeaderValue::from_static("X-Desk-Earlier-Order-Limit"),
    );
    response
        .headers_mut()
        .append(header::VARY, HeaderValue::from_static("X-Desk-Keep-Recent"));
    if order_limit > 0 {
        response
            .headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    }
    response
}

/// Project the feed's text at read time so the stored events stay append-only:
///
/// * an `assistant_turn` stores its answer as `content.reply`; the feed also
///   gets it as `content.text`, which the client shows for every event;
/// * a `user_voice` event stores the words heard when its turn claimed its
///   attempt, which may be only the start of a phrase. Its answer stores the
///   final transcript as `heard`, and the feed gets that as `content.text`.
///
/// The final transcript comes from the `final_speech` set of
/// [`feed_page_sql`], so it is found also when the answer is on a later page.
const FEED_EVENT_JSON: &str = "jsonb_build_object('id', e.id, 'thread_id', e.thread_id, \
     'seq', e.seq, 'kind', e.kind, 'mode', e.mode, 'client_turn_id', e.client_turn_id, \
     'content', CASE \
         WHEN e.kind = 'assistant_turn' AND jsonb_typeof(e.content->'reply') = 'string' \
             THEN (e.content - 'comparison_basis') || jsonb_build_object('text', e.content->'reply') \
         WHEN e.kind = 'user_voice' AND final_speech.heard IS NOT NULL \
             THEN e.content || jsonb_build_object('text', final_speech.heard) \
         ELSE e.content END, \
     'artifacts', e.artifacts, 'model_id', e.model_id, 'created_at', e.created_at)";

/// A retry reuses its user event. Read the latest attempt in the page's
/// snapshot, via the (user_event_id, attempt) index, even when the answer
/// is on another page. A disconnected writer may leave a running row
/// behind, so only a live lease warrants waiting for another answer.
const FEED_TURN_STATE_JSON: &str = "coalesce(CASE \
     WHEN e.kind IN ('user_text', 'user_forwarded', 'user_voice') THEN ( \
         SELECT jsonb_build_object('turn_state', CASE \
             WHEN a.status = 'completed' THEN 'completed' \
             WHEN a.status = 'running' AND a.lease_expires_at > statement_timestamp() THEN 'running' \
             ELSE 'interrupted' END) \
         FROM public.desk_turn_attempts a \
         WHERE a.user_event_id = e.id AND a.thread_id = e.thread_id \
             AND a.user_id = e.user_id AND a.organization_id = e.organization_id \
         ORDER BY a.attempt DESC LIMIT 1) END, '{}'::jsonb)";

/// The latest and earlier reads walk the same unique (thread_id, seq) index
/// backwards. Return chronological events, including the final transcript
/// even when its reply is outside this page.
fn feed_page_sql(backward: bool) -> String {
    let range = if backward {
        "e.seq <= $3 ORDER BY e.seq DESC"
    } else {
        "e.seq > $3 ORDER BY e.seq"
    };
    format!(
        "WITH page AS ( \
         SELECT e.* FROM public.desk_events e \
         WHERE e.thread_id = $1 AND e.user_id = $2 AND e.organization_id = $5 \
             AND {range} LIMIT $4), \
     voice AS (SELECT id::text AS id, seq FROM page WHERE kind = 'user_voice'), \
     final_speech AS ( \
         SELECT DISTINCT ON (a.content->>'reply_to') \
             a.content->>'reply_to' AS reply_to, a.content->>'heard' AS heard \
         FROM public.desk_events a \
         WHERE a.thread_id = $1 AND a.user_id = $2 AND a.organization_id = $5 \
             AND a.kind = 'assistant_turn' \
             AND a.seq > (SELECT min(seq) FROM voice) \
             AND a.content->>'reply_to' IN (SELECT id FROM voice) \
             AND btrim(coalesce(a.content->>'heard', '')) <> '' \
         ORDER BY a.content->>'reply_to', a.seq DESC) \
         SELECT {FEED_EVENT_JSON} || {FEED_TURN_STATE_JSON} FROM page e \
         LEFT JOIN final_speech ON final_speech.reply_to = e.id::text ORDER BY e.seq"
    )
}

/// Keep older actions mounted unless a lone order card matches its own
/// rejected proposal. Even then an order under the proposal key may need
/// reconciliation (see `confirm::decide`). Never trust the card's stored status.
/// Old calls without attempt records need the legacy recovery cursor.
async fn history_replay_check(
    tx: &mut AuthenticatedTransaction<'_>,
    actor: &DeskActor,
    thread_id: Uuid,
    first: i32,
    last: i32,
    has_question: bool,
    count_orders: bool,
) -> Result<(bool, i64), ApiError> {
    // The page and this guard use separate READ COMMITTED snapshots. A
    // running attempt could have just finished and appended its answer.
    // The scan can still visit all older events. Check at most 64 proposals
    // and force replay on a 65th candidate regardless of scan order.
    let sql = r#"WITH older AS MATERIALIZED (
            SELECT row_number() OVER () AS n, e.id,
                CASE WHEN e.kind = 'assistant_turn' AND e.mode = 'type'
                    AND e.artifacts->1 IS NULL
                    AND e.artifacts->0->>'artifact_type' = 'order_proposal'
                    AND jsonb_typeof(e.artifacts->0->'proposal_id') = 'string'
                THEN e.artifacts->0->>'proposal_id' END AS proposal_id
            FROM public.desk_events e
            WHERE e.thread_id = $1 AND e.user_id = $2 AND e.organization_id = $3 AND e.seq < $4
              AND (
                (e.artifacts <> '[]'::jsonb AND (
                    e.artifacts @> '[{"artifact_type":"order_proposal"}]' OR
                    e.artifacts @> '[{"artifact_type":"ladder_proposal"}]' OR
                    e.artifacts @> '[{"artifact_type":"mandate_proposal"}]' OR
                    e.artifacts @> '[{"artifact_type":"clarification"}]'
                ))
                OR (e.kind = 'user_voice' AND e.mode = 'call' AND NOT EXISTS (
                    SELECT 1 FROM public.desk_turn_attempts a
                    WHERE a.user_event_id = e.id AND a.thread_id = e.thread_id
                      AND a.user_id = $2 AND a.organization_id = $3))
              )
            LIMIT 65
        )
        SELECT EXISTS (
            SELECT 1 FROM public.desk_events e
            WHERE e.thread_id = $1 AND e.user_id = $2 AND e.organization_id = $3 AND e.seq > $6
        ) OR EXISTS (
            SELECT 1 FROM public.desk_turn_attempts a
            WHERE a.thread_id = $1 AND a.user_id = $2 AND a.organization_id = $3
              AND a.status = 'running' AND a.lease_expires_at > statement_timestamp()
              AND EXISTS (SELECT 1 FROM public.desk_events e
                  WHERE e.id = a.user_event_id AND e.thread_id = $1
                    AND e.user_id = $2 AND e.organization_id = $3 AND e.seq < $4)
        ) OR EXISTS (
            SELECT 1 FROM older o
            WHERE CASE WHEN o.n > 64 OR o.proposal_id IS NULL THEN true ELSE NOT EXISTS (
                SELECT 1 FROM public.desk_proposals p
                WHERE p.id = CASE WHEN pg_input_is_valid(o.proposal_id, 'uuid')
                                  THEN o.proposal_id::uuid END
                  AND p.id::text = o.proposal_id AND p.event_id = o.id
                  AND p.thread_id = $1 AND p.user_id = $2 AND p.organization_id = $3
                  AND p.kind = 'single_order'
                  AND p.ladder_group_id IS NULL AND p.ladder_row_index IS NULL
                  AND p.status = 'rejected' AND p.order_id IS NULL
                  AND p.executed_by_mandate_id IS NULL
                  AND NOT EXISTS (
                      SELECT 1 FROM public.orderbook_orders k
                      WHERE k.idempotency_operation = 'order.create'
                        AND k.idempotency_key = 'desk-proposal-' || p.id::text
                        AND k.organization_id = p.organization_id AND k.owner_user_id = p.user_id
                        AND k.created_by_actor_user_id = p.user_id
                  )
            ) END
        ) OR (NOT $5 AND EXISTS (
            SELECT 1 FROM (
                SELECT e.id FROM public.desk_events e
                WHERE e.thread_id = $1 AND e.user_id = $2 AND e.organization_id = $3
                  AND e.seq < $4 AND e.kind IN ('user_text','user_voice','user_forwarded')
                ORDER BY e.seq DESC LIMIT 1
            ) last_question
            WHERE (SELECT a.status FROM public.desk_turn_attempts a
                   WHERE a.user_event_id = last_question.id AND a.thread_id = $1
                     AND a.user_id = $2 AND a.organization_id = $3
                   ORDER BY a.attempt DESC LIMIT 1) IS DISTINCT FROM 'completed'
        )), CASE WHEN $7 THEN
            (SELECT count(*) FROM (SELECT 1 FROM older LIMIT 5) candidates)
            ELSE 0 END"#;
    sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(thread_id)
        .bind(actor.user_id)
        .bind(actor.organization_id)
        .bind(first)
        .bind(has_question)
        .bind(last)
        .bind(count_orders)
        .fetch_one(tx.connection())
        .await
        .map_err(|_| ApiError::database())
}

/// Return the number of pinned pairs and the number of recent rows they
/// replace. The replay check's count is only a sizing hint. The next query
/// must prove coverage up to the first row we actually keep.
fn order_cut(page: &[Value], orders: HistoryPageOptions, older: i64) -> Option<(usize, usize)> {
    let limit = orders.limit;
    if limit == 1 {
        return (page.len() > 2).then_some((1, 2));
    }
    let mut needed = usize::try_from(older).ok()?;
    if !(1..=limit).contains(&needed) {
        return None;
    }
    // A clarification cannot be projected as an order. An opted-in reader
    // can retain the whole tail and read up to four pairs alongside it.
    if orders.keep_recent
        && page.len() == MAX_RECENT_PAGE as usize
        && page[..2 * needed].iter().any(|row| {
            row["artifacts"].as_array().is_some_and(|cards| {
                cards
                    .iter()
                    .any(|card| card["artifact_type"] == "clarification")
            })
        })
    {
        return Some((needed, 0));
    }
    // Reserving room for a pair can displace another order. Find the
    // smallest fitting cut in at most eight rows.
    for count in 1..=limit {
        if page.len() <= 2 * count {
            break;
        }
        for row in &page[2 * (count - 1)..2 * count] {
            let cards = row["artifacts"].as_array()?;
            // Only a sizing hint. The same database proof must cover
            // displaced tables as well as those outside the original page.
            match cards.as_slice() {
                [] => {}
                [card] if card["artifact_type"] == "offer_table" => {}
                _ => needed += 1,
            }
        }
        if count == needed {
            return Some((count, 2 * count));
        }
    }
    None
}

/// The database enforces event IDs and non-null client turn IDs. The JSON
/// references in another answer or ladder have no such uniqueness constraint.
fn repeats_earlier_order(pair: &[Value], tail: &[Value]) -> bool {
    let card = &pair[1]["artifacts"][0];
    let id = &card["proposal_id"];
    tail.iter().any(|row| {
        row["content"]["reply_to"] == pair[0]["id"]
            || row["content"]["proposal_ids"]
                .as_array()
                .is_some_and(|ids| ids.contains(id))
            || row["artifacts"].as_array().is_none_or(|items| {
                items.iter().any(|item| {
                    item["artifact_id"] == card["artifact_id"]
                        || item["proposal_id"] == *id
                        || item["rows"]
                            .as_array()
                            .is_some_and(|rows| rows.iter().any(|leg| leg["proposal_id"] == *id))
                })
            })
    })
}

/// Only complete typed turns and at most four verified pending single
/// orders are eligible. Check coverage, associations, outstanding order keys
/// and stored terms in one statement snapshot. No per-order queries.
async fn earlier_orders(
    tx: &mut AuthenticatedTransaction<'_>,
    actor: &DeskActor,
    thread_id: Uuid,
    before: i32,
    last: i32,
    count: usize,
    tail: &[Value],
) -> Result<Option<Vec<Value>>, ApiError> {
    if before > 32_768 {
        return Ok(None);
    }
    // Each question and answer can occur in at most one pair: sequence is
    // unique per thread, the two kinds are disjoint and attempt 1 is unique
    // per question. Count equality therefore proves coverage even across gaps.
    // The shared feed projection refers to final_speech. No typed question
    // or answer has a call transcript. Up to four other answers may
    // contain a single read-only offer table. A ninth card-bearing turn
    // always fails the count, independent of which rows the LIMIT sees.
    // Check for linked proposals once across those tables. The CASE skips
    // this unindexed event-ID check entirely when there are no tables.
    let sql = format!(
        r#"WITH pairs AS MATERIALIZED (
            SELECT q.seq, q.id AS question, r.id AS answer, a.id AS attempt,
                   r.artifacts <> '[]'::jsonb AS has_cards
            FROM public.desk_events q
            JOIN public.desk_events r ON r.thread_id = q.thread_id AND r.seq - 1 = q.seq
                AND r.user_id = q.user_id AND r.organization_id = q.organization_id
            JOIN public.desk_turn_attempts a ON a.user_event_id = q.id AND a.attempt = 1
                AND a.thread_id = q.thread_id AND a.user_id = q.user_id
                AND a.organization_id = q.organization_id AND a.status = 'completed'
            WHERE q.thread_id = $1 AND q.user_id = $2 AND q.organization_id = $3
              AND q.seq < $4 AND q.kind = 'user_text' AND q.mode = 'type'
              AND q.artifacts = '[]'::jsonb
              AND jsonb_typeof(q.content->'text') = 'string'
              AND q.content->>'attached_untrusted_text' IS NULL
              AND q.content->'reply_to' IS NULL
              AND coalesce(q.content->'proposal_ids', '[]'::jsonb) = '[]'::jsonb
              AND r.seq < $4 AND r.kind = 'assistant_turn' AND r.mode = 'type'
              AND r.client_turn_id IS NULL AND r.content->>'reply_to' = q.id::text
              AND jsonb_typeof(r.content->'reply') = 'string'
              AND (r.artifacts <> '[]'::jsonb OR coalesce(r.content->'proposal_ids','[]'::jsonb) = '[]'::jsonb)
        ), cards AS MATERIALIZED (
            SELECT c.seq, c.question, c.answer, c.attempt, e.artifacts,
                   e.content->'proposal_ids' AS proposal_ids
            FROM pairs c JOIN public.desk_events e ON e.id = c.answer
            WHERE c.has_cards AND e.thread_id = $1 AND e.user_id = $2 AND e.organization_id = $3
            LIMIT 9
        ), offers AS MATERIALIZED (
            SELECT question, answer, attempt, artifacts->0 AS card FROM cards
            WHERE artifacts->1 IS NULL AND artifacts->0->>'artifact_type' = 'offer_table'
              AND coalesce(proposal_ids, '[]'::jsonb) = '[]'::jsonb
              AND octet_length(artifacts::text) <= 16384
            LIMIT 4
        ), offer_events AS (
            SELECT question AS id FROM offers UNION ALL SELECT answer FROM offers
        )
        SELECT {columns},
            coalesce((SELECT jsonb_agg(card) FROM offers), '[]'::jsonb) AS tables,
            (SELECT jsonb_agg(({FEED_EVENT_JSON} || {FEED_TURN_STATE_JSON}) ORDER BY e.seq)
             FROM public.desk_events e
             CROSS JOIN (VALUES (NULL::text)) AS final_speech(heard)
             WHERE e.id IN (pair.question, pair.answer)
               AND e.thread_id = $1 AND e.user_id = $2 AND e.organization_id = $3) AS turn
        FROM cards pair JOIN public.desk_proposals p ON p.id =
            CASE WHEN pg_input_is_valid(pair.artifacts->0->>'proposal_id', 'uuid')
                 THEN (pair.artifacts->0->>'proposal_id')::uuid END
        WHERE (SELECT count(*) FROM cards) = $6 + (SELECT count(*) FROM offers)
          AND CASE WHEN EXISTS (SELECT 1 FROM offers) THEN NOT EXISTS (
              SELECT 1 FROM public.desk_proposals linked
              WHERE linked.thread_id = $1 AND linked.user_id = $2 AND linked.organization_id = $3
                AND (linked.attempt_id IN (SELECT attempt FROM offers)
                  OR linked.user_event_id IN (SELECT id FROM offer_events)
                  OR linked.event_id IN (SELECT id FROM offer_events))
          ) ELSE true END
          AND (SELECT count(*) * 2 FROM pairs) = (
              SELECT count(*) FROM public.desk_events
              WHERE thread_id = $1 AND user_id = $2 AND organization_id = $3 AND seq < $4)
          AND NOT EXISTS (SELECT 1 FROM public.desk_events
              WHERE thread_id = $1 AND user_id = $2 AND organization_id = $3 AND seq > $5)
          AND NOT EXISTS (SELECT 1 FROM public.desk_turn_attempts t
              WHERE t.thread_id = $1 AND t.user_id = $2 AND t.organization_id = $3
                AND (t.attempt > 1 OR t.status <> 'completed'))
          AND pair.artifacts->1 IS NULL AND pair.artifacts->0->>'artifact_type' = 'order_proposal'
          AND pair.proposal_ids = jsonb_build_array(p.id)
          AND p.thread_id = $1 AND p.user_id = $2 AND p.organization_id = $3
          AND p.event_id = pair.answer AND p.user_event_id = pair.question AND p.attempt_id = pair.attempt
          AND p.kind = 'single_order' AND p.status = 'pending' AND p.order_id IS NULL
          AND p.limit_price_usd IS NOT NULL AND (p.expires_at IS NULL OR p.expires_at > statement_timestamp())
          AND p.executed_by_mandate_id IS NULL AND p.ladder_group_id IS NULL AND p.ladder_row_index IS NULL
          AND NOT EXISTS (SELECT 1 FROM public.orderbook_orders k
              WHERE k.idempotency_operation = 'order.create'
                AND k.idempotency_key = 'desk-proposal-' || p.id::text
                AND k.organization_id = p.organization_id AND k.owner_user_id = p.user_id
                AND k.created_by_actor_user_id = p.user_id)
        ORDER BY pair.seq"#,
        columns = proposals::PROPOSAL_COLUMNS
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(thread_id)
        .bind(actor.user_id)
        .bind(actor.organization_id)
        .bind(before)
        .bind(last)
        .bind(i64::try_from(count).map_err(|_| ApiError::internal())?)
        .fetch_all(tx.connection())
        .await
        .map_err(|_| ApiError::database())?;
    // The counts before and after the proposal join must agree. No
    // unrecognized card or failed order join may disappear as a table.
    let Some(first) = rows.first().filter(|_| rows.len() == count) else {
        return Ok(None);
    };
    let Value::Array(tables) = first
        .try_get::<Value, _>("tables")
        .map_err(|_| ApiError::database())?
    else {
        return Ok(None);
    };
    let mut events = Vec::with_capacity(2 * count);
    let mut artifact_ids = std::collections::HashSet::new();
    for card in tables {
        // A typed round trip also rejects extra fields on a table or row,
        // including proposal aliases the deserializer would otherwise ignore.
        let Ok(table @ super::artifacts::DeskArtifact::OfferTable { artifact_id, .. }) =
            serde_json::from_value(card.clone())
        else {
            return Ok(None);
        };
        if json!(table) != card
            || !artifact_ids.insert(artifact_id)
            || tail.iter().any(|row| {
                row["artifacts"].as_array().is_some_and(|items| {
                    items
                        .iter()
                        .any(|item| item["artifact_id"] == card["artifact_id"])
                })
            })
        {
            return Ok(None);
        }
    }
    for row in &rows {
        let stored = match proposals::stored_from_row(row) {
            Ok(stored) => stored,
            Err(error) if error.kind == ApiErrorKind::Unexpected => return Ok(None),
            Err(error) => return Err(error),
        };
        let Value::Array(turn) = row
            .try_get::<Value, _>("turn")
            .map_err(|_| ApiError::database())?
        else {
            return Ok(None);
        };
        let [question, answer] = turn.as_slice() else {
            return Ok(None);
        };
        // The market snapshot and artifact ID belong to the original card.
        // All remaining fields must still match the stored order exactly.
        let card = &answer["artifacts"][0];
        let Ok(super::artifacts::DeskArtifact::OrderProposal {
            artifact_id,
            executable_market,
            accepts_orders,
            ..
        }) = serde_json::from_value(card.clone())
        else {
            return Ok(None);
        };
        let mut expected = json!(stored.order_artifact(proposals::MarketCheck {
            executable_market,
            accepts_orders,
        }));
        expected["artifact_id"] = json!(artifact_id);
        if question["turn_state"] != "completed"
            || stored.thread_id != thread_id
            || answer["id"] != json!(stored.event_id)
            || stored.status() != ProposalStatus::Pending
            || stored.order_id.is_some()
            || !artifact_ids.insert(artifact_id)
            || !stored
                .terms
                .digest()
                .is_ok_and(|digest| digest == stored.terms_digest)
            || *card != expected
        {
            return Ok(None);
        }
        events.extend(turn);
    }
    Ok(Some(events))
}

/// Return the newest complete events before an exclusive cursor. A byte
/// boundary drops whole events from the old end. Allow one oversized row
/// so the caller can always advance, as with the ordinary small-page read.
async fn reverse_event_page(
    tx: &mut AuthenticatedTransaction<'_>,
    actor: &DeskActor,
    thread_id: Uuid,
    before: Option<i32>,
    limit: i64,
    orders: HistoryPageOptions,
    response: &mut Value,
) -> Result<bool, ApiError> {
    let mut page: Vec<Value> = sqlx::query_scalar(sqlx::AssertSqlSafe(feed_page_sql(true)))
        .bind(thread_id)
        .bind(actor.user_id)
        .bind(before.map_or(i32::MAX, |seq| seq - 1))
        .bind(limit + 1)
        .bind(actor.organization_id)
        .fetch_all(tx.connection())
        .await
        .map_err(|_| ApiError::database())?;
    let mut earlier = page.len() > usize::try_from(limit).map_err(|_| ApiError::internal())?;
    if earlier {
        page.remove(0);
    }
    orchestrator::refresh_event_cards(tx.connection(), actor, thread_id, &mut page).await?;
    super::watches::project_drafts(tx.connection(), actor, orders.watches, &mut page).await?;
    let mut buf = Vec::new();
    serde_json::to_writer(&mut buf, &*response).map_err(|_| ApiError::internal())?;
    let mut left = EVENT_PAGE_BYTES.saturating_sub(buf.len());
    let mut count = 0;
    for event in page.iter().rev() {
        buf.clear();
        serde_json::to_writer(&mut buf, event).map_err(|_| ApiError::internal())?;
        let size = buf.len() + usize::from(count > 0);
        if count > 0 && size > left {
            earlier = true;
            break;
        }
        left = left.saturating_sub(size);
        count += 1;
    }
    page.drain(..page.len() - count);
    if before.is_none() && earlier {
        let sequence = |event: Option<&Value>| {
            event
                .and_then(|event| event["seq"].as_i64())
                .and_then(|seq| i32::try_from(seq).ok())
                .ok_or_else(ApiError::internal)
        };
        let first = sequence(page.first())?;
        let last = sequence(page.last())?;
        let has_question = page.iter().any(|event| {
            matches!(
                event["kind"].as_str(),
                Some("user_text" | "user_voice" | "user_forwarded")
            )
        });
        let (replay, candidates) = history_replay_check(
            tx,
            actor,
            thread_id,
            first,
            last,
            has_question,
            orders.limit > 1 && first <= 32_768,
        )
        .await?;
        if replay {
            let Some((count, cut)) = order_cut(&page, orders, candidates) else {
                return Ok(false);
            };
            let before = sequence(page.get(cut))?;
            let Some(pairs) =
                earlier_orders(tx, actor, thread_id, before, last, count, &page[cut..]).await?
            else {
                return Ok(false);
            };
            if pairs
                .chunks_exact(2)
                .any(|pair| repeats_earlier_order(pair, &page[cut..]))
            {
                return Ok(false);
            }
            // Charge all pairs before reclaiming their slots.
            buf.clear();
            serde_json::to_writer(&mut buf, &pairs).map_err(|_| ApiError::internal())?;
            let marker_bytes = if cut == 0 {
                br#","kept_recent":true"#.len()
            } else {
                0
            };
            if buf.len() + br#","earlier_order":"#.len() + marker_bytes > left {
                return Ok(false);
            }
            if cut == 0 {
                response["kept_recent"] = Value::Bool(true);
            }
            page.drain(..cut);
            response["earlier_order"] = Value::Array(pairs);
        }
    }
    response["has_earlier"] = Value::Bool(earlier);
    response["events"] = Value::Array(page);
    Ok(true)
}

async fn thread_events_in(
    tx: &mut AuthenticatedTransaction<'_>,
    thread_id: Uuid,
    query: Result<EventsQuery, ApiError>,
    orders: HistoryPageOptions,
) -> Result<Value, ApiError> {
    let actor = desk_actor(tx)?;
    let query = query?;
    let limit = query.limit.unwrap_or(DEFAULT_PAGE);
    let reverse = query.recent.unwrap_or(false) || query.before_seq.is_some();
    if reverse
        && (query.after_seq.is_some()
            || (query.recent.unwrap_or(false) && query.before_seq.is_some())
            || query.before_seq.is_some_and(|seq| seq <= 0)
            || !(1..=MAX_RECENT_PAGE).contains(&limit))
    {
        return Err(invalid_request(
            "Use recent or a positive before_seq with a limit from 1 to 100.",
        ));
    }
    if !(1..=MAX_EVENT_PAGE).contains(&limit) {
        return Err(invalid_request("Use a limit from 1 to 1000."));
    }
    let thread_sql = format!(
        "SELECT {THREAD_JSON} FROM public.desk_threads t \
         WHERE t.id = $1 AND t.user_id = $2 AND t.organization_id = $3"
    );
    let thread: Option<Value> = sqlx::query_scalar(sqlx::AssertSqlSafe(thread_sql))
        .bind(thread_id)
        .bind(actor.user_id)
        .bind(actor.organization_id)
        .fetch_optional(tx.connection())
        .await
        .map_err(|_| ApiError::database())?;
    let thread =
        thread.ok_or_else(|| not_found("THREAD_NOT_FOUND", "The thread was not found."))?;
    let mut response = json!({
        "thread": thread, "events": [], "has_more": false, "max_event_page_size": MAX_EVENT_PAGE
    });
    if reverse {
        response["has_earlier"] = Value::Bool(false);
        if reverse_event_page(
            tx,
            &actor,
            thread_id,
            query.before_seq,
            limit,
            orders,
            &mut response,
        )
        .await?
        {
            return Ok(response);
        }
    }
    let events_sql = feed_page_sql(false);
    let mut events = Vec::new();
    let mut remaining = limit;
    let mut after_seq = query.after_seq.unwrap_or(0);
    let mut encoded = Vec::new();
    let mut bytes_left = EVENT_PAGE_BYTES;
    let bound_bytes = reverse || limit > MAX_PAGE;
    if bound_bytes {
        serde_json::to_writer(&mut encoded, &response).map_err(|_| ApiError::internal())?;
        bytes_left = bytes_left.saturating_sub(encoded.len());
    }
    // Keep the database working set at one ordinary page plus a lookahead.
    // Count projected JSON, including attachments and refreshed card fields.
    let has_more = 'pages: loop {
        let take = remaining.min(MAX_PAGE);
        let mut batch: Vec<Value> = sqlx::query_scalar(sqlx::AssertSqlSafe(events_sql.clone()))
            .bind(thread_id)
            .bind(actor.user_id)
            .bind(after_seq)
            .bind(take + 1)
            .bind(actor.organization_id)
            .fetch_all(tx.connection())
            .await
            .map_err(|_| ApiError::database())?;
        let count = usize::try_from(take).map_err(|_| ApiError::internal())?;
        let more = batch.len() > count;
        batch.truncate(count);
        orchestrator::refresh_event_cards(tx.connection(), &actor, thread_id, &mut batch).await?;
        super::watches::project_drafts(tx.connection(), &actor, orders.watches, &mut batch).await?;
        for event in batch {
            if bound_bytes {
                encoded.clear();
                serde_json::to_writer(&mut encoded, &event).map_err(|_| ApiError::internal())?;
                let size = encoded.len() + usize::from(!events.is_empty());
                if size > bytes_left && !(reverse && events.is_empty()) {
                    if events.is_empty() {
                        return Err(invalid_request(
                            "Read this event with a limit of 200 or less.",
                        ));
                    }
                    break 'pages true;
                }
                bytes_left = bytes_left.saturating_sub(size);
            }
            events.push(event);
        }
        remaining -= take;
        if !more || remaining == 0 {
            break more;
        }
        after_seq = events
            .last()
            .and_then(|event| event["seq"].as_i64())
            .and_then(|seq| i32::try_from(seq).ok())
            .ok_or_else(ApiError::internal)?;
    };
    response["events"] = Value::Array(events);
    response["has_more"] = Value::Bool(has_more);
    Ok(response)
}

/// The turn runs after the account check, outside its transaction: the model
/// call must not hold the user's row lock.
async fn run_turn(
    State(runtime): State<DeskRuntime>,
    Path(thread_id): Path<Uuid>,
    request: Request,
) -> Response {
    let headers = request.headers().clone();
    let parsed = body::<TurnBody>(request).await;
    let admitted = authenticated(
        &runtime,
        &headers,
        "POST",
        THREAD_TURNS,
        Gate::ActiveTrader,
        move |tx| Box::pin(admit_turn_in(tx, parsed)),
    )
    .await;
    let (actor, turn) = match admitted {
        Ok(admitted) => admitted,
        Err(response) => return response,
    };
    let result = orchestrator::run_turn(&runtime, actor, thread_id, turn).await;
    respond(result.map_err(api_response))
}

async fn admit_turn_in(
    tx: &mut AuthenticatedTransaction<'_>,
    parsed: Result<TurnBody, ApiError>,
) -> Result<(DeskActor, TurnBody), ApiError> {
    let actor = desk_actor(tx)?;
    let turn = parsed?;
    turn.validate()?;
    Ok((actor, turn))
}

// ---- proposals -------------------------------------------------------------------

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct ProposalQuery {
    status: Option<String>,
    /// Only the rows of this ladder, for a ladder older than the newest page.
    ladder_group_id: Option<Uuid>,
    limit: Option<i64>,
}

async fn list_proposals(
    State(runtime): State<DeskRuntime>,
    query: QueryResult<ProposalQuery>,
    headers: HeaderMap,
) -> Response {
    let query = query_value(query);
    let result = authenticated(
        &runtime,
        &headers,
        "GET",
        PROPOSALS,
        Gate::ActiveTrader,
        move |tx| Box::pin(list_proposals_in(tx, query)),
    )
    .await;
    respond(result)
}

async fn list_proposals_in(
    tx: &mut AuthenticatedTransaction<'_>,
    query: Result<ProposalQuery, ApiError>,
) -> Result<Value, ApiError> {
    let actor = desk_actor(tx)?;
    let query = query?;
    let limit = page_limit(query.limit)?;
    let status = match query.status.as_deref() {
        None => None,
        Some(text) => {
            let parsed = ProposalStatus::parse(text);
            Some(parsed.ok_or_else(|| invalid_request("Use a known proposal status."))?)
        }
    };
    let stored = proposals::list_proposals(
        tx.connection(),
        &actor,
        status,
        query.ladder_group_id,
        limit,
    )
    .await?;
    let items: Vec<Value> = stored.iter().map(|view| view.to_json(None)).collect();
    Ok(json!({"proposals": items}))
}

async fn trader_actor_in(tx: &mut AuthenticatedTransaction<'_>) -> Result<DeskActor, ApiError> {
    desk_actor(tx)
}

/// `GET /api/desk/proposals/{id}`: one proposal of the caller, also one
/// older than the newest page, with the market claims of its slice now.
async fn read_proposal(
    State(runtime): State<DeskRuntime>,
    Path(proposal_id): Path<Uuid>,
    headers: HeaderMap,
) -> Response {
    let policy = runtime.app.policy.clone();
    let found = authenticated(
        &runtime,
        &headers,
        "GET",
        PROPOSAL,
        Gate::ActiveTrader,
        move |tx| Box::pin(read_proposal_in(tx, proposal_id, policy)),
    )
    .await;
    let proposal = match found {
        Ok(proposal) => proposal,
        Err(response) => return response,
    };
    let terms = &proposal.stored.terms;
    let market = proposals::market_check_at(
        &runtime.app,
        &terms.market_product,
        &terms.delivery_point,
        &terms.availability_window,
        Utc::now(),
    )
    .await;
    respond(Ok(json!({"proposal": proposal.to_json(Some(market))})))
}

async fn read_proposal_in(
    tx: &mut AuthenticatedTransaction<'_>,
    proposal_id: Uuid,
    policy: Arc<MarketPolicy>,
) -> Result<proposals::ProposalView, ApiError> {
    let actor = desk_actor(tx)?;
    proposals::proposal_view(tx.connection(), &actor, proposal_id, &policy)
        .await?
        .ok_or_else(|| not_found("PROPOSAL_NOT_FOUND", "The proposal was not found."))
}

/// A ladder confirmation accepts only the passkey assertion.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct ConfirmBody {
    #[serde(default)]
    webauthn_assertion: Option<WebAuthnAssertion>,
}

/// The verification field is exclusive to one proposal. Only absence means
/// ordinary placement. A present null must never deserialize as None.
#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct SingleConfirmBody {
    #[serde(default)]
    webauthn_assertion: Option<WebAuthnAssertion>,
    #[serde(default, deserialize_with = "reconcile_digest")]
    reconcile_terms_digest: Option<String>,
}

fn reconcile_digest<'de, D: serde::Deserializer<'de>>(
    input: D,
) -> Result<Option<String>, D::Error> {
    let digest = String::deserialize(input)?;
    if digest.trim().is_empty() {
        return Err(serde::de::Error::custom("Expected a nonempty terms digest"));
    }
    Ok(Some(digest))
}

/// The passkey step-up of one click: its purpose and the exact target that
/// the client's challenge names.
struct ClickStepUp {
    purpose: StepUpPurpose,
    target_id: String,
    assertion: Option<WebAuthnAssertion>,
}

/// Authenticate a click on a proposal or ladder, verify its passkey step-up
/// when the user has a passkey, and keep the access for the order command
/// and the request metadata for its audit columns. The challenge is used in
/// the authentication transaction, so it cannot be replayed.
async fn admit_click(
    runtime: &DeskRuntime,
    headers: &HeaderMap,
    peer: Option<IpAddr>,
    path: &str,
    step_up: ClickStepUp,
) -> Result<ConfirmRequest, Response> {
    let now = Utc::now();
    let access = verify_access(runtime, headers).map_err(|refused| *refused)?;
    let order_access = confirm::copy_access(&access);
    let settings = WebAuthnSettings::from_app(&runtime.app);
    let (actor, executed_via) = authenticated_as(
        runtime,
        access,
        "POST",
        path,
        Gate::ActiveTrader,
        move |tx| Box::pin(admit_click_in(tx, settings, step_up)),
    )
    .await?;
    let audit = confirm::audit_context(peer, headers).map_err(api_response)?;
    Ok(ConfirmRequest {
        access: order_access,
        actor,
        audit,
        now,
        executed_via,
    })
}

async fn admit_click_in(
    tx: &mut AuthenticatedTransaction<'_>,
    settings: Option<WebAuthnSettings>,
    step_up: ClickStepUp,
) -> Result<(DeskActor, ExecutedVia), ApiError> {
    let actor = desk_actor(tx)?;
    let verified = require_step_up(
        tx.connection(),
        settings.as_ref(),
        actor.user_id,
        step_up.purpose,
        &step_up.target_id,
        step_up.assertion.as_ref(),
    )
    .await?;
    let executed_via = match verified {
        StepUp::Verified { .. } => ExecutedVia::PasskeyConfirm,
        StepUp::NotRequired => ExecutedVia::HumanConfirm,
    };
    Ok((actor, executed_via))
}

pub(super) type Peer = Option<axum::Extension<axum::extract::ConnectInfo<SocketAddr>>>;

pub(super) fn peer_ip(peer: Peer) -> Option<IpAddr> {
    peer.map(|peer| peer.0.0.ip())
}

async fn confirm_proposal(
    State(runtime): State<DeskRuntime>,
    peer: Peer,
    Path(proposal_id): Path<Uuid>,
    request: Request,
) -> Response {
    let headers = request.headers().clone();
    let body = match optional_body::<SingleConfirmBody>(request).await {
        Ok(body) => body,
        Err(error) => return api_response(error),
    };
    // An assertion for checking an existing order cannot authorize a new
    // placement, even if the caller omits the verification field.
    let target_id = match &body.reconcile_terms_digest {
        Some(digest) => format!("reconcile:{proposal_id}:{digest}"),
        None => proposal_id.to_string(),
    };
    let step_up = ClickStepUp {
        purpose: StepUpPurpose::ConfirmProposal,
        target_id,
        assertion: body.webauthn_assertion,
    };
    let admitted = admit_click(&runtime, &headers, peer_ip(peer), PROPOSAL_CONFIRM, step_up);
    let request = match admitted.await {
        Ok(request) => request,
        Err(response) => return response,
    };
    let result = confirm::confirm_single(
        &runtime.app,
        request,
        proposal_id,
        confirm::ConfirmIntent::Single(body.reconcile_terms_digest),
    )
    .await;
    respond(result.map_err(api_response))
}

async fn confirm_ladder(
    State(runtime): State<DeskRuntime>,
    peer: Peer,
    Path(ladder_group_id): Path<Uuid>,
    request: Request,
) -> Response {
    let headers = request.headers().clone();
    let body = match optional_body::<ConfirmBody>(request).await {
        Ok(body) => body,
        Err(error) => return api_response(error),
    };
    let step_up = ClickStepUp {
        purpose: StepUpPurpose::ConfirmLadder,
        target_id: ladder_group_id.to_string(),
        assertion: body.webauthn_assertion,
    };
    let admitted = admit_click(
        &runtime,
        &headers,
        peer_ip(peer),
        LADDER_CONFIRM_ALL,
        step_up,
    );
    let request = match admitted.await {
        Ok(request) => request,
        Err(response) => return response,
    };
    let result = confirm::confirm_ladder(&runtime.app, request, ladder_group_id).await;
    respond(result.map_err(api_response))
}

async fn discard_proposal(
    State(runtime): State<DeskRuntime>,
    Path(proposal_id): Path<Uuid>,
    headers: HeaderMap,
) -> Response {
    let admitted = authenticated(
        &runtime,
        &headers,
        "POST",
        PROPOSAL_DISCARD,
        Gate::ActiveTrader,
        |tx| Box::pin(trader_actor_in(tx)),
    )
    .await;
    let actor = match admitted {
        Ok(actor) => actor,
        Err(response) => return response,
    };
    let result = confirm::discard_proposal(&runtime.app, actor, proposal_id).await;
    if let Ok(discarded) = &result {
        confirm::publish_proposal(&runtime.app, &actor, discarded);
    }
    respond(result.map_err(api_response))
}

// ---- admin -----------------------------------------------------------------------

async fn list_controls(State(runtime): State<DeskRuntime>, headers: HeaderMap) -> Response {
    let result = authenticated(
        &runtime,
        &headers,
        "GET",
        ADMIN_CONTROLS,
        Gate::Admin,
        |tx| Box::pin(list_controls_in(tx)),
    )
    .await;
    respond(result)
}

async fn list_controls_in(tx: &mut AuthenticatedTransaction<'_>) -> Result<Value, ApiError> {
    let controls = profile::list_controls(tx.connection()).await?;
    Ok(json!({"controls": controls}))
}

async fn set_control(State(runtime): State<DeskRuntime>, request: Request) -> Response {
    let headers = request.headers().clone();
    let parsed = body::<ControlUpdate>(request).await;
    let result = authenticated(
        &runtime,
        &headers,
        "PUT",
        ADMIN_CONTROLS,
        Gate::Admin,
        move |tx| Box::pin(set_control_in(tx, parsed)),
    )
    .await;
    respond(result)
}

async fn set_control_in(
    tx: &mut AuthenticatedTransaction<'_>,
    parsed: Result<ControlUpdate, ApiError>,
) -> Result<Value, ApiError> {
    let update = parsed?;
    let limits = update.check()?;
    let admin = tx.actor().clone();
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(CONTROL_LOCK)
        .execute(tx.connection())
        .await
        .map_err(|_| ApiError::database())?;
    let previous = profile::locked_control(tx.connection(), &update.scope, update.scope_id).await?;
    let control = profile::upsert_control(tx.connection(), &update, &limits, admin.id).await?;
    let was_paused = previous.as_ref().is_some_and(|old| old["paused"] == true);
    if update.paused != was_paused {
        super::watches::spread::invalidate_for_pause(tx.connection(), &update).await?;
    }
    let event = AuditEvent {
        kind: AuditKind::ControlChanged,
        mode: ActorMode::Admin,
        user_id: Some(admin.id),
        organization_id: admin.organization_id,
        thread_id: None,
        payload: json!({"control": control, "previous": previous}),
    };
    append_audit(tx.connection(), event).await?;
    Ok(control)
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct AuditQuery {
    user_id: Option<Uuid>,
    organization_id: Option<Uuid>,
    thread_id: Option<Uuid>,
    kind: Option<String>,
    before_id: Option<i64>,
    from: Option<DateTime<Utc>>,
    to: Option<DateTime<Utc>>,
    limit: Option<i64>,
}

impl AuditQuery {
    fn check(&self) -> Result<(), ApiError> {
        let known_kind = self
            .kind
            .as_deref()
            .is_none_or(|kind| AuditKind::parse(kind).is_some());
        let reversed = matches!((self.from, self.to), (Some(from), Some(to)) if from > to);
        if !known_kind || reversed || self.before_id.is_some_and(|id| id <= 0) {
            return Err(invalid_request("The audit query is invalid."));
        }
        Ok(())
    }
}

async fn list_audit(
    State(runtime): State<DeskRuntime>,
    query: QueryResult<AuditQuery>,
    headers: HeaderMap,
) -> Response {
    let query = query_value(query);
    let result = authenticated(
        &runtime,
        &headers,
        "GET",
        ADMIN_AUDIT,
        Gate::Admin,
        move |tx| Box::pin(list_audit_in(tx, query)),
    )
    .await;
    respond(result)
}

async fn list_audit_in(
    tx: &mut AuthenticatedTransaction<'_>,
    query: Result<AuditQuery, ApiError>,
) -> Result<Value, ApiError> {
    let query = query?;
    query.check()?;
    let limit = page_limit(query.limit)?;
    let events: Vec<Value> = sqlx::query_scalar(
        "SELECT jsonb_build_object('id', id, 'at', at, 'user_id', user_id, \
         'organization_id', organization_id, 'thread_id', thread_id, 'kind', kind, \
         'actor_mode', actor_mode, 'payload', payload, 'prev_hash', prev_hash, 'hash', hash) \
         FROM public.desk_audit_events WHERE ($1::uuid IS NULL OR user_id = $1) \
         AND ($2::uuid IS NULL OR organization_id = $2) AND ($3::uuid IS NULL OR thread_id = $3) \
         AND ($4::text IS NULL OR kind = $4) AND ($5::bigint IS NULL OR id < $5) \
         AND ($6::timestamptz IS NULL OR at >= $6) AND ($7::timestamptz IS NULL OR at <= $7) \
         ORDER BY id DESC LIMIT $8",
    )
    .bind(query.user_id)
    .bind(query.organization_id)
    .bind(query.thread_id)
    .bind(query.kind)
    .bind(query.before_id)
    .bind(query.from)
    .bind(query.to)
    .bind(limit)
    .fetch_all(tx.connection())
    .await
    .map_err(|_| ApiError::database())?;
    Ok(json!({"events": events}))
}

async fn verify_audit(State(runtime): State<DeskRuntime>, headers: HeaderMap) -> Response {
    let result = authenticated(
        &runtime,
        &headers,
        "GET",
        ADMIN_AUDIT_VERIFY,
        Gate::Admin,
        |tx| Box::pin(verify_audit_in(tx)),
    )
    .await;
    respond(result)
}

async fn verify_audit_in(tx: &mut AuthenticatedTransaction<'_>) -> Result<Value, ApiError> {
    let report = audit::verify_chain(tx.connection())
        .await
        .map_err(|_| audit_unavailable())?;
    Ok(json!({
        "checked": report.checked,
        "first_broken_id": report.first_broken_id,
        "valid": report.first_broken_id.is_none(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_limits_are_bounded() {
        assert_eq!(page_limit(None).unwrap(), DEFAULT_PAGE);
        assert_eq!(page_limit(Some(200)).unwrap(), 200);
        assert!(page_limit(Some(0)).is_err());
        assert!(page_limit(Some(201)).is_err());
    }

    #[test]
    fn audit_queries_refuse_unknown_kinds_and_reversed_ranges() {
        let known = AuditQuery {
            kind: Some("proposal_confirmed".to_owned()),
            ..Default::default()
        };
        assert!(known.check().is_ok());
        let unknown = AuditQuery {
            kind: Some("unknown".to_owned()),
            ..Default::default()
        };
        assert!(unknown.check().is_err());
        let now = Utc::now();
        let reversed = AuditQuery {
            from: Some(now),
            to: Some(now - chrono::Duration::seconds(1)),
            ..Default::default()
        };
        assert!(reversed.check().is_err());
    }

    #[tokio::test]
    async fn bodies_must_be_json_objects_of_the_schema() {
        let request = Request::builder()
            .header("content-type", "application/json")
            .body(axum::body::Body::from(r#"{"title":"Morning"}"#))
            .unwrap();
        let parsed: ThreadBody = body(request).await.unwrap();
        assert_eq!(parsed.title.as_deref(), Some("Morning"));
        let plain = Request::builder()
            .header("content-type", "text/plain")
            .body(axum::body::Body::from("{}"))
            .unwrap();
        assert!(body::<ThreadBody>(plain).await.is_err());
        let unknown = Request::builder()
            .header("content-type", "application/json")
            .body(axum::body::Body::from(r#"{"other":1}"#))
            .unwrap();
        assert!(body::<ThreadBody>(unknown).await.is_err());
    }

    #[test]
    fn thread_creation_accepts_an_omitted_id_or_a_client_uuid_v4() {
        let legacy: ThreadBody = serde_json::from_value(json!({})).unwrap();
        assert_eq!(legacy.client_thread_id, None);
        assert!(!legacy.only_if_empty);
        let id = Uuid::new_v4();
        let keyed: ThreadBody = serde_json::from_value(json!({
            "title": "Morning", "client_thread_id": id, "only_if_empty": true,
        }))
        .unwrap();
        assert!(keyed.only_if_empty);
        assert_eq!(keyed.client_thread_id, Some(id));
        assert_eq!(keyed.title.as_deref(), Some("Morning"));
    }

    #[test]
    fn invalid_thread_ids_never_fall_back_to_unkeyed_creation() {
        for guard in [Value::Null, json!(false), json!(1), json!("true")] {
            let request = json!({"client_thread_id": Uuid::new_v4(), "only_if_empty": guard});
            assert!(serde_json::from_value::<ThreadBody>(request).is_err());
        }
        for id in [
            Value::Null,
            json!("not-a-uuid"),
            json!(Uuid::nil()),
            json!("11111111-2222-4333-0444-555555555555"),
            json!(feed_thread_id(Uuid::new_v4(), Uuid::new_v4())),
        ] {
            let parsed = serde_json::from_value::<ThreadBody>(json!({"client_thread_id": id}));
            assert!(parsed.is_err(), "{id}");
        }
    }
}
