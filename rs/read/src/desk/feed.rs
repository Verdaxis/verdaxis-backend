//! The proactive feed: `GET /api/desk/feed`, its live stream
//! `GET /api/desk/feed/stream` and the [`FeedHub`] of each user and
//! organization.
//!
//! Proactive cards and mandate receipts are `desk_events` rows with mode
//! `proactive` in the user's feed thread, a thread whose id follows from the
//! user and the organization ([`feed_thread_id`]). [`append_feed_event`]
//! stores one in the caller's transaction under the thread's row lock; after
//! the commit the caller publishes it on the hub, which sends it to the open
//! streams of that user in that organization only.
//!
//! The feed page is newest first by the thread's `seq`. A writer takes `seq`
//! under the thread lock and commits before it releases the lock, so `seq`
//! follows the commit order. `created_at` is the start of the writer's
//! transaction, which can be earlier than a row that committed before it, so
//! it is shown but never used for order. The page cursor names the `seq` of
//! the last row of the page, so the next page starts strictly after it: a
//! page never repeats or skips a row.
//!
//! The stream admits a short-lived stream token (`stream_token`, as an
//! `EventSource` cannot send a header) or a bearer access token. Every refusal
//! is an HTTP error before any header. An open stream checks the account, the
//! organization, the role and the desk pause every 30 seconds, and ends at
//! the signed expiry with `auth_expired`, after a revocation with
//! `auth_revoked`, and without a control event when the desk is paused, the
//! process stops or the client is too slow (a full queue). The stop, the
//! expiry and a due check come before any queued message, so a revoked
//! stream sends no queued message after its check is due. The client then
//! opens the stream again and reads the feed page to fill the gap.
use std::{
    collections::HashMap,
    convert::Infallible,
    future::Future,
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};

use axum::{
    Router,
    extract::{RawQuery, State},
    http::{HeaderMap, StatusCode, header},
    response::{
        IntoResponse, Response,
        sse::{Event, KeepAlive, Sse},
    },
    routing::get,
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::{DateTime, Utc};
use futures_util::{StreamExt, stream};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::{PgConnection, Row};
use tokio::{
    sync::{mpsc, watch},
    time::Instant,
};
use uuid::Uuid;

use super::artifacts::DeskArtifact;
use super::orchestrator::DeskRuntime;
use super::routes::{Gate, QueryResult, authenticated, desk_actor, query_value, respond};
use super::{DeskActor, DeskRole, invalid_request, profile, refusal};
use crate::{
    ApiError, AppState,
    auth::{AuthenticatedTransaction, TokenIssuance},
    streams::{
        auth::{DB_ACQUIRE_DEADLINE, StreamError, revalidate_identity, verify_stream},
        bus::Terminal,
    },
};

pub const FEED: &str = "/api/desk/feed";
pub const FEED_STREAM: &str = "/api/desk/feed/stream";

/// The title of the feed thread in the user's thread list.
pub const FEED_THREAD_TITLE: &str = "Desk alerts";
/// The domain text of the feed thread id digest.
const FEED_THREAD_DOMAIN: &[u8] = b"verdaxis-desk-feed-thread";

/// The most open streams of one user in one organization: a few tabs and
/// devices.
const MAX_STREAMS_PER_USER: usize = 5;
/// The most open streams of the process.
const MAX_STREAMS: usize = 1_000;
/// The messages that wait for one slow stream before it is ended.
const STREAM_QUEUE: usize = 64;

/// A feed page has 20 events unless the request names 1 to 50.
const DEFAULT_PAGE: i64 = 20;
const MAX_PAGE: i64 = 50;
/// The longest `before` value that is read.
const MAX_CURSOR_CHARS: usize = 200;
/// The text before the `seq` in a decoded feed cursor.
const CURSOR_PREFIX: &str = "seq:";

/// How often an open stream checks the account, the organization, the role
/// and the pause.
const CHECK_INTERVAL: Duration = Duration::from_secs(30);
/// How often an idle stream sends a comment, so proxies keep it open.
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(20);

// ---- the hub ---------------------------------------------------------------------

/// One message of a user's live feed. The JSON values are the event and the
/// proposal exactly as the feed page and the proposal routes show them.
#[derive(Clone, Debug, PartialEq)]
pub enum FeedMessage {
    ProactiveCard {
        event: Value,
    },
    ExecutionReceipt {
        event: Value,
    },
    ProposalUpdated {
        proposal: Value,
    },
    /// Ephemeral instruction to discard a previously priced pair. No price,
    /// provider identity or cause of the invalidation belongs on the stream.
    SpreadUnavailable {
        watch_id: Uuid,
    },
    /// Refresh a visible comparison. Never a feed row or a notification.
    SpreadChanged {
        watch_id: Uuid,
    },
}

impl FeedMessage {
    /// The SSE event name.
    pub fn event_name(&self) -> &'static str {
        match self {
            Self::ProactiveCard { .. } => "proactive_card",
            Self::ExecutionReceipt { .. } => "execution_receipt",
            Self::ProposalUpdated { .. } => "proposal_updated",
            Self::SpreadUnavailable { .. } => "spread_unavailable",
            Self::SpreadChanged { .. } => "spread_changed",
        }
    }

    /// SSE data for the named event.
    pub fn data(&self) -> Value {
        match self {
            Self::ProactiveCard { event } | Self::ExecutionReceipt { event } => {
                json!({"event": event})
            }
            Self::ProposalUpdated { proposal } => json!({"proposal": proposal}),
            Self::SpreadUnavailable { watch_id } | Self::SpreadChanged { watch_id } => {
                json!({"watch_id": watch_id})
            }
        }
    }

    fn into_event(self) -> Event {
        Event::default()
            .event(self.event_name())
            .data(self.data().to_string())
    }
}

/// The owner of a live feed: one user in one organization. A user who moves
/// to another organization gets nothing of the new one on streams that were
/// admitted for the old one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct FeedScope {
    pub user_id: Uuid,
    pub organization_id: Uuid,
}

impl FeedScope {
    /// The feed of the actor's user in the actor's organization.
    pub fn of(actor: &DeskActor) -> Self {
        Self {
            user_id: actor.user_id,
            organization_id: actor.organization_id,
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct HubLimits {
    per_user: usize,
    total: usize,
    queue: usize,
}

#[derive(Default)]
struct Registry {
    scopes: HashMap<FeedScope, HashMap<u64, mpsc::Sender<FeedMessage>>>,
    count: usize,
    next_id: u64,
}

struct HubInner {
    limits: HubLimits,
    registry: Mutex<Registry>,
}

impl HubInner {
    fn lock(&self) -> MutexGuard<'_, Registry> {
        self.registry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// The fan-out of the live feed by [`FeedScope`]. Clones share one
/// registry. Publishing never waits: a stream whose queue is full is ended.
#[derive(Clone)]
pub struct FeedHub {
    inner: Arc<HubInner>,
}

impl Default for FeedHub {
    fn default() -> Self {
        Self::with_limits(HubLimits {
            per_user: MAX_STREAMS_PER_USER,
            total: MAX_STREAMS,
            queue: STREAM_QUEUE,
        })
    }
}

impl FeedHub {
    fn with_limits(limits: HubLimits) -> Self {
        Self {
            inner: Arc::new(HubInner {
                limits,
                registry: Mutex::new(Registry::default()),
            }),
        }
    }

    /// Send `message` to every open stream of `scope`: the user and the
    /// organization that own the event. A stream whose queue is full or
    /// closed is removed; it ends after its queued messages.
    pub fn publish(&self, scope: FeedScope, message: FeedMessage) {
        let mut guard = self.inner.lock();
        let registry = &mut *guard;
        let Some(streams) = registry.scopes.get_mut(&scope) else {
            return;
        };
        let before = streams.len();
        streams.retain(|_, sender| {
            // Repricing is a hint. Leave at least half the queue for
            // withdrawals, receipts and alerts when a reader falls behind.
            if matches!(message, FeedMessage::SpreadChanged { .. })
                && sender.capacity() <= sender.max_capacity().div_ceil(2)
            {
                return !sender.is_closed();
            }
            sender.try_send(message.clone()).is_ok()
        });
        let removed = before - streams.len();
        if streams.is_empty() {
            registry.scopes.remove(&scope);
        }
        registry.count -= removed;
    }

    /// A new stream of `scope`, the admitted user and organization, or
    /// `None` at the scope's or the process's limit.
    pub fn subscribe(&self, scope: FeedScope) -> Option<FeedSubscription> {
        let limits = self.inner.limits;
        let mut guard = self.inner.lock();
        let registry = &mut *guard;
        let open_for_scope = registry.scopes.get(&scope).map_or(0, HashMap::len);
        if registry.count >= limits.total || open_for_scope >= limits.per_user {
            return None;
        }
        let id = registry.next_id.checked_add(1)?;
        registry.next_id = id;
        let (sender, receiver) = mpsc::channel(limits.queue);
        registry.scopes.entry(scope).or_default().insert(id, sender);
        registry.count += 1;
        drop(guard);
        Some(FeedSubscription {
            receiver,
            registration: Registration {
                inner: self.inner.clone(),
                scope,
                id,
            },
        })
    }

    /// The open streams of the process.
    pub fn subscriber_count(&self) -> usize {
        self.inner.lock().count
    }
}

/// One open stream. Dropping it removes its registration.
pub struct FeedSubscription {
    // Fields drop in declaration order: the queue before the registration.
    receiver: mpsc::Receiver<FeedMessage>,
    registration: Registration,
}

impl FeedSubscription {
    /// The next message, or `None` after the hub removed this stream and its
    /// queued messages were read.
    pub async fn recv(&mut self) -> Option<FeedMessage> {
        self.receiver.recv().await
    }

    /// The user and organization of this stream.
    pub fn scope(&self) -> FeedScope {
        self.registration.scope
    }
}

struct Registration {
    inner: Arc<HubInner>,
    scope: FeedScope,
    id: u64,
}

impl Drop for Registration {
    fn drop(&mut self) {
        let mut guard = self.inner.lock();
        let registry = &mut *guard;
        let Some(streams) = registry.scopes.get_mut(&self.scope) else {
            return;
        };
        let removed = streams.remove(&self.id).is_some();
        if streams.is_empty() {
            registry.scopes.remove(&self.scope);
        }
        if removed {
            registry.count -= 1;
        }
    }
}

// ---- stored feed events ------------------------------------------------------------

/// The kind of a stored feed event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FeedEventKind {
    /// A proactive card: `desk_events.kind = 'proactive_card'`.
    ProactiveCard,
    /// An order that a mandate placed: `desk_events.kind = 'system_event'`.
    ExecutionReceipt,
}

impl FeedEventKind {
    fn event_kind(self) -> &'static str {
        match self {
            Self::ProactiveCard => "proactive_card",
            Self::ExecutionReceipt => "system_event",
        }
    }
}

/// The JSON of one event `e` as the feed and the client read it.
const FEED_EVENT_JSON: &str = "jsonb_build_object('id', e.id, 'thread_id', e.thread_id, \
     'seq', e.seq, 'kind', e.kind, 'mode', e.mode, 'client_turn_id', e.client_turn_id, \
     'content', e.content, 'artifacts', e.artifacts, 'model_id', e.model_id, \
     'created_at', e.created_at)";

/// The id of the feed thread of one user in one organization: the first 16
/// bytes of SHA-256 over a domain text, a zero byte, the user id and the
/// organization id, marked as a version 8 RFC 4122 UUID. The same user and
/// organization always give the same thread, so no lookup is needed.
pub fn feed_thread_id(user_id: Uuid, organization_id: Uuid) -> Uuid {
    let mut hasher = Sha256::new();
    hasher.update(FEED_THREAD_DOMAIN);
    hasher.update([0_u8]);
    hasher.update(user_id.as_bytes());
    hasher.update(organization_id.as_bytes());
    let digest = hasher.finalize();
    let mut bytes = [0_u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    // Version 8 (custom) in the high nibble of byte 6, the RFC 4122 variant
    // in the two high bits of byte 8.
    bytes[6] = (bytes[6] & 0x0f) | 0x80;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    Uuid::from_bytes(bytes)
}

/// Create the actor's feed thread when it is absent, lock it until the
/// caller's transaction ends and return its id. The lock orders the events
/// and the proposals that the caller then stores in the thread.
pub async fn ensure_feed_thread(
    conn: &mut PgConnection,
    actor: &DeskActor,
) -> Result<Uuid, ApiError> {
    let thread_id = feed_thread_id(actor.user_id, actor.organization_id);
    sqlx::query(
        "INSERT INTO public.desk_threads (id, user_id, organization_id, title) \
         VALUES ($1, $2, $3, $4) ON CONFLICT (id) DO NOTHING",
    )
    .bind(thread_id)
    .bind(actor.user_id)
    .bind(actor.organization_id)
    .bind(FEED_THREAD_TITLE)
    .execute(&mut *conn)
    .await
    .map_err(|_| ApiError::database())?;
    let locked: Option<Uuid> = sqlx::query_scalar(
        "SELECT id FROM public.desk_threads \
         WHERE id = $1 AND user_id = $2 AND organization_id = $3 FOR UPDATE",
    )
    .bind(thread_id)
    .bind(actor.user_id)
    .bind(actor.organization_id)
    .fetch_optional(&mut *conn)
    .await
    .map_err(|_| ApiError::database())?;
    // The id is a digest of the owner, so another owner cannot hold it.
    locked.ok_or_else(ApiError::internal)
}

/// Store one feed event of the actor in the caller's READ WRITE transaction
/// and return its JSON as the feed shows it. The caller publishes the event
/// on [`FeedHub`] only after its commit.
pub async fn append_feed_event(
    conn: &mut PgConnection,
    actor: &DeskActor,
    kind: FeedEventKind,
    text: &str,
    artifacts: &[DeskArtifact],
) -> Result<Value, ApiError> {
    let thread_id = ensure_feed_thread(&mut *conn, actor).await?;
    let artifacts = serde_json::to_value(artifacts).map_err(|_| ApiError::internal())?;
    let sql = format!(
        "INSERT INTO public.desk_events AS e (id, thread_id, user_id, organization_id, seq, \
         kind, mode, content, artifacts) \
         SELECT $1, $2, $3, $4, coalesce(max(seq), 0) + 1, $5, 'proactive', $6, $7 \
         FROM public.desk_events WHERE thread_id = $2 RETURNING {FEED_EVENT_JSON}"
    );
    let stored: Value = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(Uuid::new_v4())
        .bind(thread_id)
        .bind(actor.user_id)
        .bind(actor.organization_id)
        .bind(kind.event_kind())
        .bind(json!({"text": text}))
        .bind(&artifacts)
        .fetch_one(&mut *conn)
        .await
        .map_err(|_| ApiError::database())?;
    sqlx::query("UPDATE public.desk_threads SET updated_at = now() WHERE id = $1")
        .bind(thread_id)
        .execute(&mut *conn)
        .await
        .map_err(|_| ApiError::database())?;
    Ok(stored)
}

// ---- the feed page -----------------------------------------------------------------

/// The position after which the next page starts: the `seq` of the last
/// row of a page in the feed thread. The client treats it as opaque text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FeedCursor {
    seq: i32,
}

impl FeedCursor {
    /// Base64url of `seq:<seq>`.
    fn encode(self) -> String {
        URL_SAFE_NO_PAD.encode(format!("{CURSOR_PREFIX}{}", self.seq))
    }

    /// A cursor of [`Self::encode`] with a positive `seq`.
    fn parse(text: &str) -> Option<Self> {
        if text.is_empty() || text.len() > MAX_CURSOR_CHARS {
            return None;
        }
        let decoded = String::from_utf8(URL_SAFE_NO_PAD.decode(text).ok()?).ok()?;
        let seq: i32 = decoded.strip_prefix(CURSOR_PREFIX)?.parse().ok()?;
        (seq > 0).then_some(Self { seq })
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct FeedQuery {
    /// Notifications can target an event older than the first page.
    event_id: Option<Uuid>,
    before: Option<String>,
    limit: Option<i64>,
}

pub fn user_routes() -> Router<DeskRuntime> {
    Router::new()
        .route(FEED, get(read_feed))
        .route(FEED_STREAM, get(feed_stream))
        .route(super::alert_price::PATH, get(super::alert_price::check))
}

async fn read_feed(
    State(runtime): State<DeskRuntime>,
    query: QueryResult<FeedQuery>,
    headers: HeaderMap,
) -> Response {
    let query = query_value(query);
    let result = authenticated(
        &runtime,
        &headers,
        "GET",
        FEED,
        Gate::ActiveTrader,
        move |tx| Box::pin(read_feed_in(tx, query)),
    )
    .await;
    respond(result)
}

async fn read_feed_in(
    tx: &mut AuthenticatedTransaction<'_>,
    query: Result<FeedQuery, ApiError>,
) -> Result<Value, ApiError> {
    let actor = desk_actor(tx)?;
    let query = query?;
    let limit = query.limit.unwrap_or(DEFAULT_PAGE);
    if !(1..=MAX_PAGE).contains(&limit) {
        return Err(invalid_request("Use a limit from 1 to 50."));
    }
    if query.event_id.is_some() && query.before.is_some() {
        return Err(invalid_request("Use either an event ID or a page cursor."));
    }
    let cursor = match query.before.as_deref() {
        None => None,
        Some(text) => Some(
            FeedCursor::parse(text)
                .ok_or_else(|| invalid_request("The feed cursor is invalid."))?,
        ),
    };
    // The targeted read uses the event primary key. For a page, keep ownership
    // as one filter so a generic plan can scan (thread_id, seq) in order.
    // Treating thread and user as independent index keys can instead build a
    // bitmap and sort an entire feed. All eligibility checks precede LIMIT.
    let position = if query.event_id.is_some() {
        "e.user_id = $2 AND e.organization_id = $3 AND e.id = $4"
    } else {
        "CASE WHEN e.user_id = $2 THEN e.organization_id = $3 ELSE false END AND e.seq <= $4"
    };
    // Every feed event of the user in this organization is in one thread,
    // whose row lock orders its `seq`.
    let sql = format!(
        "SELECT {FEED_EVENT_JSON} AS event, e.seq FROM public.desk_events e \
         WHERE e.thread_id = $1 AND {position} \
         AND e.mode = 'proactive' AND e.kind IN ('proactive_card', 'system_event') \
         ORDER BY e.seq DESC LIMIT $5"
    );
    // One row more than the page tells whether an older page exists.
    let thread_id = feed_thread_id(actor.user_id, actor.organization_id);
    let statement = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(thread_id)
        .bind(actor.user_id)
        .bind(actor.organization_id);
    let rows = match query.event_id {
        Some(id) => statement.bind(id),
        // Parsed cursors are positive. The inclusive bound also admits the
        // final possible integer sequence number on the newest page.
        None => statement.bind(cursor.map_or(i32::MAX, |cursor| cursor.seq - 1)),
    }
    .bind(limit + 1)
    .fetch_all(tx.connection())
    .await
    .map_err(|_| ApiError::database())?;
    let page_size = usize::try_from(limit).map_err(|_| ApiError::internal())?;
    let mut items = Vec::with_capacity(page_size);
    let mut last = None;
    for row in rows.iter().take(page_size) {
        let read = |_| ApiError::database();
        items.push(row.try_get::<Value, _>("event").map_err(read)?);
        last = Some(FeedCursor {
            seq: row.try_get("seq").map_err(read)?,
        });
    }
    super::orchestrator::refresh_event_cards(tx.connection(), &actor, thread_id, &mut items)
        .await?;
    let next_cursor = if rows.len() > page_size {
        last.map(FeedCursor::encode)
    } else {
        None
    };
    Ok(json!({"items": items, "next_cursor": next_cursor}))
}

// ---- the live stream ---------------------------------------------------------------

/// A verified stream credential: the stream token's organization, or `None`
/// for a bearer token, whose organization is the user's current one.
#[derive(Clone, Copy, Debug)]
struct StreamIdentity {
    user_id: Uuid,
    organization_id: Option<Uuid>,
    issuance: TokenIssuance,
    expires_at: DateTime<Utc>,
}

/// Why a stream is refused at its start or ended later.
#[derive(Clone, Debug, PartialEq, Eq)]
enum StreamRefusal {
    Token(StreamError),
    TraderRequired,
    OrganizationRequired,
    Paused(String),
}

impl StreamRefusal {
    /// The HTTP refusal before any header.
    fn into_response(self) -> Response {
        let error = match self {
            Self::Token(error) => {
                let status =
                    StatusCode::from_u16(error.status()).unwrap_or(StatusCode::UNAUTHORIZED);
                refusal(status, error.code(), "The stream credential was refused.")
            }
            Self::TraderRequired => refusal(
                StatusCode::FORBIDDEN,
                "TRADER_REQUIRED",
                "Buyer or supplier access is required.",
            ),
            Self::OrganizationRequired => refusal(
                StatusCode::FORBIDDEN,
                "ORGANIZATION_REQUIRED",
                "An organization is required to use the desk.",
            ),
            Self::Paused(reason) => {
                let mut paused = refusal(StatusCode::LOCKED, "DESK_PAUSED", "The desk is paused.");
                paused.detail["reason"] = json!(reason);
                paused
            }
        };
        error.into_response()
    }

    /// The control event that ends an open stream; a pause ends it without one.
    fn terminal(&self) -> Option<Terminal> {
        match self {
            Self::Token(StreamError::AuthorizationUnavailable) => {
                Some(Terminal::AuthorizationUnavailable)
            }
            Self::Token(_) | Self::TraderRequired | Self::OrganizationRequired => {
                Some(Terminal::AuthRevoked)
            }
            Self::Paused(_) => None,
        }
    }
}

fn stream_unavailable(code: &str, message: &str) -> Response {
    refusal(StatusCode::SERVICE_UNAVAILABLE, code, message).into_response()
}

/// The last `stream_token` of the query, if any.
fn stream_token(query: Option<&str>) -> Option<String> {
    url::form_urlencoded::parse(query.unwrap_or_default().as_bytes())
        .filter(|(name, _)| name == "stream_token")
        .map(|(_, value)| value.into_owned())
        .last()
}

/// The current account, organization, role and pause of a stream: the same
/// rules as the market streams, plus the desk role and the desk pause.
async fn check_access(
    app: &AppState,
    identity: &StreamIdentity,
) -> Result<DeskActor, StreamRefusal> {
    let unavailable = StreamRefusal::Token(StreamError::AuthorizationUnavailable);
    let mut connection = tokio::time::timeout(DB_ACQUIRE_DEADLINE, app.pools.read.acquire())
        .await
        .map_err(|_| unavailable.clone())?
        .map_err(|_| unavailable.clone())?;
    let row =
        sqlx::query("SELECT role::text AS role, organization_id FROM public.users WHERE id = $1")
            .bind(identity.user_id)
            .fetch_optional(&mut *connection)
            .await
            .map_err(|_| unavailable.clone())?
            .ok_or(StreamRefusal::Token(StreamError::TokenInvalid))?;
    let role: Option<String> = row.try_get("role").map_err(|_| unavailable.clone())?;
    let current_organization: Option<Uuid> = row
        .try_get("organization_id")
        .map_err(|_| unavailable.clone())?;
    let organization_id = identity
        .organization_id
        .or(current_organization)
        .ok_or(StreamRefusal::OrganizationRequired)?;
    revalidate_identity(
        &mut connection,
        identity.user_id,
        organization_id,
        identity.issuance,
    )
    .await
    .map_err(StreamRefusal::Token)?;
    let role = DeskRole::from_user_role(role.as_deref()).ok_or(StreamRefusal::TraderRequired)?;
    // The reminder-only stream is for buyers, including on each authorization refresh.
    if !app.config.phase2.desk.proactive_enabled && role != DeskRole::Buyer {
        return Err(StreamRefusal::TraderRequired);
    }
    let paused = profile::pause_reason(&mut connection, identity.user_id, organization_id)
        .await
        .map_err(|_| unavailable)?;
    if let Some(reason) = paused {
        return Err(StreamRefusal::Paused(reason));
    }
    Ok(DeskActor {
        user_id: identity.user_id,
        organization_id,
        role,
    })
}

/// The admission order: the desk and its proactive switch, the credential,
/// the current account and desk state, then a hub slot.
async fn feed_stream(
    State(runtime): State<DeskRuntime>,
    RawQuery(query): RawQuery,
    headers: HeaderMap,
) -> Response {
    let app = runtime.app.clone();
    let Some(settings) = app.phase2.as_ref() else {
        return stream_unavailable("DESK_UNAVAILABLE", "The desk is unavailable.");
    };
    if !app.config.phase2.desk.proactive_enabled && !app.config.phase2.desk.watches_enabled {
        return stream_unavailable("DESK_PROACTIVE_OFF", "The proactive desk is off.");
    }
    if app.shutdown.is_stopping() {
        return stream_unavailable("DESK_UNAVAILABLE", "The desk is unavailable.");
    }
    let now = Utc::now();
    let identity = if headers.contains_key(header::AUTHORIZATION) {
        let access = match super::routes::verify_access(&runtime, &headers) {
            Ok(access) => access,
            Err(refused) => return *refused,
        };
        StreamIdentity {
            user_id: access.subject,
            organization_id: None,
            issuance: TokenIssuance {
                issued_at: access.issued_at,
                out_of_range: access.issuance_out_of_range,
            },
            expires_at: access.expires_at,
        }
    } else {
        let token = stream_token(query.as_deref()).unwrap_or_default();
        match verify_stream(&token, &settings.verification, &app.config.environment, now) {
            Ok(principal) => StreamIdentity {
                user_id: principal.user_id(),
                organization_id: Some(principal.organization_id()),
                issuance: principal.issuance(),
                expires_at: principal.expires_at(),
            },
            Err(error) => return StreamRefusal::Token(error).into_response(),
        }
    };
    let actor = match check_access(&app, &identity).await {
        Ok(actor) => actor,
        Err(refused) => return refused.into_response(),
    };
    // A stream token names its organization; a bearer stream keeps the one
    // it was admitted with, so a move to another organization ends it.
    let identity = StreamIdentity {
        organization_id: Some(actor.organization_id),
        ..identity
    };
    let Some(subscription) = app.desk_feed.subscribe(FeedScope::of(&actor)) else {
        return stream_unavailable("DESK_FEED_CAPACITY", "Too many feed streams are open.");
    };
    let remaining = (identity.expires_at - Utc::now())
        .to_std()
        .unwrap_or(Duration::ZERO);
    let body = FeedStream {
        shutdown: app.shutdown.signal(),
        access: LiveAccess { app, identity },
        subscription,
        expires_at: Instant::now() + remaining,
        next_check: Instant::now() + CHECK_INTERVAL,
        finished: false,
    };
    // A proxy can hold the response head until the first byte of the body. The
    // app stops waiting before the first keepalive, so a quiet stream would
    // never open there. This comment opens it at once.
    let opening = stream::once(async { Ok::<_, Infallible>(Event::default().comment("open")) });
    let events = opening.chain(stream::unfold(body, |mut body| async move {
        body.next().await.map(|event| (Ok(event), body))
    }));
    let keep_alive = KeepAlive::new()
        .interval(KEEPALIVE_INTERVAL)
        .text("keepalive");
    let mut response = Sse::new(events).keep_alive(keep_alive).into_response();
    let response_headers = response.headers_mut();
    response_headers.insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-cache"),
    );
    response_headers.insert("x-accel-buffering", header::HeaderValue::from_static("no"));
    response
}

/// The periodic access check of an open stream. The live check reads the
/// database; a unit test can stand in for it.
trait AccessCheck: Send + Sync {
    /// `Ok` while the stream may stay open.
    fn check(&self) -> impl Future<Output = Result<(), StreamRefusal>> + Send;
}

/// The access check of the admitted identity against the database.
struct LiveAccess {
    app: AppState,
    identity: StreamIdentity,
}

impl AccessCheck for LiveAccess {
    async fn check(&self) -> Result<(), StreamRefusal> {
        check_access(&self.app, &self.identity).await.map(|_| ())
    }
}

/// What an open stream does next.
#[derive(Debug, PartialEq)]
enum Step {
    /// Send one live message.
    Send(FeedMessage),
    /// Send this control event, then end.
    Terminal(Terminal),
    /// End without a control event.
    End,
}

/// One open stream. It owns its hub subscription, so dropping the body (the
/// client went away) releases the slot.
struct FeedStream<A> {
    access: A,
    subscription: FeedSubscription,
    shutdown: watch::Receiver<bool>,
    /// The signed expiry of the credential.
    expires_at: Instant,
    next_check: Instant,
    finished: bool,
}

impl<A: AccessCheck> FeedStream<A> {
    /// The next event, or `None` when the stream ends.
    async fn next(&mut self) -> Option<Event> {
        if self.finished {
            return None;
        }
        match self.next_step().await {
            Step::Send(message) => Some(message.into_event()),
            Step::Terminal(terminal) => {
                self.finished = true;
                Some(terminal.into_event())
            }
            Step::End => {
                self.finished = true;
                None
            }
        }
    }

    /// The branches are polled in order: the process stop, the signed
    /// expiry and a due access check all come before a queued message. A
    /// backlog therefore cannot delay a check that is due, and a refused
    /// check ends the stream before any queued proposal or receipt is sent.
    async fn next_step(&mut self) -> Step {
        loop {
            // A timer whose deadline has just passed can report ready only on
            // a later poll, so a biased select alone could still send a
            // queued message first. The deadlines are compared here; the
            // select below only waits for the next one.
            if *self.shutdown.borrow() {
                return Step::End;
            }
            let now = Instant::now();
            if now >= self.expires_at {
                return Step::Terminal(Terminal::AuthExpired);
            }
            if now >= self.next_check {
                match self.access.check().await {
                    Ok(()) => self.next_check = Instant::now() + CHECK_INTERVAL,
                    Err(refused) => return refused.terminal().map_or(Step::End, Step::Terminal),
                }
                continue;
            }
            tokio::select! {
                biased;
                () = crate::runtime::shutdown::stopped(&mut self.shutdown) => return Step::End,
                () = tokio::time::sleep_until(self.expires_at) => {
                    return Step::Terminal(Terminal::AuthExpired);
                }
                // The loop runs the check that is due now.
                () = tokio::time::sleep_until(self.next_check) => {}
                // `None`: the hub removed this stream because its queue was full.
                message = self.subscription.recv() => {
                    return message.map_or(Step::End, Step::Send);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn small_hub(per_user: usize, total: usize, queue: usize) -> FeedHub {
        FeedHub::with_limits(HubLimits {
            per_user,
            total,
            queue,
        })
    }

    fn card(n: u64) -> FeedMessage {
        FeedMessage::ProactiveCard {
            event: json!({"id": n}),
        }
    }

    fn scope(user: u128, organization: u128) -> FeedScope {
        FeedScope {
            user_id: Uuid::from_u128(user),
            organization_id: Uuid::from_u128(organization),
        }
    }

    #[tokio::test]
    async fn messages_reach_only_the_streams_of_their_user() {
        let hub = FeedHub::default();
        let alice = scope(1, 10);
        let bob = scope(2, 10);
        let mut first = hub.subscribe(alice).unwrap();
        let mut second = hub.subscribe(alice).unwrap();
        let mut other = hub.subscribe(bob).unwrap();
        assert_eq!(first.scope(), alice);
        hub.publish(alice, card(7));
        assert_eq!(first.recv().await, Some(card(7)));
        assert_eq!(second.recv().await, Some(card(7)));
        let proposal = FeedMessage::ProposalUpdated {
            proposal: json!({"id": "p", "status": "confirmed"}),
        };
        hub.publish(bob, proposal.clone());
        assert_eq!(other.recv().await, Some(proposal));
        assert!(first.receiver.try_recv().is_err());
        hub.publish(scope(3, 10), card(1));
        assert_eq!(hub.subscriber_count(), 3);
    }

    #[tokio::test]
    async fn a_stream_admitted_for_one_organization_gets_nothing_of_another() {
        let hub = FeedHub::default();
        let in_a = scope(1, 10);
        let in_b = scope(1, 20);
        let mut stream_a = hub.subscribe(in_a).unwrap();
        hub.publish(in_b, card(9));
        assert!(stream_a.receiver.try_recv().is_err());
        let mut stream_b = hub.subscribe(in_b).unwrap();
        hub.publish(in_b, card(8));
        assert_eq!(stream_b.recv().await, Some(card(8)));
        assert!(stream_a.receiver.try_recv().is_err());
        hub.publish(in_a, card(7));
        assert_eq!(stream_a.recv().await, Some(card(7)));
    }

    #[test]
    fn streams_are_bounded_per_user_and_per_process_and_released_on_drop() {
        let hub = small_hub(2, 3, 4);
        let alice = scope(1, 10);
        let bob = scope(2, 10);
        let first = hub.subscribe(alice).unwrap();
        let _second = hub.subscribe(alice).unwrap();
        assert!(hub.subscribe(alice).is_none());
        let _third = hub.subscribe(bob).unwrap();
        assert!(hub.subscribe(scope(9, 10)).is_none());
        assert_eq!(hub.subscriber_count(), 3);
        drop(first);
        assert_eq!(hub.subscriber_count(), 2);
        assert!(hub.subscribe(alice).is_some());
    }

    #[tokio::test]
    async fn a_full_queue_ends_the_slow_stream_after_its_queued_messages() {
        let hub = small_hub(5, 10, 2);
        let user = scope(1, 10);
        let mut slow = hub.subscribe(user).unwrap();
        for n in 0..3 {
            hub.publish(user, card(n));
        }
        assert_eq!(hub.subscriber_count(), 0);
        assert_eq!(slow.recv().await, Some(card(0)));
        assert_eq!(slow.recv().await, Some(card(1)));
        assert_eq!(slow.recv().await, None);
        drop(slow);
        assert_eq!(hub.subscriber_count(), 0);
    }

    #[test]
    fn messages_use_the_event_names_and_data_of_the_contract() {
        let event = json!({"id": "e"});
        let receipt = FeedMessage::ExecutionReceipt {
            event: event.clone(),
        };
        assert_eq!(receipt.event_name(), "execution_receipt");
        assert_eq!(receipt.data(), json!({"event": event}));
        assert_eq!(card(1).event_name(), "proactive_card");
        let updated = FeedMessage::ProposalUpdated {
            proposal: json!({"id": "p"}),
        };
        assert_eq!(updated.event_name(), "proposal_updated");
        assert_eq!(updated.data(), json!({"proposal": {"id": "p"}}));
        let watch_id = Uuid::new_v4();
        let unavailable = FeedMessage::SpreadUnavailable { watch_id };
        assert_eq!(unavailable.event_name(), "spread_unavailable");
        assert_eq!(unavailable.data(), json!({"watch_id": watch_id}));
        let changed = FeedMessage::SpreadChanged { watch_id };
        assert_eq!(changed.event_name(), "spread_changed");
        assert_eq!(changed.data(), json!({"watch_id": watch_id}));
    }

    #[tokio::test]
    async fn repricing_bursts_leave_room_for_withdrawals_and_alerts() {
        let hub = small_hub(2, 3, 4);
        let user = scope(1, 10);
        let mut stream = hub.subscribe(user).unwrap();
        let watch_id = Uuid::new_v4();
        let change = FeedMessage::SpreadChanged { watch_id };
        let withdrawal = FeedMessage::SpreadUnavailable { watch_id };
        for _ in 0..100 {
            hub.publish(user, change.clone());
        }
        hub.publish(user, withdrawal.clone());
        hub.publish(user, card(1));
        assert_eq!(hub.subscriber_count(), 1);
        for item in [change.clone(), change, withdrawal, card(1)] {
            assert_eq!(stream.receiver.try_recv().unwrap(), item);
        }
        assert!(stream.receiver.try_recv().is_err());
    }

    #[test]
    fn cursors_round_trip_and_bad_cursors_are_refused() {
        let cursor = FeedCursor { seq: 42 };
        let text = cursor.encode();
        assert!(
            text.chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        );
        assert_eq!(FeedCursor::parse(&text), Some(cursor));
        let encode = |raw: &str| URL_SAFE_NO_PAD.encode(raw);
        let too_long = "a".repeat(201);
        let bad = [
            String::new(),
            "not a cursor".to_owned(),
            "2026-12-04T08:00:00Z".to_owned(),
            encode("seq:0"),
            encode("seq:-3"),
            encode("seq:abc"),
            encode("42"),
            too_long,
        ];
        for text in &bad {
            assert_eq!(FeedCursor::parse(text), None, "{text}");
        }
    }

    /// An access check with a fixed answer.
    struct FixedAccess(Result<(), StreamRefusal>);

    impl AccessCheck for FixedAccess {
        async fn check(&self) -> Result<(), StreamRefusal> {
            self.0.clone()
        }
    }

    /// A stream with three queued cards whose access check is due now.
    fn backlogged_stream(
        access: Result<(), StreamRefusal>,
    ) -> (FeedStream<FixedAccess>, watch::Sender<bool>) {
        let hub = FeedHub::default();
        let owner = scope(1, 10);
        let subscription = hub.subscribe(owner).unwrap();
        for n in 0..3 {
            hub.publish(owner, card(n));
        }
        let (stop, shutdown) = watch::channel(false);
        let now = Instant::now();
        let stream = FeedStream {
            access: FixedAccess(access),
            subscription,
            shutdown,
            expires_at: now + Duration::from_secs(600),
            next_check: now,
            finished: false,
        };
        (stream, stop)
    }

    #[tokio::test]
    async fn a_due_check_ends_a_revoked_stream_before_its_queued_messages() {
        let revoked = Err(StreamRefusal::Token(StreamError::TokenInvalid));
        let (mut stream, _stop) = backlogged_stream(revoked);
        assert_eq!(
            stream.next_step().await,
            Step::Terminal(Terminal::AuthRevoked)
        );
        let (mut stream, _stop) =
            backlogged_stream(Err(StreamRefusal::Token(StreamError::TokenInvalid)));
        assert!(stream.next().await.is_some());
        assert!(stream.finished);
        assert!(stream.next().await.is_none());
        // A pause ends the stream without an event and without the backlog.
        let (mut paused, _stop) = backlogged_stream(Err(StreamRefusal::Paused("ops".into())));
        assert_eq!(paused.next_step().await, Step::End);
    }

    #[tokio::test]
    async fn a_passed_check_lets_the_queued_messages_through_in_order() {
        let (mut stream, _stop) = backlogged_stream(Ok(()));
        for n in 0..3 {
            assert_eq!(stream.next_step().await, Step::Send(card(n)));
        }
        assert!(stream.next_check > Instant::now());
    }

    #[test]
    fn the_feed_thread_id_is_stable_per_user_and_organization() {
        let user = Uuid::from_u128(1);
        let organization = Uuid::from_u128(2);
        let id = feed_thread_id(user, organization);
        assert_eq!(id, feed_thread_id(user, organization));
        assert_ne!(id, feed_thread_id(organization, user));
        assert_ne!(id, feed_thread_id(user, Uuid::from_u128(3)));
        let bytes = id.as_bytes();
        assert_eq!(bytes[6] >> 4, 8);
        assert_eq!(bytes[8] >> 6, 0b10);
    }

    #[test]
    fn only_the_last_stream_token_of_the_query_is_read() {
        assert_eq!(stream_token(None), None);
        assert_eq!(
            stream_token(Some("stream_token=a&x=1&stream_token=b%2Bc")),
            Some("b+c".to_owned())
        );
    }

    #[test]
    fn a_revocation_ends_the_stream_with_auth_revoked_and_a_pause_without_an_event() {
        assert_eq!(
            StreamRefusal::Token(StreamError::TokenInvalid).terminal(),
            Some(Terminal::AuthRevoked)
        );
        assert_eq!(
            StreamRefusal::TraderRequired.terminal(),
            Some(Terminal::AuthRevoked)
        );
        assert_eq!(
            StreamRefusal::Token(StreamError::AuthorizationUnavailable).terminal(),
            Some(Terminal::AuthorizationUnavailable)
        );
        assert_eq!(StreamRefusal::Paused("ops".to_owned()).terminal(), None);
        assert_eq!(Terminal::AuthExpired.event_name(), "auth_expired");
    }
}
