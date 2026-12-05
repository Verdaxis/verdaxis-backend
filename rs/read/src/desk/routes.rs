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
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{delete, get, post},
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use sqlx::PgConnection;
use uuid::Uuid;

use super::artifacts::{ExecutedVia, ProposalStatus};
use super::audit::{self, ActorMode, AuditEvent, AuditKind};
use super::confirm::{self, ConfirmRequest};
use super::feed::{FeedMessage, FeedScope};
use super::orchestrator::{self, DeskRuntime, TurnBody};
use super::profile::{self, ControlUpdate, ProfileUpdate, SupplyProfile, SupplyProfileInput};
use super::tools::proposals;
use super::webauthn::{
    StepUp, StepUpPurpose, WebAuthnAssertion, WebAuthnSettings, require_step_up,
};
use super::{DeskActor, audit_unavailable, invalid_request, is_bounded_text, not_found, refusal};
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
/// ASCII `DESKCTRL`: serializes control changes, also for absent rows.
const CONTROL_LOCK: i64 = i64::from_be_bytes(*b"DESKCTRL");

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
    let switches = CapabilitySwitches {
        enabled: runtime.app.config.phase2.desk.enabled,
        // True only while the voice socket is mounted.
        voice_enabled: runtime.voice.is_some(),
        proactive_switch: runtime.app.config.phase2.desk.proactive_enabled,
        vapid_public_key: runtime
            .app
            .desk_push
            .as_ref()
            .map(|push| push.public_key().to_owned()),
    };
    let result = authenticated(
        &runtime,
        &headers,
        "GET",
        CAPABILITIES,
        Gate::Trader,
        move |tx| Box::pin(capabilities_in(tx, switches)),
    )
    .await;
    respond(result)
}

/// The process settings that the capabilities answer reports.
struct CapabilitySwitches {
    enabled: bool,
    voice_enabled: bool,
    proactive_switch: bool,
    vapid_public_key: Option<String>,
}

async fn capabilities_in(
    tx: &mut AuthenticatedTransaction<'_>,
    switches: CapabilitySwitches,
) -> Result<Value, ApiError> {
    let actor = desk_actor(tx)?;
    let pause_reason =
        profile::pause_reason(tx.connection(), actor.user_id, actor.organization_id).await?;
    let (has_passkey, has_push): (bool, bool) = sqlx::query_as(
        "SELECT EXISTS (SELECT 1 FROM public.desk_webauthn_credentials \
         WHERE user_id = $1 AND revoked_at IS NULL), \
         EXISTS (SELECT 1 FROM public.desk_push_subscriptions \
         WHERE user_id = $1 AND revoked_at IS NULL)",
    )
    .bind(actor.user_id)
    .fetch_one(tx.connection())
    .await
    .map_err(|_| ApiError::database())?;
    let paused = pause_reason.is_some();
    let proactive_enabled = switches.enabled && switches.proactive_switch && !paused;
    Ok(json!({
        "enabled": switches.enabled,
        "voice_enabled": switches.voice_enabled,
        "proactive_enabled": proactive_enabled,
        "paused": paused,
        "pause_reason": pause_reason,
        "role": actor.role.as_str(),
        "organization_id": actor.organization_id,
        "has_passkey": has_passkey,
        "has_push": has_push,
        "vapid_public_key": switches.vapid_public_key,
    }))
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
    let result = authenticated(
        &runtime,
        &headers,
        "PUT",
        PROFILE,
        Gate::ActiveTrader,
        move |tx| Box::pin(update_profile_in(tx, parsed, policy)),
    )
    .await;
    respond(result)
}

async fn update_profile_in(
    tx: &mut AuthenticatedTransaction<'_>,
    parsed: Result<ProfileUpdate, ApiError>,
    policy: Arc<MarketPolicy>,
) -> Result<Value, ApiError> {
    let actor = desk_actor(tx)?;
    let update = parsed?;
    update.validate(&policy)?;
    let stored = profile::update_profile(tx.connection(), &actor, &update).await?;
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

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct ThreadBody {
    title: Option<String>,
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
    created(result)
}

async fn create_thread_in(
    tx: &mut AuthenticatedTransaction<'_>,
    parsed: Result<ThreadBody, ApiError>,
) -> Result<Value, ApiError> {
    let actor = desk_actor(tx)?;
    let thread = parsed?;
    let title = match &thread.title {
        Some(title) if is_bounded_text(title, 120) => title.trim().to_owned(),
        Some(_) => return Err(invalid_request("A thread title has 1 to 120 characters.")),
        None => "Desk session".to_owned(),
    };
    let sql = format!(
        "INSERT INTO public.desk_threads AS t (id, user_id, organization_id, title) \
         VALUES ($1, $2, $3, $4) RETURNING {THREAD_JSON}"
    );
    sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(Uuid::new_v4())
        .bind(actor.user_id)
        .bind(actor.organization_id)
        .bind(title)
        .fetch_one(tx.connection())
        .await
        .map_err(|_| ApiError::database())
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
    let sql = format!(
        "SELECT {THREAD_JSON} FROM public.desk_threads t \
         WHERE t.user_id = $1 AND t.organization_id = $2 \
         ORDER BY t.updated_at DESC, t.id DESC LIMIT $3"
    );
    let threads: Vec<Value> = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(actor.user_id)
        .bind(actor.organization_id)
        .bind(limit)
        .fetch_all(tx.connection())
        .await
        .map_err(|_| ApiError::database())?;
    Ok(json!({"threads": threads}))
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct EventsQuery {
    after_seq: Option<i32>,
    limit: Option<i64>,
}

async fn thread_events(
    State(runtime): State<DeskRuntime>,
    Path(thread_id): Path<Uuid>,
    query: QueryResult<EventsQuery>,
    headers: HeaderMap,
) -> Response {
    let query = query_value(query);
    let result = authenticated(
        &runtime,
        &headers,
        "GET",
        THREAD_EVENTS,
        Gate::ActiveTrader,
        move |tx| Box::pin(thread_events_in(tx, thread_id, query)),
    )
    .await;
    respond(result)
}

/// One event as the feed reads it. Events are append-only, so two values are
/// projected when the feed reads them, and the stored rows stay as written:
///
/// * an `assistant_turn` stores its answer as `content.reply`; the feed also
///   gets it as `content.text`, which the client shows for every event;
/// * a `user_voice` event stores the words heard when its turn claimed its
///   attempt, which may be only the start of a phrase. Its answer stores the
///   final transcript as `heard`, and the feed gets that as `content.text`.
///
/// The final transcript comes from the `final_speech` set of
/// [`FEED_PAGE_CTE`], so it is found also when the answer is on a later page.
const FEED_EVENT_JSON: &str = "jsonb_build_object('id', e.id, 'thread_id', e.thread_id, \
     'seq', e.seq, 'kind', e.kind, 'mode', e.mode, 'client_turn_id', e.client_turn_id, \
     'content', CASE \
         WHEN e.kind = 'assistant_turn' AND jsonb_typeof(e.content->'reply') = 'string' \
             THEN e.content || jsonb_build_object('text', e.content->'reply') \
         WHEN e.kind = 'user_voice' AND final_speech.heard IS NOT NULL \
             THEN e.content || jsonb_build_object('text', final_speech.heard) \
         ELSE e.content END, \
     'artifacts', e.artifacts, 'model_id', e.model_id, 'created_at', e.created_at)";

/// One page of a thread's feed: the events of user `$2` in thread `$1`
/// after `seq` `$3`, at most `$4`, as `page`, and the final transcripts of
/// the page's `user_voice` events as `final_speech`. A final transcript is
/// the non-blank `heard` of the newest answer of the same thread and user
/// that replies to the event. The transcripts of the whole page come from
/// one set-based lookup: an answer comes after its user event, so one range
/// scan of the thread's events after the page's first voice event, on the
/// `(thread_id, seq)` index, finds them all, instead of one lookup for each
/// voice event.
const FEED_PAGE_CTE: &str = "WITH page AS ( \
         SELECT e.* FROM public.desk_events e \
         WHERE e.thread_id = $1 AND e.user_id = $2 AND e.seq > $3 ORDER BY e.seq LIMIT $4), \
     voice AS (SELECT id::text AS id, seq FROM page WHERE kind = 'user_voice'), \
     final_speech AS ( \
         SELECT DISTINCT ON (a.content->>'reply_to') \
             a.content->>'reply_to' AS reply_to, a.content->>'heard' AS heard \
         FROM public.desk_events a \
         WHERE a.thread_id = $1 AND a.user_id = $2 AND a.kind = 'assistant_turn' \
             AND a.seq > (SELECT min(seq) FROM voice) \
             AND a.content->>'reply_to' IN (SELECT id FROM voice) \
             AND btrim(coalesce(a.content->>'heard', '')) <> '' \
         ORDER BY a.content->>'reply_to', a.seq DESC)";

async fn thread_events_in(
    tx: &mut AuthenticatedTransaction<'_>,
    thread_id: Uuid,
    query: Result<EventsQuery, ApiError>,
) -> Result<Value, ApiError> {
    let actor = desk_actor(tx)?;
    let query = query?;
    let limit = page_limit(query.limit)?;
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
    let events_sql = format!(
        "{FEED_PAGE_CTE} SELECT {FEED_EVENT_JSON} FROM page e \
         LEFT JOIN final_speech ON final_speech.reply_to = e.id::text ORDER BY e.seq"
    );
    let events: Vec<Value> = sqlx::query_scalar(sqlx::AssertSqlSafe(events_sql))
        .bind(thread_id)
        .bind(actor.user_id)
        .bind(query.after_seq.unwrap_or(0))
        .bind(limit)
        .fetch_all(tx.connection())
        .await
        .map_err(|_| ApiError::database())?;
    Ok(json!({"thread": thread, "events": events}))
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
    let items: Vec<Value> = stored
        .iter()
        .map(proposals::StoredProposal::to_json)
        .collect();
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
    let found = authenticated(
        &runtime,
        &headers,
        "GET",
        PROPOSAL,
        Gate::ActiveTrader,
        move |tx| Box::pin(read_proposal_in(tx, proposal_id)),
    )
    .await;
    let proposal = match found {
        Ok(proposal) => proposal,
        Err(response) => return response,
    };
    let terms = &proposal.terms;
    let market = proposals::market_check_at(
        &runtime.app,
        &terms.market_product,
        &terms.delivery_point,
        &terms.availability_window,
        Utc::now(),
    )
    .await;
    respond(Ok(
        json!({"proposal": proposal.to_json_with_market(market)}),
    ))
}

async fn read_proposal_in(
    tx: &mut AuthenticatedTransaction<'_>,
    proposal_id: Uuid,
) -> Result<proposals::StoredProposal, ApiError> {
    let actor = desk_actor(tx)?;
    proposals::owned_proposal(tx.connection(), &actor, proposal_id)
        .await?
        .ok_or_else(|| not_found("PROPOSAL_NOT_FOUND", "The proposal was not found."))
}

/// The body of a confirm or a confirm-all: the passkey assertion, which a
/// user with an active passkey must send.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct ConfirmBody {
    #[serde(default)]
    webauthn_assertion: Option<WebAuthnAssertion>,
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

/// Tell the actor's other open feeds in the actor's organization that a
/// proposal changed.
fn publish_proposal(runtime: &DeskRuntime, actor: &DeskActor, result: &Value) {
    if result["proposal"].is_object() {
        let proposal = result["proposal"].clone();
        runtime.app.desk_feed.publish(
            FeedScope::of(actor),
            FeedMessage::ProposalUpdated { proposal },
        );
    }
}

async fn confirm_proposal(
    State(runtime): State<DeskRuntime>,
    peer: Peer,
    Path(proposal_id): Path<Uuid>,
    request: Request,
) -> Response {
    let headers = request.headers().clone();
    let body = match optional_body::<ConfirmBody>(request).await {
        Ok(body) => body,
        Err(error) => return api_response(error),
    };
    let step_up = ClickStepUp {
        purpose: StepUpPurpose::ConfirmProposal,
        target_id: proposal_id.to_string(),
        assertion: body.webauthn_assertion,
    };
    let admitted = admit_click(&runtime, &headers, peer_ip(peer), PROPOSAL_CONFIRM, step_up);
    let request = match admitted.await {
        Ok(request) => request,
        Err(response) => return response,
    };
    let actor = request.actor;
    let result = confirm::confirm_proposal(&runtime.app, request, proposal_id).await;
    if let Ok(confirmed) = &result {
        publish_proposal(&runtime, &actor, confirmed);
    }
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
        publish_proposal(&runtime, &actor, discarded);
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
}
