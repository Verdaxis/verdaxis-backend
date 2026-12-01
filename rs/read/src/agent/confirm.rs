//! Turn one open buyer draft into an order through the present order command.
//!
//! The user's click is the only caller. The order command runs its own checks
//! (account, role, KYC, market rules) in its own transaction, so the confirm
//! runs in three steps. The draft lock (`draft_lock`) is held across all three,
//! so a discard of the same draft runs before step 1 or after step 3:
//!
//! 1. One transaction locks the draft and checks its status, terms and digest.
//!    If an order holds the draft's key already, only the checks that stop a
//!    new order are skipped: step 2 must still prove that it is the draft's.
//! 2. The order command places the order with the key `agent-draft-<draft_id>`.
//!    A retry after a crash replays that order. A second click or a second
//!    tab waits for the draft lock and then finds the draft confirmed.
//!    The replay compares the request hash, the owner and the creator, so an
//!    order with other terms or of another user gives `DRAFT_ORDER_MISMATCH`.
//! 3. One transaction locks the draft again, marks it `confirmed` and appends
//!    one `draft_confirmed` event, unless an earlier request already did.
use std::net::IpAddr;

use axum::{
    http::{HeaderMap, StatusCode},
    response::Response,
};
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use sqlx::{Connection, PgConnection};
use uuid::Uuid;

use super::{
    audit::{self, AuditActor, AuditEvent, AuditKind},
    draft_lock::with_draft_lock,
    routes::{
        CONFIRM, RouteState, api_response, authenticated_as, ensure_available, owned_draft, refusal,
    },
    tools::{CreateDraftArguments, DraftSide},
};
use crate::{
    ApiError, AppState, MarketPolicy,
    auth::{CurrentActor, VerifiedAccess},
    market_create::{AuditContext, CreateRequest, MarketErrorCode, MarketWriteError},
    routes::market_write::order_create::CreateInput,
};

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
///
/// The draft lock keeps a discard out from step 1 until step 3 is complete.
/// Without it, a discard between the steps could mark the draft `rejected`
/// while the order command places a new order for it.
pub async fn confirm_draft(
    state: &RouteState,
    access: VerifiedAccess,
    draft_id: Uuid,
    audit: AuditContext,
    now: DateTime<Utc>,
) -> Result<Value, Response> {
    let state = state.clone();
    let app = state.app.clone();
    let work = async move { confirm_locked(&state, access, draft_id, audit, now).await };
    with_draft_lock(app, draft_id, work).await
}

async fn confirm_locked(
    state: &RouteState,
    access: VerifiedAccess,
    draft_id: Uuid,
    audit: AuditContext,
    now: DateTime<Utc>,
) -> Result<Value, Response> {
    // Each step opens its own transaction and consumes its own copy.
    let order_access = copy_access(&access);
    let record_access = copy_access(&access);
    let draft = match check_draft(state, access, draft_id, now).await? {
        Checked::AlreadyConfirmed(result) => return Ok(result),
        Checked::KeyInUse(draft) => draft,
        Checked::Open(draft) => {
            refuse_demo_market(&state.app, &draft, now)
                .await
                .map_err(api_response)?;
            draft
        }
    };
    let placed = place_order(&state.app, order_access, &draft, draft_id, audit, now)
        .await
        .map_err(api_response)?;
    record_confirmation(state, record_access, draft_id, placed).await
}

enum Checked {
    AlreadyConfirmed(Value),
    /// An order holds the draft's key, but no request has marked the draft.
    /// The order is not trusted yet: the order command's replay must prove
    /// that it has the draft's terms, owner and creator.
    KeyInUse(Value),
    Open(Value),
}

/// Step 1: buyer, owner, not paused, status, terms and digest.
///
/// A retry after a crash between step 2 and step 3 finds an order under the
/// draft's key. The pause, status, terms, digest and demo checks only stop a
/// new order, so they are skipped: a draft that expired, was discarded or
/// became unplaceable after its order was placed must still be marked. The
/// order itself is proven in step 2.
async fn check_draft(
    state: &RouteState,
    access: VerifiedAccess,
    draft_id: Uuid,
    now: DateTime<Utc>,
) -> Result<Checked, Response> {
    let policy = state.app.policy.clone();
    authenticated_as(state, access, "POST", CONFIRM, false, move |tx| {
        Box::pin(async move {
            let actor = tx.actor().clone();
            let draft = owned_draft(tx.connection(), &actor, draft_id, true).await?;
            // This order ID is an order of the draft's user under the draft's
            // key. It decides only which checks run: step 2 proves its terms.
            let key_in_use = draft["order_id"].is_string();
            if key_in_use && draft["status"] != "confirmed" {
                return Ok(Checked::KeyInUse(draft));
            }
            ensure_available(tx.connection(), &actor).await?;
            match draft["status"].as_str() {
                Some("confirmed") => {
                    let result = confirmed_result(tx.connection(), draft).await?;
                    return Ok(Checked::AlreadyConfirmed(result));
                }
                Some("draft") => (),
                _ => return Err(conflict("DRAFT_NOT_OPEN", "The draft is not open.")),
            }
            refuse_unplaceable_terms(&draft)?;
            let conversation_id = conversation_of(&draft)?;
            let source_seq = source_message_seq(tx.connection(), draft_id, conversation_id).await?;
            let unchanged = source_seq
                .and_then(|seq| recomputed_digest(&draft, seq, &policy, now))
                .is_some_and(|digest| draft["terms_digest"] == digest);
            if !unchanged {
                return Err(conflict("DRAFT_CHANGED", "The draft terms have changed."));
            }
            Ok(Checked::Open(draft))
        })
    })
    .await
}

fn refuse_unplaceable_terms(draft: &Value) -> Result<(), ApiError> {
    if draft["limit_price_usd"].is_null() {
        return Err(conflict(
            "DRAFT_NO_LIMIT_PRICE",
            "The draft has no limit price.",
        ));
    }
    // Offers wait for the supplier role (plan task D5.3).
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

/// Step 2: the present order command, with its own checks and transaction.
async fn place_order(
    app: &AppState,
    access: VerifiedAccess,
    draft: &Value,
    draft_id: Uuid,
    audit: AuditContext,
    now: DateTime<Utc>,
) -> Result<PlacedOrder, ApiError> {
    let settings = app.market_write.as_ref().ok_or_else(order_unavailable)?;
    let body = order_body(draft, &app.policy)?;
    let input = CreateInput::parse(body, now).map_err(order_refused)?;
    let request = CreateRequest {
        input,
        context: None,
        raw_key: Some(order_key(draft_id)),
        audit,
        settings: settings.create(),
        now,
    };
    let committed = crate::market_create::dispatch(app.clone(), access, request)
        .await
        .map_err(order_refused)?;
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

/// Step 3: mark the draft and append the evidence once, in one transaction.
async fn record_confirmation(
    state: &RouteState,
    access: VerifiedAccess,
    draft_id: Uuid,
    placed: PlacedOrder,
) -> Result<Value, Response> {
    authenticated_as(state, access, "POST", CONFIRM, false, move |tx| {
        Box::pin(async move {
            let actor = tx.actor().clone();
            let mut write = tx
                .connection()
                .begin()
                .await
                .map_err(|_| ApiError::database())?;
            let draft = owned_draft(&mut write, &actor, draft_id, true).await?;
            // The order command placed or replayed the draft's order, so the
            // draft records it even if the draft expired or was discarded.
            if draft["status"] != "confirmed" {
                mark_confirmed(&mut write, draft_id).await?;
                let event = confirmed_event(&actor, &draft, draft_id, &placed)?;
                audit::append_in(&mut write, event)
                    .await
                    .map_err(|_| audit_unavailable())?;
            }
            let draft = owned_draft(&mut write, &actor, draft_id, false).await?;
            let result = confirmed_result(&mut write, draft).await?;
            write.commit().await.map_err(|_| ApiError::database())?;
            Ok(result)
        })
    })
    .await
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
