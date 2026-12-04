//! Turn one open buyer draft into an order through the present order command.
//!
//! The user's click is the only caller. The confirm runs in this order:
//!
//! 1. Before any lock: authentication, role and a read of the draft without a
//!    lock, with the ownership filter. A draft of another user gives 404 here.
//!    For a draft that may get a new order, the demo-market check follows; it
//!    takes its own read admission permit.
//!    Then one place of the user's confirms and discards in flight
//!    (`draft_user_limit`); a user at the limit gets 429 at once. The place
//!    ends when the confirm's work ends, in the spawned task too.
//! 2. The user's turn (`draft_user_limit`): the confirm waits, with only its
//!    place, until the user's earlier confirm or discard ends (503 `DRAFT_BUSY`
//!    after 3 s), so one user holds at most one draft slot. Then one draft
//!    slot, two read admission permits and two read pool connections
//!    (`draft_lock::reserve`): one permit and one connection for the locked
//!    transaction, and one of each for the order command. If they are not
//!    free in a short time, the confirm holds nothing and gets 503.
//! 3. One transaction with the draft lock timeout locks the draft row with the
//!    ownership filter and checks its status, expiry, terms and digest. If an
//!    order holds the draft's key already, only the checks that stop a new
//!    order are skipped: step 4 must still prove that the order is the draft's.
//! 4. While the row lock is held, the order command places the order with the
//!    key `agent-draft-<draft_id>`, the reserved permit and, for every
//!    attempt, the reserved connection, by the deadline `ORDER_DEADLINE`.
//!    A confirm after a crash replays that order. The replay compares the request hash, the
//!    owner and the creator, so an order with other terms or of another user
//!    gives `DRAFT_ORDER_MISMATCH`. The command never touches `order_drafts`.
//! 5. The same transaction marks the draft `confirmed`, appends one
//!    `draft_confirmed` event and commits.
//!
//! A discard locks the same row (`draft_lock`), so a confirm and a discard of
//! one draft never both win. A second click waits for the user's turn and
//! then finds the draft confirmed.
use std::{net::IpAddr, time::Duration};

use axum::{
    http::{HeaderMap, StatusCode},
    response::Response,
};
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use sqlx::{PgConnection, Postgres, Transaction};
use tokio::time::Instant;
use uuid::Uuid;

use super::{
    audit::{self, AuditActor, AuditEvent, AuditKind},
    draft_lock::{self, DraftAction, OrderReservation},
    draft_user_limit::{self, UserRequestPlace},
    routes::{
        CONFIRM, RouteState, api_response, ensure_available, owned_draft, read_owned_draft, refusal,
    },
    tools::{CreateDraftArguments, DraftSide},
};
use crate::{
    ApiError, AppState, MarketPolicy,
    auth::{CurrentActor, VerifiedAccess},
    market_create::{AuditContext, CreateRequest, MarketErrorCode, MarketWriteError},
    routes::market_write::order_create::CreateInput,
};

/// The longest time that the order command of a confirm may run.
///
/// The confirm's locked transaction is idle while the order command runs, and
/// the read pool's `idle_in_transaction_session_timeout` (60 s,
/// `runtime/db.rs`) would end it and release the draft row lock. After this
/// deadline the command starts no attempt and sends no commit. A commit sent
/// before it ends within the command's 5 s statement timeout
/// (`MARKET_STATEMENT_TIMEOUT`). So the order commits by 40 s + 5 s = 45 s,
/// 15 s before the idle limit, and the row lock is still held then.
const ORDER_DEADLINE: Duration = Duration::from_secs(40);

/// The order idempotency key of a draft. `routes::DRAFT_ORDER_ID` reads it too.
pub fn order_key(draft_id: Uuid) -> String {
    format!("agent-draft-{draft_id}")
}

/// The request metadata that the order command stores with its audit columns.
pub(super) fn audit_context(
    peer: Option<IpAddr>,
    headers: &HeaderMap,
) -> Result<AuditContext, ApiError> {
    let header = |name: &str| headers.get(name).and_then(|value| value.to_str().ok());
    let ip = crate::runtime::http::client_ip(peer, header("x-forwarded-for"));
    let request_id = crate::runtime::logging::request_id(header("x-request-id"));
    AuditContext::new(Some(ip), Some(request_id)).map_err(|_| {
        refusal(
            StatusCode::UNPROCESSABLE_ENTITY,
            "INVALID_AGENT_REQUEST",
            "The assistant request is invalid.",
        )
    })
}

/// Confirm the draft `draft_id` for the account of `access`.
pub async fn confirm_draft(
    state: &RouteState,
    access: VerifiedAccess,
    draft_id: Uuid,
    audit: AuditContext,
    now: DateTime<Utc>,
) -> Result<Value, Response> {
    let order_access = copy_access(&access);
    let (actor, unlocked) = read_owned_draft(state, access, CONFIRM, draft_id).await?;
    let mut user_place = draft_user_limit::take_place(&state.app.agent_draft_actions, actor.id)
        .map_err(api_response)?;
    let demo_checked = may_get_new_order(&unlocked);
    if demo_checked {
        refuse_demo_market(&state.app, &unlocked, now)
            .await
            .map_err(api_response)?;
    }
    // Before the spawn: a confirm that waits for its turn holds nothing, and
    // nothing is lost if its client goes away.
    user_place.wait_for_turn().await.map_err(api_response)?;
    let confirm = LockedConfirm {
        app: state.app.clone(),
        actor,
        access: order_access,
        draft_id,
        audit,
        now,
        demo_checked,
        user_place,
    };
    // A task of its own: if the client goes away, the confirm still marks
    // the draft after its order is placed.
    let result = match tokio::spawn(confirm.run()).await {
        Ok(result) => result,
        Err(_) => Err(ApiError::internal()),
    };
    result.map_err(api_response)
}

/// An open draft without an order under its key. Only such a draft can get
/// a new order, so only it needs the demo-market check.
fn may_get_new_order(draft: &Value) -> bool {
    draft["status"] == "draft" && draft["order_id"].is_null()
}

/// Steps 2 to 5 of the confirm, for an authenticated owner.
struct LockedConfirm {
    app: AppState,
    actor: CurrentActor,
    /// The order command authenticates the account again with this access.
    access: VerifiedAccess,
    draft_id: Uuid,
    audit: AuditContext,
    now: DateTime<Utc>,
    /// True when step 1 ran the demo-market check.
    demo_checked: bool,
    /// The user's place among the confirms and discards in flight, with the
    /// user's turn. Both are given back when `run` ends.
    user_place: UserRequestPlace,
}

impl LockedConfirm {
    async fn run(self) -> Result<Value, ApiError> {
        let Self {
            app,
            actor,
            access,
            draft_id,
            audit,
            now,
            demo_checked,
            user_place: _user_place,
        } = self;
        let mut reservation = draft_lock::reserve(&app, DraftAction::Confirm).await?;
        let order_reservation = reservation.take_order().ok_or_else(ApiError::internal)?;
        let mut locked = draft_lock::begin(reservation).await?;
        let draft = owned_draft(&mut locked.tx, &actor, draft_id, true).await?;
        let checked = check_draft(&mut locked.tx, &actor, draft, &app.policy, now).await?;
        let draft = match checked {
            Checked::AlreadyConfirmed(result) => {
                locked.commit().await?;
                return Ok(result);
            }
            Checked::KeyInUse(draft) => draft,
            Checked::Open(draft) if demo_checked => draft,
            // The draft was not open in step 1, so the demo check did not run.
            Checked::Open(_) => return Err(changed()),
        };
        let order = OrderCall {
            access,
            audit,
            now,
            reserved: order_reservation,
        };
        let placed = place_order(&app, order, &draft, draft_id).await?;
        let result = record_confirmation(&mut locked.tx, &actor, &draft, draft_id, &placed).await?;
        locked.commit().await?;
        Ok(result)
    }
}

enum Checked {
    AlreadyConfirmed(Value),
    /// An order holds the draft's key, but no request has marked the draft.
    /// The order is not trusted yet: the order command's replay must prove
    /// that it has the draft's terms, owner and creator.
    KeyInUse(Value),
    Open(Value),
}

/// Step 3, under the row lock: status, not paused, terms and digest.
///
/// A confirmed draft gives its stored result, also to a paused user: the
/// repeated confirm places nothing. A retry after a crash between the order
/// and the mark finds an order under the draft's key. The pause, status,
/// terms, digest and demo checks only stop a new order, so they are skipped:
/// a draft that expired, was discarded or became unplaceable after its order
/// was placed must still be marked. The order itself is proven in step 4.
async fn check_draft(
    conn: &mut PgConnection,
    actor: &CurrentActor,
    draft: Value,
    policy: &MarketPolicy,
    now: DateTime<Utc>,
) -> Result<Checked, ApiError> {
    if draft["status"] == "confirmed" {
        let result = confirmed_result(conn, draft).await?;
        return Ok(Checked::AlreadyConfirmed(result));
    }
    // This order ID is an order of the draft's user under the draft's key.
    // It decides only which checks run: step 4 proves its terms.
    if draft["order_id"].is_string() {
        return Ok(Checked::KeyInUse(draft));
    }
    ensure_available(conn, actor).await?;
    if draft["status"] != "draft" {
        return Err(conflict("DRAFT_NOT_OPEN", "The draft is not open."));
    }
    refuse_unplaceable_terms(&draft)?;
    let draft_id = draft_id_of(&draft)?;
    let conversation_id = conversation_of(&draft)?;
    let source_seq = source_message_seq(conn, draft_id, conversation_id).await?;
    let unchanged = source_seq
        .and_then(|seq| recomputed_digest(&draft, seq, policy, now))
        .is_some_and(|digest| draft["terms_digest"] == digest);
    if !unchanged {
        return Err(changed());
    }
    Ok(Checked::Open(draft))
}

fn refuse_unplaceable_terms(draft: &Value) -> Result<(), ApiError> {
    if draft["limit_price_usd"].is_null() {
        return Err(conflict(
            "DRAFT_NO_LIMIT_PRICE",
            "The draft has no limit price.",
        ));
    }
    // An ask order needs the supplier data of a supply template, and this
    // confirm does not copy it yet, so only a bid draft can be confirmed.
    if draft["side"] != "BID" {
        return Err(conflict(
            "DRAFT_SIDE_NOT_SUPPORTED",
            "Only a bid draft can be confirmed.",
        ));
    }
    Ok(())
}

/// The draft tool keeps the source message number only in its evidence.
async fn source_message_seq(
    conn: &mut PgConnection,
    draft_id: Uuid,
    conversation_id: Uuid,
) -> Result<Option<i32>, ApiError> {
    let seq: Option<Option<i32>> = sqlx::query_scalar(
        "SELECT (payload->>'source_message_seq')::integer FROM public.agent_audit_events \
         WHERE kind='draft_created' AND conversation_id=$1 AND payload->>'draft_id'=$2 \
         ORDER BY id LIMIT 1",
    )
    .bind(conversation_id)
    .bind(draft_id.to_string())
    .fetch_optional(conn)
    .await
    .map_err(|_| ApiError::database())?;
    Ok(seq.flatten())
}

/// The digest that the draft tool computes for the stored terms, or `None`
/// when the stored terms are no longer valid draft terms.
fn recomputed_digest(
    draft: &Value,
    source_message_seq: i32,
    policy: &MarketPolicy,
    now: DateTime<Utc>,
) -> Option<String> {
    let side = match draft["side"].as_str()? {
        "BID" => DraftSide::Bid,
        "ASK" => DraftSide::Ask,
        _ => return None,
    };
    let text = |name: &str| draft[name].as_str().map(str::to_owned);
    let arguments = CreateDraftArguments {
        side,
        market_product: text("market_product")?,
        delivery_point: text("delivery_point")?,
        availability_window: text("availability_window")?,
        quantity_mt: text("quantity_mt")?,
        limit_price_usd: text("limit_price_usd"),
        expires_at: text("expires_at"),
        source_message_seq,
    };
    let terms = arguments.canonical_terms(policy, now).ok()?;
    crate::market::terms::digest_terms(&terms).ok()
}

/// A demo-only market has no executable liquidity, so no order goes there.
async fn refuse_demo_market(
    app: &AppState,
    draft: &Value,
    now: DateTime<Utc>,
) -> Result<(), ApiError> {
    let text = |name: &str| draft[name].as_str().unwrap_or_default();
    let slice = crate::mcp::prices::market_slice(
        app,
        text("market_product"),
        text("delivery_point"),
        text("availability_window"),
        now,
    )
    .await?;
    if slice["demo_status"] == "DEMO_ONLY" {
        return Err(conflict(
            "DRAFT_DEMO_MARKET",
            "The draft is for a demo-only market.",
        ));
    }
    Ok(())
}

struct PlacedOrder {
    order_id: Value,
    replayed: bool,
}

/// What the order command needs besides the draft.
struct OrderCall {
    access: VerifiedAccess,
    audit: AuditContext,
    now: DateTime<Utc>,
    /// The read admission permit and connection reserved in step 2.
    reserved: OrderReservation,
}

/// Step 4: the present order command, with its own checks and transaction.
/// It uses the reserved permit and, for every attempt, the reserved
/// connection, so it never waits for a permit or a connection under the row
/// lock. An attempt that leaves the connection unusable ends the command, and
/// the confirm answers 503. So does the passed deadline `ORDER_DEADLINE`. In
/// both cases the draft stays `draft`, and a later confirm replays the order
/// if one was placed.
async fn place_order(
    app: &AppState,
    order: OrderCall,
    draft: &Value,
    draft_id: Uuid,
) -> Result<PlacedOrder, ApiError> {
    let settings = app.market_write.as_ref().ok_or_else(order_unavailable)?;
    let body = order_body(draft, &app.policy)?;
    let input = CreateInput::parse(body, order.now).map_err(order_refused)?;
    let request = CreateRequest {
        input,
        context: None,
        raw_key: Some(order_key(draft_id)),
        audit: order.audit,
        settings: settings.create(),
        now: order.now,
    };
    let deadline = Instant::now() + ORDER_DEADLINE;
    let dispatch = crate::market_create::dispatch_with_permit(
        app.clone(),
        order.access,
        request,
        order.reserved.permit,
        order.reserved.connection,
        deadline,
    );
    let committed = dispatch.await.map_err(order_refused)?;
    Ok(PlacedOrder {
        order_id: committed.response_body["id"].clone(),
        replayed: committed.replayed,
    })
}

/// The order request body: the draft's terms, anonymous like every order.
fn order_body(draft: &Value, policy: &MarketPolicy) -> Result<Value, ApiError> {
    let product = policy
        .products
        .iter()
        .find(|product| draft["market_product"] == product.code.as_str())
        .ok_or_else(changed)?;
    let point = policy
        .points
        .iter()
        .find(|point| draft["delivery_point"] == point.name.as_str())
        .ok_or_else(changed)?;
    let mut body = json!({
        "side": draft["side"],
        "product_id": product.id,
        "delivery_point_id": point.id,
        "quantity_mt": draft["quantity_mt"],
        "price_per_mt_usd": draft["limit_price_usd"],
        "availability_window": draft["availability_window"],
        "is_anonymous": true,
    });
    // The draft expiry is one of the terms that the user saw.
    if !draft["expires_at"].is_null() {
        body["expires_at"] = draft["expires_at"].clone();
    }
    Ok(body)
}

/// Step 5: mark the draft and append the evidence, in the locked transaction.
/// The order command placed or replayed the draft's order, so the draft
/// records it even if the draft expired or was discarded.
async fn record_confirmation(
    tx: &mut Transaction<'static, Postgres>,
    actor: &CurrentActor,
    draft: &Value,
    draft_id: Uuid,
    placed: &PlacedOrder,
) -> Result<Value, ApiError> {
    mark_confirmed(tx, draft_id).await?;
    let event = confirmed_event(actor, draft, draft_id, placed)?;
    audit::append_in(tx, event)
        .await
        .map_err(|_| audit_unavailable())?;
    let draft = owned_draft(tx, actor, draft_id, false).await?;
    confirmed_result(tx, draft).await
}

async fn mark_confirmed(conn: &mut PgConnection, draft_id: Uuid) -> Result<(), ApiError> {
    sqlx::query("UPDATE public.order_drafts SET status='confirmed',updated_at=now() WHERE id=$1")
        .bind(draft_id)
        .execute(conn)
        .await
        .map_err(|_| ApiError::database())?;
    Ok(())
}

fn confirmed_event(
    actor: &CurrentActor,
    draft: &Value,
    draft_id: Uuid,
    placed: &PlacedOrder,
) -> Result<AuditEvent, ApiError> {
    let actor = AuditActor {
        user_id: Some(actor.id),
        organization_id: actor.organization_id,
        conversation_id: Some(conversation_of(draft)?),
    };
    let payload = json!({
        "draft_id": draft_id,
        "terms_digest": draft["terms_digest"],
        "order_id": placed.order_id,
        "replayed": placed.replayed,
    });
    Ok(AuditEvent {
        kind: AuditKind::DraftConfirmed,
        actor,
        payload,
    })
}

/// The stored result of a confirmed draft: the draft and its order.
async fn confirmed_result(conn: &mut PgConnection, draft: Value) -> Result<Value, ApiError> {
    let order = match draft["order_id"].as_str() {
        Some(id) => order_summary(conn, id).await?,
        None => Value::Null,
    };
    Ok(json!({"draft": draft, "order": order}))
}

async fn order_summary(conn: &mut PgConnection, id: &str) -> Result<Value, ApiError> {
    let id: Uuid = id.parse().map_err(|_| ApiError::database())?;
    let status: Option<String> =
        sqlx::query_scalar("SELECT status::text FROM public.orderbook_orders WHERE id=$1")
            .bind(id)
            .fetch_optional(conn)
            .await
            .map_err(|_| ApiError::database())?;
    Ok(json!({"id": id, "status": status}))
}

fn draft_id_of(draft: &Value) -> Result<Uuid, ApiError> {
    serde_json::from_value(draft["id"].clone()).map_err(|_| ApiError::database())
}

fn conversation_of(draft: &Value) -> Result<Uuid, ApiError> {
    serde_json::from_value(draft["conversation_id"].clone()).map_err(|_| ApiError::database())
}

/// `VerifiedAccess` is not `Clone`.
fn copy_access(access: &VerifiedAccess) -> VerifiedAccess {
    VerifiedAccess {
        subject: access.subject,
        expires_at: access.expires_at,
        issued_at: access.issued_at,
        issuance_out_of_range: access.issuance_out_of_range,
    }
}

fn conflict(code: &str, message: &str) -> ApiError {
    refusal(StatusCode::CONFLICT, code, message)
}

fn changed() -> ApiError {
    conflict("DRAFT_CHANGED", "The draft terms have changed.")
}

fn order_unavailable() -> ApiError {
    refusal(
        StatusCode::SERVICE_UNAVAILABLE,
        "ORDER_UNAVAILABLE",
        "The order service is unavailable.",
    )
}

fn audit_unavailable() -> ApiError {
    refusal(
        StatusCode::SERVICE_UNAVAILABLE,
        "AGENT_AUDIT_UNAVAILABLE",
        "The assistant evidence could not be saved.",
    )
}

/// A refusal of the order command keeps its own code and message. A server
/// fault is not a refusal: the order may exist, and the next click replays it.
fn order_refused(error: MarketWriteError) -> ApiError {
    if !error.status.is_client_error() {
        return order_unavailable();
    }
    // An order holds the draft's key with another body, owner or creator.
    if error.code == MarketErrorCode::IdempotencyConflict {
        return conflict(
            "DRAFT_ORDER_MISMATCH",
            "An order with this draft's key exists but does not have the draft's terms.",
        );
    }
    let mut result = refusal(
        StatusCode::UNPROCESSABLE_ENTITY,
        "ORDER_REFUSED",
        "The order was refused.",
    );
    result.detail["order_error"] = json!({
        "code": error.code.as_str(),
        "message": error.message,
    });
    result
}
