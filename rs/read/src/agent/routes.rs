//! Signed-in buyer conversations and administrator evidence/control boundaries.
use std::{future::Future, pin::Pin, sync::Arc};

use axum::{
    Router,
    body::to_bytes,
    extract::{Path, Query, Request, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use sqlx::{Connection, PgConnection};
use uuid::Uuid;

use super::{
    audit::{self, AuditActor, AuditEvent, AuditKind},
    confirm,
    draft_lock::{self, DraftAction},
    draft_user_limit,
    tools::ToolContext,
    turn::{
        self, AdmissionLimits, ModelClient, NOT_REPLACED, TurnDeps, TurnError, TurnLimits,
        UntrustedBlock,
    },
    voice::{self, VoiceTokenIssuer},
    voice_call::{self, ToolCallBody, TurnBody},
};
use crate::{
    ApiError, ApiErrorKind, AppState,
    auth::{
        AuthenticatedError, AuthenticatedRequest, AuthenticatedTransaction, CurrentActor,
        VerifiedAccess, abilities::is_agent_role, request::RequestError, run_authenticated,
        verify_authorization,
    },
    business::membership::require_admin,
};

const CONVERSATIONS: &str = "/api/agent/conversations";
const CONVERSATION: &str = "/api/agent/conversations/{conversation_id}";
const MESSAGES: &str = "/api/agent/conversations/{conversation_id}/messages";
const DRAFT: &str = "/api/agent/drafts/{draft_id}";
const DISCARD: &str = "/api/agent/drafts/{draft_id}/discard";
pub(super) const CONFIRM: &str = "/api/agent/drafts/{draft_id}/confirm";
const AUDIT: &str = "/api/auth/admin/agent/audit";
const VERIFY: &str = "/api/auth/admin/agent/audit/verify";
const CONTROLS: &str = "/api/auth/admin/agent/controls";
// A supplementary Unicode scalar can use a twelve-byte JSON surrogate pair.
// Allow all 64,180 permitted scalars plus the small field-name envelope.
const BODY_BYTES: usize = 800 * 1024;

#[derive(Clone)]
pub struct RouteState {
    pub app: AppState,
    pub model_client: Arc<dyn ModelClient>,
    /// `None` while voice is off; the voice routes are then not mounted.
    pub voice_issuer: Option<Arc<dyn VoiceTokenIssuer>>,
}

pub fn user_routes(state: RouteState) -> Router {
    let voice_mounted = state.voice_issuer.is_some();
    let router = Router::new()
        .route(
            CONVERSATIONS,
            get(list_conversations).post(create_conversation),
        )
        .route(DRAFT, get(read_draft))
        .route(DISCARD, post(discard_draft))
        .route(CONFIRM, post(confirm_draft))
        .route(CONVERSATION, get(history))
        .route(MESSAGES, post(send_message));
    let router = if voice_mounted {
        router
            .route(voice::TRANSCRIPTION_TOKENS, post(transcription_token))
            .route(voice::VOICE_SESSIONS, post(voice_session))
            .route(voice::VOICE_TOOL_CALLS, post(voice_tool_call))
            .route(voice::VOICE_TURNS, post(voice_turn))
    } else {
        router
    };
    router.with_state(state)
}

/// The runtime applies its shared administrator quota to this subrouter.
pub fn admin_routes(state: RouteState) -> Router {
    Router::new()
        .route(AUDIT, get(list_audit))
        .route(VERIFY, get(verify_audit))
        .route(CONTROLS, get(list_controls).put(set_control))
        .with_state(state)
}

pub(super) fn refusal(status: StatusCode, code: &str, message: &str) -> ApiError {
    ApiError {
        kind: ApiErrorKind::Expected,
        status,
        detail: json!({"code":code,"message":message}),
        retry_after: None,
    }
}
pub(super) fn invalid() -> ApiError {
    refusal(
        StatusCode::UNPROCESSABLE_ENTITY,
        "INVALID_AGENT_REQUEST",
        "The assistant request is invalid.",
    )
}
fn missing() -> ApiError {
    refusal(
        StatusCode::NOT_FOUND,
        "CONVERSATION_NOT_FOUND",
        "The conversation was not found.",
    )
}
pub(super) fn turn_error(error: TurnError) -> ApiError {
    let (status, code) = match &error {
        TurnError::Busy => (StatusCode::SERVICE_UNAVAILABLE, "AGENT_BUSY"),
        TurnError::RateLimited => (StatusCode::TOO_MANY_REQUESTS, "AGENT_RATE_LIMITED"),
        TurnError::DailyBudgetExceeded => {
            (StatusCode::TOO_MANY_REQUESTS, "AGENT_DAILY_BUDGET_EXCEEDED")
        }
        TurnError::Paused(_) => (StatusCode::LOCKED, "AGENT_PAUSED"),
        TurnError::ContextUnavailable => return missing(),
        _ => (StatusCode::SERVICE_UNAVAILABLE, "AGENT_UNAVAILABLE"),
    };
    let mut result = refusal(status, code, &error.to_string());
    if let TurnError::Paused(reason) = &error {
        result.detail["reason"] = json!(reason);
    }
    if error == TurnError::Busy {
        result.retry_after = Some(5);
    }
    result
}
pub(super) fn api_response(error: ApiError) -> Response {
    if error.status == StatusCode::LOCKED {
        return (
            error.status,
            axum::Json(
                json!({"detail":"The assistant is paused.","reason":error.detail["reason"]}),
            ),
        )
            .into_response();
    }
    if error.detail["code"] == "AGENT_DAILY_BUDGET_EXCEEDED" {
        return (
            error.status,
            axum::Json(json!({"detail":"Daily assistant limit reached."})),
        )
            .into_response();
    }
    if matches!(
        error.kind,
        ApiErrorKind::Database | ApiErrorKind::Unexpected
    ) {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            axum::Json(json!({"detail":"The assistant is unavailable."})),
        )
            .into_response();
    }
    error.into_response()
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

/// Check the bearer token. The account is checked later, in the transaction.
/// The refusal is boxed because a `Response` is large.
fn verify_access(state: &RouteState, headers: &HeaderMap) -> Result<VerifiedAccess, Box<Response>> {
    let Some(settings) = state.app.phase2.as_ref() else {
        let refused = refusal(
            StatusCode::SERVICE_UNAVAILABLE,
            "AGENT_UNAVAILABLE",
            "The assistant is unavailable.",
        );
        return Err(Box::new(refused.into_response()));
    };
    verify_authorization(
        headers
            .get("authorization")
            .and_then(|value| value.to_str().ok()),
        &settings.verification,
        Utc::now(),
    )
    .map_err(|error| Box::new(RequestError::Authentication(error).into_response()))
}

async fn authenticated<T: Send + 'static>(
    state: &RouteState,
    headers: &HeaderMap,
    method: &str,
    path: &str,
    admin: bool,
    work: impl for<'a> FnOnce(
        &'a mut AuthenticatedTransaction<'_>,
    ) -> Pin<Box<dyn Future<Output = Result<T, ApiError>> + Send + 'a>>
    + Send
    + 'static,
) -> Result<T, Response> {
    let access = verify_access(state, headers).map_err(|refused| *refused)?;
    authenticated_as(state, access, method, path, admin, work).await
}

/// Run `work` in one READ WRITE transaction for the account of `access`,
/// after the role check (administrator, or buyer or supplier) and the release switch.
pub(super) async fn authenticated_as<T: Send + 'static>(
    state: &RouteState,
    access: VerifiedAccess,
    method: &str,
    path: &str,
    admin: bool,
    work: impl for<'a> FnOnce(
        &'a mut AuthenticatedTransaction<'_>,
    ) -> Pin<Box<dyn Future<Output = Result<T, ApiError>> + Send + 'a>>
    + Send
    + 'static,
) -> Result<T, Response> {
    let enabled = state.app.config.phase2.agent.enabled;
    run_authenticated(
        &state.app,
        access,
        AuthenticatedRequest::new(method, path, false),
        move |tx| {
            Box::pin(async move {
                if admin {
                    require_admin(tx.actor())?;
                } else {
                    if !is_agent_role(tx.actor().role.as_deref()) {
                        return Err(refusal(
                            StatusCode::FORBIDDEN,
                            "TRADER_REQUIRED",
                            "Buyer or supplier access is required.",
                        ));
                    }
                    if !enabled {
                        return Err(refusal(
                            StatusCode::SERVICE_UNAVAILABLE,
                            "AGENT_DISABLED",
                            "The assistant is disabled.",
                        ));
                    }
                }
                work(tx).await
            })
        },
    )
    .await
    .map_err(auth_failure)
}
fn response(result: Result<Value, Response>) -> Response {
    match result {
        Ok(value) => axum::Json(value).into_response(),
        Err(error) => error,
    }
}
async fn body<T: DeserializeOwned>(request: Request) -> Result<T, ApiError> {
    if !request
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| {
            v.split(';')
                .next()
                .is_some_and(|v| v.trim().eq_ignore_ascii_case("application/json"))
        })
    {
        return Err(invalid());
    }
    let bytes = to_bytes(request.into_body(), BODY_BYTES)
        .await
        .map_err(|_| invalid())?;
    serde_json::from_slice(&bytes).map_err(|_| invalid())
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EmptyBody {}

pub(super) async fn ensure_available(
    conn: &mut PgConnection,
    actor: &CurrentActor,
) -> Result<(), ApiError> {
    if let Some(reason) = turn::paused_reason(conn, actor.id, actor.organization_id)
        .await
        .map_err(turn_error)?
    {
        return Err(turn_error(TurnError::Paused(reason)));
    }
    Ok(())
}
async fn owned_conversation(
    conn: &mut PgConnection,
    actor: &CurrentActor,
    id: Uuid,
) -> Result<Value, ApiError> {
    sqlx::query_scalar("SELECT jsonb_build_object('id',id,'status',status,'created_at',created_at,'updated_at',updated_at) FROM public.agent_conversations WHERE id=$1 AND user_id=$2 AND organization_id IS NOT DISTINCT FROM $3")
        .bind(id).bind(actor.id).bind(actor.organization_id).fetch_optional(conn).await.map_err(|_| ApiError::database())?.ok_or_else(missing)
}
/// The buyer's own open conversation, else 404 `CONVERSATION_NOT_FOUND`.
pub(super) async fn open_conversation(
    conn: &mut PgConnection,
    actor: &CurrentActor,
    id: Uuid,
) -> Result<(), ApiError> {
    let conversation = owned_conversation(conn, actor, id).await?;
    if conversation["status"] != "open" {
        return Err(missing());
    }
    Ok(())
}

async fn create_conversation(State(state): State<RouteState>, request: Request) -> Response {
    let headers = request.headers().clone();
    let parsed = body::<EmptyBody>(request).await;
    let result = authenticated(&state, &headers, "POST", CONVERSATIONS, false, move |tx| Box::pin(async move {
        parsed?;
        let actor = tx.actor().clone();
        ensure_available(tx.connection(), &actor).await?;
        let id = Uuid::new_v4();
        sqlx::query("INSERT INTO public.agent_conversations(id,user_id,organization_id) VALUES($1,$2,$3)")
            .bind(id).bind(actor.id).bind(actor.organization_id).execute(tx.connection()).await.map_err(|_| ApiError::database())?;
        owned_conversation(tx.connection(), &actor, id).await
    })).await;
    match result {
        Ok(value) => (StatusCode::CREATED, axum::Json(value)).into_response(),
        Err(error) => error,
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListQuery {
    limit: Option<u16>,
}

async fn list_conversations(
    State(state): State<RouteState>,
    query: Result<Query<ListQuery>, axum::extract::rejection::QueryRejection>,
    headers: HeaderMap,
) -> Response {
    response(authenticated(&state,&headers,"GET",CONVERSATIONS,false,move |tx| Box::pin(async move {
        let actor = tx.actor().clone();
        ensure_available(tx.connection(), &actor).await?;
        let Query(query) = query.map_err(|_| invalid())?;
        let limit = query.limit.unwrap_or(20);
        if !(1..=50).contains(&limit) { return Err(invalid()); }
        let conversations: Vec<Value> = sqlx::query_scalar("SELECT jsonb_build_object('id',id,'status',status,'created_at',created_at,'updated_at',updated_at) FROM public.agent_conversations WHERE user_id=$1 AND organization_id IS NOT DISTINCT FROM $2 ORDER BY updated_at DESC,id DESC LIMIT $3")
            .bind(actor.id).bind(actor.organization_id).bind(i64::from(limit)).fetch_all(tx.connection()).await.map_err(|_| ApiError::database())?;
        Ok(json!({"conversations":conversations}))
    })).await)
}

/// The status of a draft `d`: a draft past its expiry is `expired`.
pub(super) const DRAFT_STATUS: &str =
    "CASE WHEN d.status='draft' AND d.expires_at<=now() THEN 'expired' ELSE d.status END";
/// `$3` is the actor's organization. The key is `confirm::order_key`. The
/// draft's user must own and have created the order, as the confirm's replay
/// requires: another member can use the same key on the public order route.
const DRAFT_ORDER_ID: &str = "(SELECT o.id FROM public.orderbook_orders o \
    WHERE o.idempotency_operation='order.create' AND o.idempotency_key='agent-draft-'||d.id \
    AND o.organization_id=$3 AND o.owner_user_id=d.user_id \
    AND o.created_by_actor_user_id=d.user_id)";

/// The owner filter of the draft queries: `$1` is the draft, `$2` the user
/// and `$3` the user's organization.
const OWNED_DRAFT: &str = "FROM public.order_drafts d \
    JOIN public.agent_conversations c ON c.id=d.conversation_id \
    WHERE d.id=$1 AND d.user_id=$2 AND c.user_id=$2 AND c.organization_id IS NOT DISTINCT FROM $3";

/// The draft's `order_id` is the order that the confirm route placed with the
/// draft's idempotency key, or null. The draft's user owns and created the order.
///
/// With `lock`, the draft row is locked first, in a statement of its own. A
/// statement that waited for a row lock sees the new row, but its other
/// tables (the order) as they were when it started. The read that follows is
/// a new statement, so it also sees the order that the lock holder committed.
pub(super) async fn owned_draft(
    conn: &mut PgConnection,
    actor: &CurrentActor,
    id: Uuid,
    lock: bool,
) -> Result<Value, ApiError> {
    if lock {
        lock_owned_draft(conn, actor, id).await?;
    }
    let sql = format!(
        "SELECT jsonb_build_object('id',d.id,'conversation_id',d.conversation_id,'side',d.side,\
        'market_product',d.market_product,'delivery_point',d.delivery_point,\
        'availability_window',d.availability_window,'quantity_mt',d.quantity_mt::text,\
        'limit_price_usd',d.limit_price_usd::text,'expires_at',d.expires_at,'status',{DRAFT_STATUS},\
        'terms_digest',d.terms_digest,'source_text',d.source_text,'created_at',d.created_at,\
        'updated_at',d.updated_at,'order_id',{DRAFT_ORDER_ID}) {OWNED_DRAFT}"
    );
    sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(actor.id)
        .bind(actor.organization_id)
        .fetch_optional(conn)
        .await
        .map_err(|_| ApiError::database())?
        .ok_or_else(draft_not_found)
}

/// Lock the row of the user's draft. A lock timeout gives `DRAFT_BUSY`.
async fn lock_owned_draft(
    conn: &mut PgConnection,
    actor: &CurrentActor,
    id: Uuid,
) -> Result<(), ApiError> {
    let sql = format!("SELECT d.id {OWNED_DRAFT} FOR UPDATE OF d");
    let locked: Option<Uuid> = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(actor.id)
        .bind(actor.organization_id)
        .fetch_optional(conn)
        .await
        .map_err(draft_query_error)?;
    locked.map(|_| ()).ok_or_else(draft_not_found)
}

fn draft_not_found() -> ApiError {
    refusal(
        StatusCode::NOT_FOUND,
        "DRAFT_NOT_FOUND",
        "The draft was not found.",
    )
}

/// Only the locking draft query waits for a lock.
fn draft_query_error(error: sqlx::Error) -> ApiError {
    if draft_lock::is_lock_timeout(&error) {
        return draft_lock::draft_busy();
    }
    ApiError::database()
}

/// Authenticate the buyer and read the draft without a lock. A draft of
/// another user gives 404 here, before the request takes a slot or a lock.
/// The transaction ends before the caller takes the draft row lock.
pub(super) async fn read_owned_draft(
    state: &RouteState,
    access: VerifiedAccess,
    path: &str,
    id: Uuid,
) -> Result<(CurrentActor, Value), Response> {
    authenticated_as(state, access, "POST", path, false, move |tx| {
        Box::pin(async move {
            let actor = tx.actor().clone();
            let draft = owned_draft(tx.connection(), &actor, id, false).await?;
            Ok((actor, draft))
        })
    })
    .await
}

async fn read_draft(
    State(state): State<RouteState>,
    Path(id): Path<Uuid>,
    headers: HeaderMap,
) -> Response {
    response(
        authenticated(&state, &headers, "GET", DRAFT, false, move |tx| {
            Box::pin(async move {
                let actor = tx.actor().clone();
                ensure_available(tx.connection(), &actor).await?;
                owned_draft(tx.connection(), &actor, id, false).await
            })
        })
        .await,
    )
}

/// The discard waits for the user's turn and for the draft row lock, so it
/// waits for a running confirm of the same draft and then sees the draft
/// `confirmed`.
async fn discard_draft(
    State(state): State<RouteState>,
    Path(id): Path<Uuid>,
    headers: HeaderMap,
) -> Response {
    let access = match verify_access(&state, &headers) {
        Ok(access) => access,
        Err(refused) => return *refused,
    };
    let (actor, _) = match read_owned_draft(&state, access, DISCARD, id).await {
        Ok(owned) => owned,
        Err(refused) => return refused,
    };
    // Given back when the discard ends.
    let mut user_place =
        match draft_user_limit::take_place(&state.app.agent_draft_actions, actor.id) {
            Ok(place) => place,
            Err(refused) => return api_response(refused),
        };
    // One draft action of the user at a time, so one user holds at most one draft slot.
    if let Err(busy) = user_place.wait_for_turn().await {
        return api_response(busy);
    }
    response(
        discard_locked(&state.app, &actor, id)
            .await
            .map_err(api_response),
    )
}

/// Mark the draft `rejected` and append one audit event, under the row lock.
///
/// An open draft with an order under its key is refused: a confirm placed the
/// order and stopped before it marked the draft. The order is live, so the
/// draft must not read as discarded. The next confirm marks it `confirmed`.
async fn discard_locked(app: &AppState, actor: &CurrentActor, id: Uuid) -> Result<Value, ApiError> {
    let reservation = draft_lock::reserve(app, DraftAction::Discard).await?;
    let mut locked = draft_lock::begin(reservation).await?;
    ensure_available(&mut locked.tx, actor).await?;
    let draft = owned_draft(&mut locked.tx, actor, id, true).await?;
    match draft["status"].as_str() {
        Some("rejected") => {
            locked.commit().await?;
            return Ok(draft);
        }
        Some("draft") => (),
        _ => {
            return Err(refusal(
                StatusCode::CONFLICT,
                "DRAFT_NOT_OPEN",
                "The draft is not open.",
            ));
        }
    }
    if draft["order_id"].is_string() {
        return Err(refusal(
            StatusCode::CONFLICT,
            "DRAFT_HAS_ORDER",
            "An order was placed for this draft. Confirm the draft to record it.",
        ));
    }
    let conversation_id = serde_json::from_value(draft["conversation_id"].clone())
        .map_err(|_| ApiError::database())?;
    sqlx::query("UPDATE public.order_drafts SET status='rejected',updated_at=now() WHERE id=$1 AND status='draft'")
        .bind(id)
        .execute(&mut *locked.tx)
        .await
        .map_err(|_| ApiError::database())?;
    let event = AuditEvent {
        kind: AuditKind::DraftDiscarded,
        actor: AuditActor {
            user_id: Some(actor.id),
            organization_id: actor.organization_id,
            conversation_id: Some(conversation_id),
        },
        payload: json!({"draft_id":id,"terms_digest":draft["terms_digest"]}),
    };
    audit::append_in(&mut locked.tx, event).await.map_err(|_| {
        refusal(
            StatusCode::SERVICE_UNAVAILABLE,
            "AGENT_AUDIT_UNAVAILABLE",
            "The assistant evidence could not be saved.",
        )
    })?;
    let result = owned_draft(&mut locked.tx, actor, id, false).await?;
    locked.commit().await?;
    Ok(result)
}

/// The logic is in `confirm`; this handler reads the request metadata only.
async fn confirm_draft(
    State(state): State<RouteState>,
    peer: Option<axum::Extension<axum::extract::ConnectInfo<std::net::SocketAddr>>>,
    Path(id): Path<Uuid>,
    headers: HeaderMap,
) -> Response {
    let now = Utc::now();
    let access = match verify_access(&state, &headers) {
        Ok(access) => access,
        Err(refused) => return *refused,
    };
    let peer_ip = peer.map(|peer| peer.0.0.ip());
    let audit = match confirm::audit_context(peer_ip, &headers) {
        Ok(audit) => audit,
        Err(error) => return api_response(error),
    };
    response(confirm::confirm_draft(&state, access, id, audit, now).await)
}

/// The logic is in `voice`; the request has no body.
async fn transcription_token(State(state): State<RouteState>, headers: HeaderMap) -> Response {
    let access = match verify_access(&state, &headers) {
        Ok(access) => access,
        Err(refused) => return *refused,
    };
    response(voice::issue_transcription_token(&state, access).await)
}

/// The logic is in `voice`; the request has no body.
async fn voice_session(
    State(state): State<RouteState>,
    Path(id): Path<Uuid>,
    headers: HeaderMap,
) -> Response {
    let access = match verify_access(&state, &headers) {
        Ok(access) => access,
        Err(refused) => return *refused,
    };
    response(voice::start_call_session(&state, access, id).await)
}

/// The logic is in `voice_call`; the body is checked after the account.
async fn voice_tool_call(
    State(state): State<RouteState>,
    Path(id): Path<Uuid>,
    request: Request,
) -> Response {
    let access = match verify_access(&state, request.headers()) {
        Ok(access) => access,
        Err(refused) => return *refused,
    };
    let parsed = body::<ToolCallBody>(request).await;
    response(voice_call::run_tool_call(&state, access, id, parsed).await)
}

/// The logic is in `voice_call`; the body is checked after the account.
async fn voice_turn(
    State(state): State<RouteState>,
    Path(id): Path<Uuid>,
    request: Request,
) -> Response {
    let access = match verify_access(&state, request.headers()) {
        Ok(access) => access,
        Err(refused) => return *refused,
    };
    let parsed = body::<TurnBody>(request).await;
    response(voice_call::record_turn(&state, access, id, parsed).await)
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct HistoryQuery {
    limit: Option<u16>,
    before_seq: Option<i32>,
}
async fn history(
    State(state): State<RouteState>,
    Path(id): Path<Uuid>,
    query: Result<Query<HistoryQuery>, axum::extract::rejection::QueryRejection>,
    headers: HeaderMap,
) -> Response {
    response(
        authenticated(&state, &headers, "GET", CONVERSATION, false, move |tx| {
            Box::pin(async move {
                let actor = tx.actor().clone();
                let mut conversation = owned_conversation(tx.connection(), &actor, id).await?;
                ensure_available(tx.connection(), &actor).await?;
                let Query(query) = query.map_err(|_| invalid())?;
                let limit = query.limit.unwrap_or(100);
                if !(1..=200).contains(&limit) || query.before_seq.is_some_and(|value| value <= 0) {
                    return Err(invalid());
                }
                // Construct the public JSON in SQL. Never return stored content wholesale.
                let rows: Vec<Value> = sqlx::query_scalar(sqlx::AssertSqlSafe(history_rows_sql()))
                    .bind(id)
                    .bind(query.before_seq)
                    .bind(i64::from(limit))
                    .bind(actor.id)
                    .fetch_all(tx.connection())
                    .await
                    .map_err(|_| ApiError::database())?;
                let messages: Vec<Value> = rows.into_iter().rev().map(safe_message).collect();
                let drafts: Vec<Value> =
                    sqlx::query_scalar(sqlx::AssertSqlSafe(history_drafts_sql()))
                        .bind(id)
                        .bind(actor.id)
                        .bind(actor.organization_id)
                        .fetch_all(tx.connection())
                        .await
                        .map_err(|_| ApiError::database())?;
                conversation["messages"] = json!(messages);
                conversation["drafts"] = json!(drafts);
                Ok(conversation)
            })
        })
        .await,
    )
}

/// `call` for the rows of a voice call, `text` for every other row.
const MESSAGE_MODE: &str = "CASE WHEN content->>'mode'='call' THEN 'call' ELSE 'text' END";

/// `$1` is the conversation, `$2` the optional `before_seq`, `$3` the limit and
/// `$4` the user. A placeholder row of a call turn is hidden once replaced.
fn history_rows_sql() -> String {
    format!(
        "SELECT jsonb_build_object('seq',seq,'role',role,'created_at',created_at,\
        'mode',{MESSAGE_MODE},'content',CASE WHEN role='user' \
        THEN jsonb_build_object('text',content->'text') \
        ELSE jsonb_build_object('reply',content->'reply','citations',content->'citations',\
        'drafts',{HISTORY_DRAFT_REFS},'question',content->'question','assistant_seq',seq,\
        'stopped',content->'stopped') END) \
        FROM public.agent_messages m WHERE m.conversation_id=$1 \
        AND m.role IN ('user','assistant') AND {NOT_REPLACED} \
        AND ($2::integer IS NULL OR seq<$2) ORDER BY seq DESC LIMIT $3"
    )
}

/// The id and effective status of each draft that an assistant row names, in
/// its order. `$1` is the conversation and `$4` the user.
const HISTORY_DRAFT_REFS: &str = "(SELECT coalesce(jsonb_agg(jsonb_build_object('id',d.id,\
    'status',CASE WHEN d.status='draft' AND d.expires_at<=now() THEN 'expired' ELSE d.status END) \
    ORDER BY ref.pos),'[]'::jsonb) \
    FROM jsonb_array_elements(CASE WHEN jsonb_typeof(content->'drafts')='array' \
    THEN content->'drafts' ELSE '[]'::jsonb END) WITH ORDINALITY ref(item,pos) \
    JOIN public.order_drafts d ON d.conversation_id=$1 AND d.user_id=$4 \
    AND d.id::text=ref.item->>'id')";

/// `$1` is the conversation, `$2` the user and `$3` the user's organization.
fn history_drafts_sql() -> String {
    format!(
        "SELECT jsonb_build_object('id',d.id,'side',d.side,'market_product',d.market_product,\
        'delivery_point',d.delivery_point,'availability_window',d.availability_window,\
        'quantity_mt',d.quantity_mt::text,'limit_price_usd',d.limit_price_usd::text,\
        'expires_at',d.expires_at,'status',{DRAFT_STATUS},'created_at',d.created_at,\
        'updated_at',d.updated_at,'order_id',{DRAFT_ORDER_ID}) \
        FROM public.order_drafts d WHERE d.conversation_id=$1 AND d.user_id=$2 \
        ORDER BY d.created_at DESC,d.id DESC LIMIT 200"
    )
}

fn safe_message(mut message: Value) -> Value {
    if message["role"] == "assistant" {
        let source = &message["content"];
        let citations: Vec<Value> = source["citations"].as_array().into_iter().flatten().filter_map(|item| {
            Some(json!({"tool_call":item["tool_call"].as_u64()?,"field":item["field"].as_str()?}))
        }).collect();
        let drafts: Vec<Value> = source["drafts"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|item| {
                let id = item["id"].as_str()?.parse::<Uuid>().ok()?;
                Some(json!({"id":id,"status":item["status"].as_str()?}))
            })
            .collect();
        let question = source["question"]["question"].as_str().map(|text| {
            let options: Vec<&str> = source["question"]["options"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .filter(|value| (1..=80).contains(&value.chars().count()))
                .take(6)
                .collect();
            json!({"question":text,"options":options})
        });
        let stopped = source["stopped"].as_str().filter(|value| {
            matches!(
                *value,
                "tool_limit" | "contract_errors" | "timeout" | "model_failure"
            )
        });
        message["content"] = json!({"reply":source["reply"].as_str(),"citations":citations,"drafts":drafts,"question":question,"assistant_seq":message["seq"],"stopped":stopped});
    } else {
        message["content"] = json!({"text":message["content"]["text"].as_str()});
    }
    message
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MessageBody {
    text: String,
    #[serde(default)]
    untrusted: Vec<UntrustedBlock>,
}
impl MessageBody {
    fn validate(&self) -> Result<(), ApiError> {
        let valid = |text: &str, max: usize| {
            !text.trim().is_empty() && text.chars().count() <= max && !text.contains('\0')
        };
        if !valid(&self.text, 4_000) || self.untrusted.len() > 3 {
            return Err(invalid());
        }
        for block in &self.untrusted {
            if !valid(&block.label, 60) || !valid(&block.text, 20_000) {
                return Err(invalid());
            }
        }
        Ok(())
    }
}
async fn send_message(
    State(state): State<RouteState>,
    Path(id): Path<Uuid>,
    request: Request,
) -> Response {
    let headers = request.headers().clone();
    let parsed = body::<MessageBody>(request).await;
    let result = authenticated(&state, &headers, "POST", MESSAGES, false, move |tx| {
        Box::pin(async move {
            let actor = tx.actor().clone();
            let conversation = owned_conversation(tx.connection(), &actor, id).await?;
            if conversation["status"] != "open" {
                return Err(missing());
            }
            ensure_available(tx.connection(), &actor).await?;
            let body = parsed?;
            body.validate()?;
            Ok((actor, body))
        })
    })
    .await;
    let (actor, body) = match result {
        Ok(value) => value,
        Err(error) => return error,
    };
    let options = &state.app.config.phase2.agent;
    let deps = TurnDeps {
        model_client: state.model_client.clone(),
        model: options.model.clone(),
        limits: TurnLimits::default(),
    };
    let limits = AdmissionLimits {
        messages: options.rate_limit_messages,
        window_seconds: options.rate_limit_window_seconds,
        daily_tokens: options.daily_token_budget,
    };
    let context = ToolContext {
        state: state.app.clone(),
        user_id: actor.id,
        organization_id: actor.organization_id,
        conversation_id: id,
    };
    match turn::run_turn_with_admission(&deps, context, body.text, body.untrusted, limits).await {
        Ok(outcome) => axum::Json(outcome).into_response(),
        Err(error) => {
            let rate_limited = error == TurnError::RateLimited;
            let mut error = turn_error(error);
            if rate_limited {
                error.retry_after = u32::try_from(options.rate_limit_window_seconds).ok();
            }
            api_response(error)
        }
    }
}

/// The audit kinds that the administrator list can filter on.
const AUDIT_KINDS: [&str; 10] = [
    "model_request_intent",
    "model_request_receipt",
    "tool_call_intent",
    "tool_call_receipt",
    "draft_created",
    "draft_discarded",
    "draft_confirmed",
    "control_changed",
    "voice_token_requested",
    "voice_token_issued",
];

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct AuditQuery {
    user_id: Option<Uuid>,
    organization_id: Option<Uuid>,
    conversation_id: Option<Uuid>,
    kind: Option<String>,
    before_id: Option<i64>,
    from: Option<DateTime<Utc>>,
    to: Option<DateTime<Utc>>,
    limit: Option<u16>,
}
impl AuditQuery {
    fn is_valid(&self) -> bool {
        let reversed = matches!((self.from, self.to), (Some(from), Some(to)) if from > to);
        let known_kind = self
            .kind
            .as_ref()
            .is_none_or(|kind| AUDIT_KINDS.contains(&kind.as_str()));
        self.before_id.is_none_or(|id| id > 0) && !reversed && known_kind
    }
}

async fn list_audit(
    State(state): State<RouteState>,
    query: Result<Query<AuditQuery>, axum::extract::rejection::QueryRejection>,
    headers: HeaderMap,
) -> Response {
    response(authenticated(&state, &headers, "GET", AUDIT, true, move |tx| Box::pin(async move {
        let Query(query) = query.map_err(|_| invalid())?;
        let limit = query.limit.unwrap_or(100);
        if !(1..=200).contains(&limit) || !query.is_valid() { return Err(invalid()); }
        let events: Vec<Value> = sqlx::query_scalar("SELECT jsonb_build_object('id',id,'at',at,'user_id',user_id,'organization_id',organization_id,'conversation_id',conversation_id,'kind',kind,'payload',payload,'prev_hash',prev_hash,'hash',hash) FROM public.agent_audit_events WHERE ($1::uuid IS NULL OR user_id=$1) AND ($2::uuid IS NULL OR organization_id=$2) AND ($3::uuid IS NULL OR conversation_id=$3) AND ($4::text IS NULL OR kind=$4) AND ($5::bigint IS NULL OR id<$5) AND ($6::timestamptz IS NULL OR at>=$6) AND ($7::timestamptz IS NULL OR at<=$7) ORDER BY id DESC LIMIT $8")
            .bind(query.user_id).bind(query.organization_id).bind(query.conversation_id).bind(query.kind).bind(query.before_id).bind(query.from).bind(query.to).bind(i64::from(limit)).fetch_all(tx.connection()).await.map_err(|_| ApiError::database())?;
        Ok(json!({"events":events}))
    })).await)
}
#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct VerifyQuery {
    from_id: Option<i64>,
    to_id: Option<i64>,
}
async fn verify_audit(
    State(state): State<RouteState>,
    query: Result<Query<VerifyQuery>, axum::extract::rejection::QueryRejection>,
    headers: HeaderMap,
) -> Response {
    let bounds = authenticated(&state, &headers, "GET", VERIFY, true, move |_tx| {
        Box::pin(async move {
            let Query(query) = query.map_err(|_| invalid())?;
            if query.from_id.is_some_and(|v| v <= 0)
                || query.to_id.is_some_and(|v| v <= 0)
                || matches!((query.from_id,query.to_id),(Some(a),Some(b)) if a>b)
            {
                return Err(invalid());
            }
            Ok(query)
        })
    })
    .await;
    let bounds = match bounds {
        Ok(bounds) => bounds,
        Err(error) => return error,
    };
    match audit::verify_chain(&state.app.pools.read, bounds.from_id, bounds.to_id).await {
        Ok(report) => axum::Json(json!({"checked":report.checked,"first_broken_id":report.first_broken_id,"valid":report.first_broken_id.is_none()})).into_response(),
        Err(_) => refusal(StatusCode::SERVICE_UNAVAILABLE,"AGENT_AUDIT_UNAVAILABLE","The assistant evidence is unavailable.").into_response(),
    }
}
async fn list_controls(State(state): State<RouteState>, headers: HeaderMap) -> Response {
    response(authenticated(&state, &headers, "GET", CONTROLS, true, move |tx| Box::pin(async move {
        let controls: Vec<Value> = sqlx::query_scalar("SELECT to_jsonb(c) FROM public.agent_controls c ORDER BY scope,scope_id NULLS FIRST")
            .fetch_all(tx.connection()).await.map_err(|_| ApiError::database())?;
        Ok(json!({"controls":controls}))
    })).await)
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ControlBody {
    scope: String,
    scope_id: Option<Uuid>,
    paused: bool,
    reason: String,
}
impl ControlBody {
    fn validate(&self) -> Result<(), ApiError> {
        if !matches!(self.scope.as_str(), "global" | "organization" | "user")
            || (self.scope == "global") != self.scope_id.is_none()
            || self.reason.trim().is_empty()
            || self.reason.chars().count() > 200
            || self.reason.contains('\0')
        {
            return Err(invalid());
        }
        Ok(())
    }
}

async fn set_control(State(state): State<RouteState>, request: Request) -> Response {
    let headers = request.headers().clone();
    let parsed = body::<ControlBody>(request).await;
    response(authenticated(&state, &headers, "PUT", CONTROLS, true, move |tx| Box::pin(async move {
        let body = parsed?;
        body.validate()?;
        let actor = tx.actor().clone();
        // Serialize absent-row upserts as well as existing rows, before taking
        // the global evidence-chain lock. The outer auth transaction is RW.
        sqlx::query("SELECT pg_advisory_xact_lock($1)").bind(i64::from_be_bytes(*b"AGENTCTL")).execute(tx.connection()).await.map_err(|_| ApiError::database())?;
        let previous: Option<Value> = sqlx::query_scalar("SELECT to_jsonb(c) FROM public.agent_controls c WHERE scope=$1 AND scope_id IS NOT DISTINCT FROM $2 FOR UPDATE")
            .bind(&body.scope).bind(body.scope_id).fetch_optional(tx.connection()).await.map_err(|_| ApiError::database())?;
        if let Some(previous) = &previous
            && previous["paused"] == body.paused
            && previous["reason"] == body.reason
        {
            return Ok(previous.clone());
        }
        let mut savepoint = tx.connection().begin().await.map_err(|_| ApiError::database())?;
        let control: Value = sqlx::query_scalar("INSERT INTO public.agent_controls(scope,scope_id,paused,reason,updated_by) VALUES($1,$2,$3,$4,$5) ON CONFLICT(scope,scope_id) DO UPDATE SET paused=EXCLUDED.paused,reason=EXCLUDED.reason,updated_by=EXCLUDED.updated_by,updated_at=now() RETURNING to_jsonb(agent_controls)")
            .bind(&body.scope).bind(body.scope_id).bind(body.paused).bind(&body.reason).bind(actor.id).fetch_one(&mut *savepoint).await.map_err(|_| ApiError::database())?;
        audit::append_in(&mut savepoint, AuditEvent { kind:AuditKind::ControlChanged, actor:AuditActor {user_id:Some(actor.id),organization_id:actor.organization_id,conversation_id:None},payload:json!({"scope":body.scope,"scope_id":body.scope_id,"paused":body.paused,"reason":body.reason,"previous":previous}) }).await.map_err(|_| refusal(StatusCode::SERVICE_UNAVAILABLE,"AGENT_AUDIT_UNAVAILABLE","The assistant evidence could not be saved."))?;
        savepoint.commit().await.map_err(|_| ApiError::database())?;
        Ok(control)
    })).await)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn escaped_unicode_at_character_limits_is_accepted() {
        let scalar = "\\ud83d\\ude00";
        let block = format!(
            r#"{{"label":"{}","text":"{}"}}"#,
            scalar.repeat(60),
            scalar.repeat(20_000)
        );
        let encoded = format!(
            r#"{{"text":"{}","untrusted":[{block},{block},{block}]}}"#,
            scalar.repeat(4_000)
        );
        let request = Request::builder()
            .header("content-type", "application/json")
            .body(axum::body::Body::from(encoded))
            .unwrap();
        let parsed: MessageBody = body(request).await.unwrap();
        assert!(parsed.validate().is_ok());
        assert_eq!(parsed.text.chars().count(), 4_000);
    }
}
