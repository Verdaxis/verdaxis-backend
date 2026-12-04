//! Call mode: voice tool calls and voice turns on the tool layer of the text turn.
//!
//! The browser holds the Gemini Live session with a locked call token (see
//! `voice`). When the voice model asks for a tool, the browser posts the call
//! here, and it runs through [`tools::execute_for`]: the same argument checks,
//! owner and conversation checks, audit pair and drafts as a call of the text
//! model. No tool confirms, places, amends or withdraws an order.
//!
//! Storage needs no schema change:
//! - A session is its `voice_token_issued` audit event (purpose `call`), which
//!   names the conversation, the session ID and the expiry.
//! - The first tool call of a turn stores a placeholder user row
//!   ("(voice request)"); its `seq` is the `source_message_seq` of the drafts
//!   of the turn. Each tool call stores a tool row with the call and its result.
//! - The end of the turn (`voice-turns`) stores the heard text in a user row
//!   that replaces the placeholder, and the said text in an assistant row. The
//!   history routes and the text turn hide a replaced placeholder. A turn in
//!   which nothing was heard (only tool calls, then the hang-up) can end only
//!   while a placeholder is open; its user row keeps the placeholder text.
//! - A `voice-turns` post can carry the client's turn ID, which both rows
//!   store. A second post with that ID in the session returns the first
//!   result and writes nothing, so a retry after a lost response is safe.
//!
//! The calls and turns of one session run one at a time under a session lock.
//! Before a request waits for that lock and for a turn slot, it takes one of
//! its user's two places for voice requests in flight; a third request of the
//! user gets 429 `AGENT_VOICE_TOO_MANY_REQUESTS` at once and holds nothing.
//! So one buyer cannot fill the turn slots that text turns share.
use axum::{http::StatusCode, response::Response};
use chrono::{DateTime, TimeDelta, Utc};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::{Connection, PgConnection, Postgres, pool::PoolConnection};
use std::time::Duration;
use tokio::{sync::OwnedSemaphorePermit, time::timeout};
use uuid::Uuid;

use super::{
    draft_user_limit::UserRequestPlace,
    routes::{
        RouteState, api_response, authenticated_as, ensure_available, invalid, open_conversation,
        refusal, turn_error,
    },
    tools::{self, AgentTool, CallOrigin, ToolContext, ToolResult},
    turn::{self, TurnError},
    voice::{CALL_MODEL, VOICE_TOOL_CALLS, VOICE_TURNS},
};
use crate::{
    ApiError,
    auth::{CurrentActor, VerifiedAccess},
};

/// Tool calls between two `voice-turns` posts: the limit of a text turn.
pub(super) const TURN_CALL_LIMIT: i64 = 6;
const SESSION_CALL_LIMIT: i64 = 60;
/// Voice turns in one session. A 15-minute call has far fewer.
const SESSION_TURN_LIMIT: i64 = 120;
/// The text of a turn's user row until the turn ends.
const PLACEHOLDER_TEXT: &str = "(voice request)";
const MAX_CALL_ID_BYTES: usize = 128;
const MAX_TOOL_NAME_CHARS: usize = 64;
const MAX_TRANSCRIPT_CHARS: usize = 4_000;
/// The serialized arguments of one call. The text model's whole output is
/// at most 2,048 tokens; this is about the same size, and far more than the
/// longest valid arguments (an `ask_user` question and its options).
const MAX_ARGUMENTS_BYTES: usize = 8_192;
/// The last turn of a call can arrive shortly after the token expires.
const TURN_GRACE: TimeDelta = TimeDelta::minutes(2);
const LOCK_WAIT: Duration = Duration::from_secs(10);
const UNLOCK_TIMEOUT: Duration = Duration::from_secs(5);
/// A valid value for the shape check; the backend then sets the real one.
const SOURCE_SET_BY_BACKEND: i32 = 1;
/// The seconds after which a client refused for too many requests can try again.
const RETRY_AFTER_SECONDS: u32 = 1;

/// `POST .../voice-tool-calls`: one function call of the voice model.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ToolCallBody {
    session_id: Uuid,
    call_id: String,
    tool: String,
    arguments: Value,
}

/// `POST .../voice-turns`: the transcripts of one finished turn.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct TurnBody {
    session_id: Uuid,
    heard: String,
    said: String,
    call_ids: Vec<String>,
    /// The client's UUID for this turn; a repeated post with it is not stored again.
    #[serde(default)]
    client_turn_id: Option<String>,
}

/// A request body that names a call session.
trait SessionRequest {
    fn session_id(&self) -> Uuid;
    fn validate(&self) -> Result<(), ApiError>;
}

impl SessionRequest for ToolCallBody {
    fn session_id(&self) -> Uuid {
        self.session_id
    }

    fn validate(&self) -> Result<(), ApiError> {
        let tool_chars = self.tool.chars().count();
        let valid_tool = (1..=MAX_TOOL_NAME_CHARS).contains(&tool_chars);
        let arguments_fit = arguments_fit(&self.arguments);
        if valid_call_id(&self.call_id) && valid_tool && arguments_fit {
            Ok(())
        } else {
            Err(invalid())
        }
    }
}

impl SessionRequest for TurnBody {
    fn session_id(&self) -> Uuid {
        self.session_id
    }

    /// An empty heard text is checked in `store_turn`: it needs an open turn.
    fn validate(&self) -> Result<(), ApiError> {
        let transcripts_fit = valid_transcript(&self.heard) && valid_transcript(&self.said);
        let call_count = i64::try_from(self.call_ids.len()).unwrap_or(i64::MAX);
        let call_count_fits = call_count <= SESSION_CALL_LIMIT;
        let call_ids_valid = self.call_ids.iter().all(|id| valid_call_id(id));
        let turn_id_valid = self
            .client_turn_id
            .as_deref()
            .is_none_or(valid_client_turn_id);
        if transcripts_fit && call_count_fits && call_ids_valid && turn_id_valid {
            Ok(())
        } else {
            Err(invalid())
        }
    }
}

impl TurnBody {
    /// A turn of only tool calls can end before the transcription heard anything.
    fn heard_nothing(&self) -> bool {
        self.heard.trim().is_empty()
    }
}

/// A Live API function call ID: short printable ASCII.
fn valid_call_id(id: &str) -> bool {
    let fits = (1..=MAX_CALL_ID_BYTES).contains(&id.len());
    fits && id.bytes().all(|byte| byte.is_ascii_graphic())
}

/// The arguments are stored in the audit intent and in the tool row, so a
/// call with longer arguments is refused before it runs.
fn arguments_fit(arguments: &Value) -> bool {
    let serialized_bytes = arguments.to_string().len();
    serialized_bytes <= MAX_ARGUMENTS_BYTES
}

/// A client turn ID: a UUID that is not nil, in the lowercase hyphenated form
/// only, so that one turn has exactly one spelling.
fn valid_client_turn_id(id: &str) -> bool {
    match Uuid::try_parse(id) {
        Ok(parsed) => !parsed.is_nil() && parsed.hyphenated().to_string() == id,
        Err(_) => false,
    }
}

fn valid_transcript(text: &str) -> bool {
    text.chars().count() <= MAX_TRANSCRIPT_CHARS && !text.contains('\0')
}

/// One call session of the signed-in buyer in one conversation.
struct CallSession {
    context: ToolContext,
    session_id: Uuid,
}

impl CallSession {
    fn new(
        state: &RouteState,
        actor: &CurrentActor,
        conversation_id: Uuid,
        session_id: Uuid,
    ) -> Self {
        let context = ToolContext {
            state: state.app.clone(),
            user_id: actor.id,
            organization_id: actor.organization_id,
            conversation_id,
        };
        Self {
            context,
            session_id,
        }
    }

    fn conversation_id(&self) -> Uuid {
        self.context.conversation_id
    }

    /// The session ID as the stored rows hold it.
    fn key(&self) -> String {
        self.session_id.to_string()
    }
}

/// Run one voice tool call and return `{"ok","provenance","content"}`.
pub(super) async fn run_tool_call(
    state: &RouteState,
    access: VerifiedAccess,
    conversation_id: Uuid,
    body: Result<ToolCallBody, ApiError>,
) -> Result<Value, Response> {
    let no_grace = TimeDelta::zero();
    let (actor, body) = admit(
        state,
        access,
        VOICE_TOOL_CALLS,
        conversation_id,
        body,
        no_grace,
    )
    .await?;
    // A call that the text model could not make is refused before anything runs.
    let Some(tool) = parse_call(&body.tool, body.arguments) else {
        return Ok(refused_call());
    };
    let _user_place = take_voice_place(state, &actor).map_err(api_response)?;
    let session = CallSession::new(state, &actor, conversation_id, body.session_id);
    let mut lock = SessionLock::acquire(state, body.session_id)
        .await
        .map_err(api_response)?;
    let result = run_locked_call(lock.connection(), &session, &body.call_id, tool).await;
    lock.release().await.map_err(api_response)?;
    result.map_err(api_response)
}

/// Store the transcripts of one turn and return `{"user_seq","assistant_seq"}`.
pub(super) async fn record_turn(
    state: &RouteState,
    access: VerifiedAccess,
    conversation_id: Uuid,
    body: Result<TurnBody, ApiError>,
) -> Result<Value, Response> {
    let (actor, body) = admit(
        state,
        access,
        VOICE_TURNS,
        conversation_id,
        body,
        TURN_GRACE,
    )
    .await?;
    let _user_place = take_voice_place(state, &actor).map_err(api_response)?;
    let session = CallSession::new(state, &actor, conversation_id, body.session_id);
    let mut lock = SessionLock::acquire(state, body.session_id)
        .await
        .map_err(api_response)?;
    let result = store_turn(lock.connection(), &session, &body).await;
    lock.release().await.map_err(api_response)?;
    result.map_err(api_response)
}

/// One place of the user's voice requests in flight, or 429 at once. The
/// place is given back when the request ends.
fn take_voice_place(
    state: &RouteState,
    actor: &CurrentActor,
) -> Result<UserRequestPlace, ApiError> {
    state
        .app
        .agent_voice_requests
        .try_take(actor.id)
        .ok_or_else(too_many_voice_requests)
}

fn too_many_voice_requests() -> ApiError {
    let message = "You have too many voice requests running. Try again.";
    let code = "AGENT_VOICE_TOO_MANY_REQUESTS";
    let mut error = refusal(StatusCode::TOO_MANY_REQUESTS, code, message);
    error.retry_after = Some(RETRY_AFTER_SECONDS);
    error
}

/// Check the account, the conversation, the pause, the body and the session
/// in the authenticated transaction, in the order of the other routes.
async fn admit<B: SessionRequest + Send + 'static>(
    state: &RouteState,
    access: VerifiedAccess,
    path: &'static str,
    conversation_id: Uuid,
    body: Result<B, ApiError>,
    grace: TimeDelta,
) -> Result<(CurrentActor, B), Response> {
    authenticated_as(state, access, "POST", path, false, move |tx| {
        Box::pin(async move {
            let actor = tx.actor().clone();
            open_conversation(tx.connection(), &actor, conversation_id).await?;
            ensure_available(tx.connection(), &actor).await?;
            let body = body?;
            body.validate()?;
            let session_id = body.session_id();
            require_session(tx.connection(), &actor, conversation_id, session_id, grace).await?;
            Ok((actor, body))
        })
    })
    .await
}

/// The session must be one that this user started in this conversation, and
/// not more than `grace` past its expiry.
async fn require_session(
    conn: &mut PgConnection,
    actor: &CurrentActor,
    conversation_id: Uuid,
    session_id: Uuid,
    grace: TimeDelta,
) -> Result<(), ApiError> {
    const SESSION_EXPIRY: &str = "SELECT (payload->>'expires_at')::timestamptz \
        FROM public.agent_audit_events WHERE kind='voice_token_issued' AND user_id=$1 \
        AND conversation_id=$2 AND payload->>'purpose'='call' AND payload->>'session_id'=$3 \
        LIMIT 1";
    let expires_at: Option<DateTime<Utc>> = sqlx::query_scalar(SESSION_EXPIRY)
        .bind(actor.id)
        .bind(conversation_id)
        .bind(session_id.to_string())
        .fetch_optional(conn)
        .await
        .map_err(|_| ApiError::database())?;
    let Some(expires_at) = expires_at else {
        return Err(refusal(
            StatusCode::NOT_FOUND,
            "VOICE_SESSION_NOT_FOUND",
            "The call session was not found.",
        ));
    };
    if Utc::now() > expires_at + grace {
        return Err(refusal(
            StatusCode::GONE,
            "VOICE_SESSION_ENDED",
            "The call session has ended.",
        ));
    }
    Ok(())
}

/// Parse a call as the text turn parses a tool decision: an object of exactly
/// the tool's argument fields. `create_draft` must not name its source message.
/// A tool that only the text assistant has is refused.
fn parse_call(tool: &str, arguments: Value) -> Option<AgentTool> {
    if tools::is_text_only(tool) {
        return None;
    }
    let Value::Object(mut fields) = arguments else {
        return None;
    };
    if tool == "create_draft" {
        if fields.contains_key("source_message_seq") {
            return None;
        }
        fields.insert(
            "source_message_seq".to_owned(),
            json!(SOURCE_SET_BY_BACKEND),
        );
    }
    serde_json::from_value(json!({"tool": tool, "arguments": fields})).ok()
}

/// The answer to a call that is not executed. It is not audited or counted.
fn refused_call() -> Value {
    json!({
        "ok": false,
        "provenance": null,
        "content": {
            "error_code": "INVALID_ARGUMENTS",
            "message": "Use a tool from the catalog with exactly its argument fields.",
        },
    })
}

/// The turn's user row is the source of every draft of the turn.
fn with_source(tool: AgentTool, turn_seq: i32) -> AgentTool {
    match tool {
        AgentTool::CreateDraft(mut arguments) => {
            arguments.source_message_seq = turn_seq;
            AgentTool::CreateDraft(arguments)
        }
        other => other,
    }
}

async fn run_locked_call(
    conn: &mut PgConnection,
    session: &CallSession,
    call_id: &str,
    tool: AgentTool,
) -> Result<Value, ApiError> {
    if let Some(stored) = stored_call(conn, session, call_id).await? {
        return Ok(public_result(&stored));
    }
    let open_turn = open_turn_seq(conn, session).await?;
    let turn_calls = match open_turn {
        Some(turn_seq) => calls_after(conn, session, turn_seq).await?,
        None => 0,
    };
    let session_calls = calls_after(conn, session, 0).await?;
    if turn_calls >= TURN_CALL_LIMIT || session_calls >= SESSION_CALL_LIMIT {
        return Err(tool_limit());
    }
    let turn_seq = match open_turn {
        Some(turn_seq) => turn_seq,
        None => start_turn(conn, session).await?,
    };
    let tool = with_source(tool, turn_seq);
    let call = serde_json::to_value(&tool).map_err(|_| ApiError::internal())?;
    if let Some(stored) = repeated_call(conn, session, turn_seq, &call).await? {
        return Ok(public_result(&stored));
    }
    let origin = CallOrigin {
        model: CALL_MODEL,
        session_id: session.session_id,
        call_id: call_id.to_owned(),
    };
    let result = tools::execute_for(&session.context, tool, &origin).await;
    let step = turn_calls + 1;
    let tool_result = stored_result(step, &result);
    let row = json!({
        "tool_result": tool_result,
        "voice": {"session_id": session.key(), "call_id": call_id, "call": call},
    });
    turn::persist(conn, &session.context, "tool", row)
        .await
        .map_err(turn_error)?;
    Ok(public_result(&tool_result))
}

/// The stored form of a result: the tool row of a text turn.
fn stored_result(step: i64, result: &ToolResult) -> Value {
    json!({
        "step": step,
        "ok": result.ok,
        "provenance": result.provenance,
        "content": result.content,
    })
}

/// What the browser gets of a stored result.
fn public_result(stored: &Value) -> Value {
    json!({
        "ok": stored["ok"],
        "provenance": stored["provenance"],
        "content": stored["content"],
    })
}

fn tool_limit() -> ApiError {
    refusal(
        StatusCode::TOO_MANY_REQUESTS,
        "AGENT_VOICE_TOOL_LIMIT",
        "The tool call limit of the call has been reached.",
    )
}

/// The stored result of an earlier call with this call ID in the session.
async fn stored_call(
    conn: &mut PgConnection,
    session: &CallSession,
    call_id: &str,
) -> Result<Option<Value>, ApiError> {
    const STORED_CALL: &str = "SELECT m.content->'tool_result' FROM public.agent_messages m \
        WHERE m.conversation_id=$1 AND m.role='tool' AND m.content->'voice'->>'session_id'=$2 \
        AND m.content->'voice'->>'call_id'=$3 ORDER BY m.seq LIMIT 1";
    sqlx::query_scalar(STORED_CALL)
        .bind(session.conversation_id())
        .bind(session.key())
        .bind(call_id)
        .fetch_optional(conn)
        .await
        .map_err(|_| ApiError::database())
}

/// The stored result of an identical successful call in the open turn.
async fn repeated_call(
    conn: &mut PgConnection,
    session: &CallSession,
    turn_seq: i32,
    call: &Value,
) -> Result<Option<Value>, ApiError> {
    const REPEATED_CALL: &str = "SELECT m.content->'tool_result' FROM public.agent_messages m \
        WHERE m.conversation_id=$1 AND m.role='tool' AND m.content->'voice'->>'session_id'=$2 \
        AND m.seq>$3 AND m.content->'voice'->'call'=$4 \
        AND m.content->'tool_result'->>'ok'='true' ORDER BY m.seq LIMIT 1";
    sqlx::query_scalar(REPEATED_CALL)
        .bind(session.conversation_id())
        .bind(session.key())
        .bind(turn_seq)
        .bind(call)
        .fetch_optional(conn)
        .await
        .map_err(|_| ApiError::database())
}

/// The session's tool calls stored after the row `seq`.
async fn calls_after(
    conn: &mut PgConnection,
    session: &CallSession,
    seq: i32,
) -> Result<i64, ApiError> {
    const CALLS_AFTER: &str = "SELECT count(*) FROM public.agent_messages m \
        WHERE m.conversation_id=$1 AND m.role='tool' AND m.content->'voice'->>'session_id'=$2 \
        AND m.seq>$3";
    sqlx::query_scalar(CALLS_AFTER)
        .bind(session.conversation_id())
        .bind(session.key())
        .bind(seq)
        .fetch_one(conn)
        .await
        .map_err(|_| ApiError::database())
}

/// The placeholder row of the session's open turn: one that no user row replaces.
async fn open_turn_seq(
    conn: &mut PgConnection,
    session: &CallSession,
) -> Result<Option<i32>, ApiError> {
    let sql = format!(
        "SELECT m.seq FROM public.agent_messages m WHERE m.conversation_id=$1 \
        AND m.role='user' AND m.content->'voice'->>'session_id'=$2 \
        AND m.content->'voice'->>'placeholder'='true' AND {} \
        ORDER BY m.seq DESC LIMIT 1",
        turn::NOT_REPLACED
    );
    sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(session.conversation_id())
        .bind(session.key())
        .fetch_optional(conn)
        .await
        .map_err(|_| ApiError::database())
}

/// Store the placeholder user row of a new turn and return its `seq`.
async fn start_turn(conn: &mut PgConnection, session: &CallSession) -> Result<i32, ApiError> {
    let placeholder = json!({
        "text": PLACEHOLDER_TEXT,
        "untrusted": [],
        "mode": "call",
        "voice": {"session_id": session.key(), "placeholder": true},
    });
    turn::persist(conn, &session.context, "user", placeholder)
        .await
        .map_err(turn_error)
}

/// Runs under the session lock, so a repeated post with the same client turn
/// ID sees the rows of the first one.
async fn store_turn(
    conn: &mut PgConnection,
    session: &CallSession,
    body: &TurnBody,
) -> Result<Value, ApiError> {
    if let Some(client_turn_id) = body.client_turn_id.as_deref()
        && let Some((user_seq, assistant_seq)) = stored_turn(conn, session, client_turn_id).await?
    {
        return Ok(turn_response(user_seq, assistant_seq));
    }
    if session_turns(conn, session).await? >= SESSION_TURN_LIMIT {
        return Err(refusal(
            StatusCode::TOO_MANY_REQUESTS,
            "AGENT_RATE_LIMITED",
            "The turn limit of the call has been reached.",
        ));
    }
    let placeholder = open_turn_seq(conn, session).await?;
    // Without heard text there must be tool calls: a turn with neither is not a turn.
    if body.heard_nothing() && placeholder.is_none() {
        return Err(invalid());
    }
    let drafts = match placeholder {
        Some(turn_seq) => turn_drafts(conn, session, turn_seq).await?,
        None => Vec::new(),
    };
    let rows = TurnRows::new(session, body, placeholder, drafts);
    let (user_seq, assistant_seq) = write_turn(conn, &session.context, rows)
        .await
        .map_err(turn_error)?;
    Ok(turn_response(user_seq, assistant_seq))
}

fn turn_response(user_seq: i32, assistant_seq: i32) -> Value {
    json!({"user_seq": user_seq, "assistant_seq": assistant_seq})
}

/// The `(user_seq, assistant_seq)` of the session's turn with this client turn ID.
async fn stored_turn(
    conn: &mut PgConnection,
    session: &CallSession,
    client_turn_id: &str,
) -> Result<Option<(i32, i32)>, ApiError> {
    const STORED_TURN: &str = "SELECT u.seq, a.seq FROM public.agent_messages a \
        JOIN public.agent_messages u ON u.conversation_id=a.conversation_id AND u.role='user' \
        AND u.content->'voice'->>'session_id'=$2 AND u.content->'voice'->>'client_turn_id'=$3 \
        WHERE a.conversation_id=$1 AND a.role='assistant' \
        AND a.content->'voice'->>'session_id'=$2 AND a.content->'voice'->>'client_turn_id'=$3 \
        LIMIT 1";
    sqlx::query_as(STORED_TURN)
        .bind(session.conversation_id())
        .bind(session.key())
        .bind(client_turn_id)
        .fetch_optional(conn)
        .await
        .map_err(|_| ApiError::database())
}

async fn session_turns(conn: &mut PgConnection, session: &CallSession) -> Result<i64, ApiError> {
    const SESSION_TURNS: &str = "SELECT count(*) FROM public.agent_messages m \
        WHERE m.conversation_id=$1 AND m.role='assistant' \
        AND m.content->'voice'->>'session_id'=$2";
    sqlx::query_scalar(SESSION_TURNS)
        .bind(session.conversation_id())
        .bind(session.key())
        .fetch_one(conn)
        .await
        .map_err(|_| ApiError::database())
}

/// The draft summaries (`{id, content}`) of the turn's successful `create_draft` calls.
async fn turn_drafts(
    conn: &mut PgConnection,
    session: &CallSession,
    turn_seq: i32,
) -> Result<Vec<Value>, ApiError> {
    const TURN_DRAFTS: &str = "SELECT m.content->'tool_result'->'content' \
        FROM public.agent_messages m WHERE m.conversation_id=$1 AND m.role='tool' \
        AND m.content->'voice'->>'session_id'=$2 AND m.seq>$3 \
        AND m.content->'voice'->'call'->>'tool'='create_draft' \
        AND m.content->'tool_result'->>'ok'='true' ORDER BY m.seq";
    let contents: Vec<Value> = sqlx::query_scalar(TURN_DRAFTS)
        .bind(session.conversation_id())
        .bind(session.key())
        .bind(turn_seq)
        .fetch_all(conn)
        .await
        .map_err(|_| ApiError::database())?;
    let summaries = contents
        .into_iter()
        .map(|content| json!({"id": content["id"], "content": content}))
        .collect();
    Ok(summaries)
}

/// The rows of one finished turn and the drafts that take the heard text.
struct TurnRows {
    user: Value,
    assistant: Value,
    source_update: Option<SourceUpdate>,
}

/// The heard text as the source of the turn's drafts.
struct SourceUpdate {
    draft_ids: Vec<Uuid>,
    source_text: String,
}

impl TurnRows {
    fn new(
        session: &CallSession,
        body: &TurnBody,
        placeholder: Option<i32>,
        drafts: Vec<Value>,
    ) -> Self {
        // A turn in which nothing was heard keeps the placeholder text, and its
        // drafts keep their source.
        let heard = (!body.heard_nothing()).then_some(body.heard.as_str());
        let user_text = heard.unwrap_or(PLACEHOLDER_TEXT);
        let user = json!({
            "text": user_text,
            "untrusted": [],
            "mode": "call",
            "voice": {
                "session_id": session.key(),
                "replaces_seq": placeholder,
                "client_turn_id": body.client_turn_id,
            },
        });
        let draft_ids: Vec<Uuid> = drafts
            .iter()
            .filter_map(|draft| draft["id"].as_str())
            .filter_map(|id| Uuid::parse_str(id).ok())
            .collect();
        // The assistant row has the fields of a text turn's outcome.
        let assistant = json!({
            "reply": body.said,
            "citations": [],
            "drafts": drafts,
            "question": null,
            "stopped": null,
            "mode": "call",
            "voice": {
                "session_id": session.key(),
                "call_ids": body.call_ids,
                "client_turn_id": body.client_turn_id,
            },
        });
        let source_update = match heard {
            Some(heard) if !draft_ids.is_empty() => Some(SourceUpdate::new(draft_ids, heard)),
            _ => None,
        };
        Self {
            user,
            assistant,
            source_update,
        }
    }
}

impl SourceUpdate {
    fn new(draft_ids: Vec<Uuid>, heard: &str) -> Self {
        // The form of a typed draft's source: the user message content.
        let source_text = json!({"text": heard, "untrusted": []}).to_string();
        Self {
            draft_ids,
            source_text,
        }
    }
}

/// The user row, the drafts' source text and the assistant row in one
/// READ WRITE transaction under the conversation lock of the text turn.
/// Only a draft in the `draft` status takes the heard text: the source of a
/// confirmed or discarded draft stays as it was.
async fn write_turn(
    conn: &mut PgConnection,
    context: &ToolContext,
    rows: TurnRows,
) -> Result<(i32, i32), TurnError> {
    let mut tx = conn
        .begin_with("BEGIN ISOLATION LEVEL READ COMMITTED READ WRITE")
        .await?;
    turn::lock_context(&mut tx, context).await?;
    let user_seq = turn::insert_message(&mut tx, context, "user", rows.user).await?;
    if let Some(update) = &rows.source_update {
        sqlx::query(
            "UPDATE public.order_drafts SET source_text=$1,updated_at=now() \
            WHERE conversation_id=$2 AND user_id=$3 AND id=ANY($4) AND status='draft'",
        )
        .bind(&update.source_text)
        .bind(context.conversation_id)
        .bind(context.user_id)
        .bind(&update.draft_ids)
        .execute(&mut *tx)
        .await?;
    }
    let assistant_seq = turn::insert_message(&mut tx, context, "assistant", rows.assistant).await?;
    tx.commit().await?;
    Ok((user_seq, assistant_seq))
}

/// A session advisory lock on a dedicated connection. Close-on-drop is set
/// before the lock is taken, so a cancelled request cannot return a locked
/// connection to the pool. A turn slot bounds the connections in use.
struct SessionLock {
    _slot: OwnedSemaphorePermit,
    connection: PoolConnection<Postgres>,
    key: i64,
}

impl SessionLock {
    async fn acquire(state: &RouteState, session_id: Uuid) -> Result<Self, ApiError> {
        let slots = state.app.agent_turn_slots.clone();
        let slot = timeout(LOCK_WAIT, slots.acquire_owned())
            .await
            .map_err(|_| busy())?
            .map_err(|_| busy())?;
        let mut connection = timeout(LOCK_WAIT, state.app.pools.read.acquire())
            .await
            .map_err(|_| busy())?
            .map_err(|_| ApiError::database())?;
        connection.close_on_drop();
        let key = session_lock_key(session_id);
        timeout(LOCK_WAIT, turn::acquire_turn_lock(&mut connection, key))
            .await
            .map_err(|_| busy())?
            .map_err(turn_error)?;
        Ok(Self {
            _slot: slot,
            connection,
            key,
        })
    }

    fn connection(&mut self) -> &mut PgConnection {
        &mut self.connection
    }

    async fn release(&mut self) -> Result<(), ApiError> {
        let unlock = sqlx::query_scalar::<_, bool>("SELECT pg_advisory_unlock($1)")
            .bind(self.key)
            .fetch_one(&mut *self.connection);
        match timeout(UNLOCK_TIMEOUT, unlock).await {
            Ok(Ok(true)) => Ok(()),
            _ => Err(ApiError::database()),
        }
    }
}

fn busy() -> ApiError {
    turn_error(TurnError::Busy)
}

fn session_lock_key(session_id: Uuid) -> i64 {
    let input = [b"verdaxis-agent-call:".as_slice(), session_id.as_bytes()].concat();
    let hash = Sha256::digest(input);
    let mut bytes = [0_u8; 8];
    bytes.copy_from_slice(&hash[..8]);
    i64::from_be_bytes(bytes)
}
