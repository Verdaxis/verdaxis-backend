//! Turn one pending proposal into an order, after the user's click.
//!
//! A confirm runs in this order:
//!
//! 1. The route authenticates the user in its own transaction, which ends
//!    before any proposal lock. The order command later locks the user's
//!    `users` row, so the confirm never holds that row itself.
//! 2. [`reserve`] takes one desk confirm slot, two read admission permits and
//!    two read pool connections, or answers 503 `DESK_CONFIRM_BUSY` at once:
//!    one permit and connection for the locked transaction, one for the order
//!    command. Under the row lock nothing waits for a permit or a connection.
//! 3. One READ WRITE transaction with a 3 s lock timeout locks the proposal
//!    row with the owner filter and checks status, expiry, that the turn
//!    attempt which stored it completed, pause, the terms digest and the
//!    execution gate (`desk::policy`). If an order already holds the
//!    proposal's key, only the replay below can prove it.
//! 4. While the lock is held, `market_create::dispatch_with_permit` places the
//!    order with the key `desk-proposal-<id>` by [`ORDER_DEADLINE`]. A repeat
//!    after a crash replays the same order; an order with other terms under
//!    the key gives `PROPOSAL_ORDER_MISMATCH`. An ASK copies its compliance
//!    terms from the proposal's immutable snapshot.
//! 5. The same transaction marks the proposal `confirmed`, appends one
//!    `proposal_confirmed` audit event and commits.
//!
//! A discard locks the same row, so a confirm and a discard never both win.
//!
//! The mandate engine (`desk::policy`) places its orders through
//! [`execute_mandate_proposal`], on the same reservation, row lock, terms
//! check and order key. Its order command authenticates the mandate's user
//! with the mandate's activation time as the issuance time, so a later
//! revocation of the user's credentials stops the mandate.
//!
//! The order command commits on its own connection before the proposal is
//! marked. If the marking transaction then fails (or the process stops), the
//! order exists while its automatic reservation is still `pending` without
//! an order. [`reconcile_reservation`] settles such a reservation later, by
//! its original key `desk-proposal-<id>`: an order under the key with the
//! proposal's request hash marks the proposal `auto_executed` with its
//! receipt and evidence, exactly once, under the proposal's row lock. Until
//! then the engine keeps counting the reservation against the mandate's
//! limits (`desk::policy`), and a human confirm of it is refused.
use std::{net::IpAddr, time::Duration};

use axum::http::{HeaderMap, StatusCode};
use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::{Value, json};
use sqlx::{Connection, PgConnection, Postgres, SqlSafeStr, Transaction, pool::PoolConnection};
use tokio::{
    sync::OwnedSemaphorePermit,
    time::{Instant, timeout_at},
};
use uuid::Uuid;

use super::artifacts::{DeskArtifact, ExecutedVia, ProposalStatus, Side};
use super::audit::{self, ActorMode, AuditEvent, AuditKind};
use super::feed::{self, FeedEventKind};
use super::policy::{self, ExecutionPath};
use super::tools::proposals::{
    StoredProposal, ladder_artifact, ladder_proposals, lock_owned_proposal, owned_proposal,
    turn_completed,
};
use super::{
    DeskActor, DeskRole, amounts, audit_unavailable, conflict, not_found, profile, refusal,
};
use crate::{
    ApiError, AppState, MarketPolicy,
    auth::VerifiedAccess,
    market_create::{AuditContext, CreateRequest, MarketErrorCode, MarketWriteError},
    routes::market_write::order_create::CreateInput,
};

/// The longest time that the order command of a confirm may run.
///
/// The locked transaction is idle while the order command runs, and the read
/// pool ends a transaction that is idle for 60 s. No attempt starts and no
/// commit is sent after this deadline; a commit sent before it ends within the
/// command's 5 s statement timeout. So the order commits by 45 s, while the
/// row lock is still held.
pub const ORDER_DEADLINE: Duration = Duration::from_secs(40);
/// The longest time that a confirm waits for its slot, permits and connections.
const RESERVE_WAIT: Duration = Duration::from_millis(500);
/// A request that waits longer than this for the proposal row lock gets 503.
const SET_LOCK_TIMEOUT: &str = "SET LOCAL lock_timeout = '3s'";
/// The PostgreSQL error code of a lock timeout.
const LOCK_NOT_AVAILABLE: &str = "55P03";
/// The most desk confirm slots in one process.
const MAX_CONFIRM_SLOTS: u32 = 2;
const BEGIN_READ_WRITE: &str = "BEGIN ISOLATION LEVEL READ COMMITTED READ WRITE";
/// An automatic reservation of the mandate engine whose order outcome is
/// not recorded: a mandate proposal without a card (`event_id` is set only
/// on a last-look proposal, whose order needs the user's confirm), still
/// pending and without an order. Use with the proposal alias `p`.
pub const UNRESOLVED_RESERVATION: &str = "(p.executed_by_mandate_id IS NOT NULL \
     AND p.event_id IS NULL AND p.status = 'pending' AND p.order_id IS NULL)";
/// The seconds after which a busy client can try again.
const RETRY_AFTER_SECONDS: u32 = 1;

/// The order idempotency key of a proposal.
pub fn order_key(proposal_id: Uuid) -> String {
    format!("desk-proposal-{proposal_id}")
}

/// The number of confirm slots for `read_admission_slots` permits. A slot
/// holds two permits, so the slots hold fewer than half of the permits and
/// confirms never hold every permit.
pub fn confirm_slot_capacity(read_admission_slots: u32) -> usize {
    let below_half = read_admission_slots.saturating_sub(1) / 2;
    below_half.min(MAX_CONFIRM_SLOTS) as usize
}

/// The request metadata that the order command stores in its audit columns.
pub fn audit_context(peer: Option<IpAddr>, headers: &HeaderMap) -> Result<AuditContext, ApiError> {
    let header = |name: &str| headers.get(name).and_then(|value| value.to_str().ok());
    let ip = crate::runtime::http::client_ip(peer, header("x-forwarded-for"));
    let request_id = crate::runtime::logging::request_id(header("x-request-id"));
    AuditContext::new(Some(ip), Some(request_id))
        .map_err(|_| super::invalid_request("The request metadata is invalid."))
}

/// `VerifiedAccess` is not `Clone`; a ladder confirm needs one per row.
pub fn copy_access(access: &VerifiedAccess) -> VerifiedAccess {
    VerifiedAccess {
        subject: access.subject,
        expires_at: access.expires_at,
        issued_at: access.issued_at,
        issuance_out_of_range: access.issuance_out_of_range,
    }
}

fn busy(code: &str, message: &str) -> ApiError {
    let mut error = refusal(StatusCode::SERVICE_UNAVAILABLE, code, message);
    error.retry_after = Some(RETRY_AFTER_SECONDS);
    error
}

fn confirm_busy() -> ApiError {
    busy(
        "DESK_CONFIRM_BUSY",
        "Too many confirms are running. Try again.",
    )
}

fn proposal_busy() -> ApiError {
    busy(
        "PROPOSAL_BUSY",
        "Another request is using this proposal. Try again.",
    )
}

fn proposal_not_found() -> ApiError {
    not_found("PROPOSAL_NOT_FOUND", "The proposal was not found.")
}

fn lock_error(error: sqlx::Error) -> ApiError {
    let code = error.as_database_error().and_then(|error| error.code());
    if code.is_some_and(|code| code == LOCK_NOT_AVAILABLE) {
        return proposal_busy();
    }
    ApiError::database()
}

fn order_unavailable() -> ApiError {
    refusal(
        StatusCode::SERVICE_UNAVAILABLE,
        "ORDER_UNAVAILABLE",
        "The order service is unavailable.",
    )
}

/// A refusal of the order command keeps its code and message. A server fault
/// is not a refusal: the order may exist, and the next confirm replays it.
fn order_refused(error: MarketWriteError) -> ApiError {
    if !error.status.is_client_error() {
        return order_unavailable();
    }
    if error.code == MarketErrorCode::IdempotencyConflict {
        return conflict(
            "PROPOSAL_ORDER_MISMATCH",
            "An order with this proposal's key exists but does not have its terms.",
        );
    }
    let mut result = refusal(
        StatusCode::UNPROCESSABLE_ENTITY,
        "ORDER_REFUSED",
        "The order was refused.",
    );
    result.detail["order_error"] = json!({"code": error.code.as_str(), "message": error.message});
    result
}

// ---- reservation ----------------------------------------------------------------

/// The permit and connection of the order command.
struct OrderLane {
    permit: OwnedSemaphorePermit,
    connection: PoolConnection<Postgres>,
}

/// Everything that a confirm takes before the row lock.
struct Reservation {
    slot: OwnedSemaphorePermit,
    transaction_permit: OwnedSemaphorePermit,
    transaction_connection: PoolConnection<Postgres>,
    order_lane: OrderLane,
}

async fn reserve(app: &AppState) -> Result<Reservation, ApiError> {
    let deadline = Instant::now() + RESERVE_WAIT;
    let slot = timeout_at(deadline, app.desk_confirm_slots.clone().acquire_owned())
        .await
        .map_err(|_| confirm_busy())?
        .map_err(|_| ApiError::internal())?;
    // Both permits at once, so the confirm never holds one while it waits.
    let mut transaction_permit = timeout_at(deadline, app.reads.clone().acquire_many_owned(2))
        .await
        .map_err(|_| confirm_busy())?
        .map_err(|_| ApiError::internal())?;
    let order_permit = transaction_permit.split(1).ok_or_else(ApiError::internal)?;
    let transaction_connection = reserve_connection(app, deadline).await?;
    let order_connection = reserve_connection(app, deadline).await?;
    Ok(Reservation {
        slot,
        transaction_permit,
        transaction_connection,
        order_lane: OrderLane {
            permit: order_permit,
            connection: order_connection,
        },
    })
}

async fn reserve_connection(
    app: &AppState,
    deadline: Instant,
) -> Result<PoolConnection<Postgres>, ApiError> {
    timeout_at(deadline, app.pools.read.acquire())
        .await
        .map_err(|_| confirm_busy())?
        .map_err(|_| ApiError::database())
}

/// The locked READ WRITE transaction. It keeps the slot and the permit
/// until it ends; the transaction is declared first, so it ends first.
struct LockedTransaction {
    tx: Transaction<'static, Postgres>,
    _transaction_permit: OwnedSemaphorePermit,
    _slot: OwnedSemaphorePermit,
}

impl LockedTransaction {
    async fn begin(
        connection: PoolConnection<Postgres>,
        transaction_permit: OwnedSemaphorePermit,
        slot: OwnedSemaphorePermit,
    ) -> Result<Self, ApiError> {
        let begin = BEGIN_READ_WRITE.into_sql_str();
        let mut tx = Transaction::<'static, Postgres>::begin(connection, Some(begin))
            .await
            .map_err(|_| ApiError::database())?;
        sqlx::query(SET_LOCK_TIMEOUT)
            .execute(&mut *tx)
            .await
            .map_err(|_| ApiError::database())?;
        Ok(Self {
            tx,
            _transaction_permit: transaction_permit,
            _slot: slot,
        })
    }

    async fn commit(self) -> Result<(), ApiError> {
        self.tx.commit().await.map_err(|_| ApiError::database())
    }
}

// ---- confirm -------------------------------------------------------------------

/// What one confirm needs besides the proposal.
pub struct ConfirmRequest {
    /// The order command authenticates the account again with this access.
    pub access: VerifiedAccess,
    pub actor: DeskActor,
    pub audit: AuditContext,
    pub now: DateTime<Utc>,
    /// `PasskeyConfirm` when a passkey signed this confirmation, else
    /// `HumanConfirm`. The receipt names it.
    pub executed_via: ExecutedVia,
}

/// Confirm one proposal and return the proposal, its order and its receipt.
/// The work runs in a task of its own: a client that goes away cannot stop it
/// between placing the order and marking the proposal.
pub async fn confirm_proposal(
    app: &AppState,
    request: ConfirmRequest,
    proposal_id: Uuid,
) -> Result<Value, ApiError> {
    let app = app.clone();
    match tokio::spawn(run_confirm(app, request, proposal_id)).await {
        Ok(result) => result,
        Err(_) => Err(ApiError::internal()),
    }
}

/// The decision under the row lock.
enum Decision {
    /// The proposal is confirmed already; return its stored result.
    AlreadyConfirmed,
    /// Place (or replay) the order.
    Place,
}

async fn run_confirm(
    app: AppState,
    request: ConfirmRequest,
    proposal_id: Uuid,
) -> Result<Value, ApiError> {
    let ConfirmRequest {
        access,
        actor,
        audit,
        now,
        executed_via,
    } = request;
    let reservation = reserve(&app).await?;
    let Reservation {
        slot,
        transaction_permit,
        transaction_connection,
        order_lane,
    } = reservation;
    let mut locked =
        LockedTransaction::begin(transaction_connection, transaction_permit, slot).await?;
    let found = lock_owned_proposal(&mut locked.tx, &actor, proposal_id)
        .await
        .map_err(lock_error)?;
    if !found {
        return Err(proposal_not_found());
    }
    let proposal = owned_proposal(&mut locked.tx, &actor, proposal_id)
        .await?
        .ok_or_else(proposal_not_found)?;
    let decision = decide(&mut locked.tx, &actor, &proposal).await?;
    if let Decision::AlreadyConfirmed = decision {
        let result = confirmed_result(&mut locked.tx, &proposal, executed_via).await?;
        locked.commit().await?;
        return Ok(result);
    }
    let placed = place_order(&app, access, audit, now, order_lane, &proposal).await?;
    record_confirmation(&mut locked.tx, &actor, &proposal, &placed, executed_via).await?;
    let confirmed = owned_proposal(&mut locked.tx, &actor, proposal_id)
        .await?
        .ok_or_else(ApiError::internal)?;
    let result = confirmed_result(&mut locked.tx, &confirmed, executed_via).await?;
    locked.commit().await?;
    Ok(result)
}

/// The order under the proposal's key that the proposal's user owns and
/// created, if any. Another member can use the same key on the public route.
async fn order_under_key(
    conn: &mut PgConnection,
    actor: &DeskActor,
    proposal_id: Uuid,
) -> Result<Option<(Uuid, String)>, ApiError> {
    sqlx::query_as(
        "SELECT o.id, o.status::text FROM public.orderbook_orders o \
         WHERE o.idempotency_operation = 'order.create' AND o.idempotency_key = $1 \
         AND o.organization_id = $2 AND o.owner_user_id = $3 AND o.created_by_actor_user_id = $3",
    )
    .bind(order_key(proposal_id))
    .bind(actor.organization_id)
    .bind(actor.user_id)
    .fetch_optional(conn)
    .await
    .map_err(|_| ApiError::database())
}

/// Whether the locked proposal is an automatic reservation of the mandate
/// engine whose order outcome is not recorded.
async fn is_unresolved_reservation(
    conn: &mut PgConnection,
    proposal_id: Uuid,
) -> Result<bool, ApiError> {
    let sql = format!(
        "SELECT EXISTS (SELECT 1 FROM public.desk_proposals p \
         WHERE p.id = $1 AND {UNRESOLVED_RESERVATION})"
    );
    sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(proposal_id)
        .fetch_one(conn)
        .await
        .map_err(|_| ApiError::database())
}

/// Step 3 under the row lock. A proposal with an order under its key skips
/// the checks that only stop a new order: the replay proves its terms.
async fn decide(
    conn: &mut PgConnection,
    actor: &DeskActor,
    proposal: &StoredProposal,
) -> Result<Decision, ApiError> {
    // A proposal that the mandate engine executed is settled: a click on its
    // card returns the stored result and never replaces its status.
    if matches!(
        proposal.stored_status,
        ProposalStatus::Confirmed | ProposalStatus::AutoExecuted
    ) {
        return Ok(Decision::AlreadyConfirmed);
    }
    // An automatic reservation is the mandate's to settle: a human
    // confirmation would mark its order `confirmed` and remove it from the
    // mandate's accounting. A last-look proposal has a card and stays
    // confirmable.
    if is_unresolved_reservation(&mut *conn, proposal.id).await? {
        let mut error = conflict(
            "MANDATE_EXECUTION_SETTLING",
            "Mandate execution is settling automatically. Try again later.",
        );
        error.retry_after = Some(RETRY_AFTER_SECONDS);
        return Err(error);
    }
    if order_under_key(&mut *conn, actor, proposal.id)
        .await?
        .is_some()
    {
        return Ok(Decision::Place);
    }
    if proposal.stored_status != ProposalStatus::Pending {
        let mut error = conflict("PROPOSAL_NOT_PENDING", "The proposal is not pending.");
        error.detail["status"] = json!(proposal.stored_status);
        return Err(error);
    }
    if proposal.past_expiry {
        return Err(conflict("PROPOSAL_EXPIRED", "The proposal has expired."));
    }
    // Only the attempt that answers its turn leaves confirmable proposals;
    // while that attempt runs, the answer is not settled.
    if !turn_completed(&mut *conn, proposal.id).await? {
        return Err(conflict(
            "PROPOSAL_NOT_READY",
            "The turn that prepared this proposal has not finished.",
        ));
    }
    profile::ensure_not_paused(&mut *conn, actor).await?;
    if proposal.terms.digest()? != proposal.terms_digest {
        return Err(conflict(
            "PROPOSAL_CHANGED",
            "The proposal terms have changed.",
        ));
    }
    policy::check_execution(actor, &proposal.terms, ExecutionPath::HumanConfirm).map_err(
        |refused| {
            let status = match refused {
                policy::GateRefusal::NotOwner => StatusCode::NOT_FOUND,
                policy::GateRefusal::WrongSide => StatusCode::FORBIDDEN,
                _ => StatusCode::CONFLICT,
            };
            refusal(status, refused.code(), refused.message())
        },
    )?;
    Ok(Decision::Place)
}

struct PlacedOrder {
    order_id: Uuid,
    replayed: bool,
}

/// Step 4: the order command with its own checks and transaction, on the
/// reserved permit and connection, by the deadline.
async fn place_order(
    app: &AppState,
    access: VerifiedAccess,
    audit: AuditContext,
    now: DateTime<Utc>,
    lane: OrderLane,
    proposal: &StoredProposal,
) -> Result<PlacedOrder, ApiError> {
    let settings = app.market_write.as_ref().ok_or_else(order_unavailable)?;
    let body = order_body(&app.policy, proposal)?;
    let input = CreateInput::parse(body, now).map_err(order_refused)?;
    let request = CreateRequest {
        input,
        context: None,
        raw_key: Some(order_key(proposal.id)),
        audit,
        settings: settings.create(),
        now,
    };
    let deadline = Instant::now() + ORDER_DEADLINE;
    let committed = crate::market_create::dispatch_with_permit(
        app.clone(),
        access,
        request,
        lane.permit,
        lane.connection,
        deadline,
    )
    .await
    .map_err(order_refused)?;
    let order_id = committed.response_body["id"]
        .as_str()
        .and_then(|id| id.parse().ok())
        .ok_or_else(ApiError::internal)?;
    Ok(PlacedOrder {
        order_id,
        replayed: committed.replayed,
    })
}

/// The order request body: the proposal's terms, anonymous like every order.
/// An ASK adds the supplier terms of its compliance snapshot.
pub fn order_body(policy: &MarketPolicy, proposal: &StoredProposal) -> Result<Value, ApiError> {
    let terms = &proposal.terms;
    let changed = || conflict("PROPOSAL_CHANGED", "The proposal terms have changed.");
    let product = policy
        .products
        .iter()
        .find(|product| product.code == terms.market_product)
        .ok_or_else(changed)?;
    let point = policy
        .points
        .iter()
        .find(|point| point.name == terms.delivery_point)
        .ok_or_else(changed)?;
    let mut body = json!({
        "side": terms.side.as_str(),
        "product_id": product.id,
        "delivery_point_id": point.id,
        "quantity_mt": amounts::plain_text(terms.quantity_mt),
        "price_per_mt_usd": amounts::plain_text(terms.limit_price_usd),
        "availability_window": terms.availability_window,
        "is_anonymous": true,
    });
    if let Some(expires_at) = terms.expires_at {
        body["expires_at"] = json!(expires_at.to_rfc3339_opts(SecondsFormat::Secs, true));
    }
    if terms.side == Side::Ask {
        let snapshot = terms.compliance_snapshot.as_ref().ok_or_else(changed)?;
        for key in [
            "certification_declared",
            "certification_scheme",
            "specification_standard",
            "feedstock",
            "origin",
            "carbon_intensity_gco2_mj",
            "msds_available",
        ] {
            body[key] = snapshot[key].clone();
        }
    }
    Ok(body)
}

/// Step 5: mark the proposal and append the evidence in the locked transaction.
async fn record_confirmation(
    conn: &mut PgConnection,
    actor: &DeskActor,
    proposal: &StoredProposal,
    placed: &PlacedOrder,
    executed_via: ExecutedVia,
) -> Result<(), ApiError> {
    sqlx::query(
        "UPDATE public.desk_proposals SET status = 'confirmed', order_id = $2, updated_at = now() \
         WHERE id = $1",
    )
    .bind(proposal.id)
    .bind(placed.order_id)
    .execute(&mut *conn)
    .await
    .map_err(|_| ApiError::database())?;
    let event = AuditEvent {
        kind: AuditKind::ProposalConfirmed,
        mode: ActorMode::UserClick,
        user_id: Some(actor.user_id),
        organization_id: Some(actor.organization_id),
        thread_id: Some(proposal.thread_id),
        payload: json!({
            "proposal_id": proposal.id,
            "terms_digest": proposal.terms_digest,
            "order_id": placed.order_id,
            "replayed": placed.replayed,
            "ladder_group_id": proposal.terms.ladder_group_id,
            "passkey": executed_via == ExecutedVia::PasskeyConfirm,
        }),
    };
    audit::append(conn, event)
        .await
        .map_err(|_| audit_unavailable())?;
    Ok(())
}

/// The stored result of a confirmed proposal: the proposal, its order and
/// the execution receipt card.
async fn confirmed_result(
    conn: &mut PgConnection,
    proposal: &StoredProposal,
    executed_via: ExecutedVia,
) -> Result<Value, ApiError> {
    let order = match proposal.order_id {
        Some(order_id) => {
            let status: Option<String> = sqlx::query_scalar(
                "SELECT status::text FROM public.orderbook_orders WHERE id = $1",
            )
            .bind(order_id)
            .fetch_optional(conn)
            .await
            .map_err(|_| ApiError::database())?;
            json!({"id": order_id, "status": status})
        }
        None => Value::Null,
    };
    let receipt = proposal
        .order_id
        .map(|order_id| execution_receipt(proposal, order_id, executed_via));
    Ok(json!({
        "proposal": proposal.to_json(),
        "order": order,
        "receipt": receipt,
    }))
}

pub fn execution_receipt(
    proposal: &StoredProposal,
    order_id: Uuid,
    executed_via: ExecutedVia,
) -> DeskArtifact {
    let terms = &proposal.terms;
    DeskArtifact::ExecutionReceipt {
        artifact_id: Uuid::new_v4(),
        order_id,
        side: terms.side,
        market_product: terms.market_product.clone(),
        delivery_point: terms.delivery_point.clone(),
        availability_window: terms.availability_window.clone(),
        quantity_mt: amounts::plain_text(terms.quantity_mt),
        price_usd_per_mt: amounts::money_text(terms.limit_price_usd),
        executed_via,
    }
}

// ---- ladders -------------------------------------------------------------------

/// Confirm every pending row of one ladder in row order. A failed row does not
/// stop the rows after it; each row keeps its own result.
pub async fn confirm_ladder(
    app: &AppState,
    request: ConfirmRequest,
    ladder_group_id: Uuid,
) -> Result<Value, ApiError> {
    let actor = request.actor;
    let rows = read_ladder(app, actor, ladder_group_id).await?;
    if rows.is_empty() {
        return Err(not_found("LADDER_NOT_FOUND", "The ladder was not found."));
    }
    let mut results = Vec::with_capacity(rows.len());
    let mut errors: Vec<(Uuid, String)> = Vec::new();
    let mut confirmed_count = 0_u32;
    let mut failed_count = 0_u32;
    for row in rows
        .iter()
        .filter(|row| row.status() == ProposalStatus::Pending)
    {
        let row_request = ConfirmRequest {
            access: copy_access(&request.access),
            actor,
            audit: request.audit.clone(),
            now: Utc::now(),
            executed_via: request.executed_via,
        };
        match confirm_proposal(app, row_request, row.id).await {
            Ok(result) => {
                confirmed_count += 1;
                results.push(json!({
                    "proposal_id": row.id,
                    "status": "confirmed",
                    "order_id": result["order"]["id"],
                    "error_code": null,
                    "error_message": null,
                }));
            }
            Err(error) => {
                failed_count += 1;
                let code = error.detail["code"]
                    .as_str()
                    .unwrap_or("ORDER_UNAVAILABLE")
                    .to_owned();
                let message = error.detail["message"]
                    .as_str()
                    .unwrap_or("The row could not be confirmed.")
                    .to_owned();
                errors.push((row.id, message.clone()));
                results.push(json!({
                    "proposal_id": row.id,
                    "status": "failed",
                    "order_id": null,
                    "error_code": code,
                    "error_message": message,
                }));
            }
        }
    }
    let after = read_ladder(app, actor, ladder_group_id).await?;
    let price_step = ladder_price_step(&after);
    let artifact = ladder_artifact(&after, ladder_group_id, price_step, &errors)
        .map_err(|_| ApiError::internal())?;
    record_ladder_summary(app, actor, &after, confirmed_count, failed_count).await?;
    Ok(json!({
        "ladder_group_id": ladder_group_id,
        "confirmed_count": confirmed_count,
        "failed_count": failed_count,
        "rows": results,
        "artifact": artifact,
    }))
}

/// The price change between the first two rows; zero for one row.
fn ladder_price_step(rows: &[StoredProposal]) -> rust_decimal::Decimal {
    match rows {
        [first, second, ..] => second
            .terms
            .limit_price_usd
            .checked_sub(first.terms.limit_price_usd)
            .unwrap_or_default(),
        _ => rust_decimal::Decimal::ZERO,
    }
}

async fn read_ladder(
    app: &AppState,
    actor: DeskActor,
    ladder_group_id: Uuid,
) -> Result<Vec<StoredProposal>, ApiError> {
    crate::run_admitted(app, move |conn| {
        Box::pin(async move { ladder_proposals(conn, &actor, ladder_group_id).await })
    })
    .await
}

async fn record_ladder_summary(
    app: &AppState,
    actor: DeskActor,
    rows: &[StoredProposal],
    confirmed_count: u32,
    failed_count: u32,
) -> Result<(), ApiError> {
    let Some(first) = rows.first() else {
        return Ok(());
    };
    let thread_id = first.thread_id;
    let payload = json!({
        "ladder_group_id": first.terms.ladder_group_id,
        "confirmed_count": confirmed_count,
        "failed_count": failed_count,
    });
    crate::run_admitted(app, move |conn| {
        Box::pin(async move {
            let mut tx = conn
                .begin_with(BEGIN_READ_WRITE)
                .await
                .map_err(|_| ApiError::database())?;
            let event = AuditEvent {
                kind: AuditKind::LadderConfirmed,
                mode: ActorMode::UserClick,
                user_id: Some(actor.user_id),
                organization_id: Some(actor.organization_id),
                thread_id: Some(thread_id),
                payload,
            };
            audit::append(&mut tx, event)
                .await
                .map_err(|_| audit_unavailable())?;
            tx.commit().await.map_err(|_| ApiError::database())
        })
    })
    .await
}

// ---- mandate execution -------------------------------------------------------

/// The longest life of the access that a mandate order presents to the
/// order command: the order deadline and a small margin.
const MANDATE_ACCESS_SECONDS: i64 = 60;

/// One order of the mandate engine: the pending proposal that the engine
/// stored for the mandate, and the mandate that allows it.
pub struct MandateExecution {
    pub actor: DeskActor,
    pub mandate_id: Uuid,
    pub proposal_id: Uuid,
    /// The mandate's activation time: the issuance time of the order access.
    pub issued_at: DateTime<Utc>,
    /// `BuyerMandate` or `SupplierQuoteRule`.
    pub executed_via: ExecutedVia,
}

/// The executed proposal and the receipt event of the user's feed.
pub struct MandateExecuted {
    pub proposal: Value,
    pub event: Value,
}

/// Place the order of one mandate proposal and mark it `auto_executed`.
///
/// The steps are those of a confirm: the reservation, the proposal row lock,
/// the status, expiry, pause, terms digest and gate checks, and the order key
/// `desk-proposal-<id>`. Under the same lock the mandate must still be active
/// and unexpired (`FOR SHARE`, so a pause or revoke waits for this order and
/// stops the next one). A refusal of the order command withdraws the
/// proposal; a fault leaves it pending, so [`reconcile_reservation`] settles
/// it (a human confirm of it is refused) or the user can discard it.
/// The work runs in a task of its own, as a confirm does.
pub async fn execute_mandate_proposal(
    app: &AppState,
    execution: MandateExecution,
) -> Result<MandateExecuted, ApiError> {
    let app = app.clone();
    match tokio::spawn(run_mandate_execution(app, execution)).await {
        Ok(result) => result,
        Err(_) => Err(ApiError::internal()),
    }
}

async fn run_mandate_execution(
    app: AppState,
    execution: MandateExecution,
) -> Result<MandateExecuted, ApiError> {
    let MandateExecution {
        actor,
        mandate_id,
        proposal_id,
        issued_at,
        executed_via,
    } = execution;
    let now = Utc::now();
    let Reservation {
        slot,
        transaction_permit,
        transaction_connection,
        order_lane,
    } = reserve(&app).await?;
    let mut locked =
        LockedTransaction::begin(transaction_connection, transaction_permit, slot).await?;
    let found = lock_owned_proposal(&mut locked.tx, &actor, proposal_id)
        .await
        .map_err(lock_error)?;
    if !found {
        return Err(proposal_not_found());
    }
    let proposal = owned_proposal(&mut locked.tx, &actor, proposal_id)
        .await?
        .ok_or_else(proposal_not_found)?;
    let allowed: Option<Uuid> = sqlx::query_scalar(
        "SELECT m.id FROM public.desk_mandates m \
         JOIN public.desk_proposals p ON p.executed_by_mandate_id = m.id \
         WHERE p.id = $1 AND m.id = $2 AND m.user_id = $3 AND m.organization_id = $4 \
         AND m.status = 'active' AND m.expires_at > now() FOR SHARE OF m",
    )
    .bind(proposal_id)
    .bind(mandate_id)
    .bind(actor.user_id)
    .bind(actor.organization_id)
    .fetch_optional(&mut *locked.tx)
    .await
    .map_err(lock_error)?;
    if allowed.is_none() {
        return Err(conflict(
            "MANDATE_NOT_ACTIVE",
            "The mandate is no longer active.",
        ));
    }
    if proposal.status() != ProposalStatus::Pending {
        return Err(conflict(
            "PROPOSAL_NOT_PENDING",
            "The proposal is not pending.",
        ));
    }
    profile::ensure_not_paused(&mut locked.tx, &actor).await?;
    if proposal.terms.digest()? != proposal.terms_digest {
        return Err(conflict(
            "PROPOSAL_CHANGED",
            "The proposal terms have changed.",
        ));
    }
    policy::check_execution(&actor, &proposal.terms, ExecutionPath::Mandate)
        .map_err(|refused| refusal(StatusCode::CONFLICT, refused.code(), refused.message()))?;
    let access = VerifiedAccess {
        subject: actor.user_id,
        expires_at: now + chrono::Duration::seconds(MANDATE_ACCESS_SECONDS),
        issued_at: Some(issued_at),
        issuance_out_of_range: false,
    };
    let audit_context = AuditContext::new(None, None).map_err(|_| ApiError::internal())?;
    let placed = match place_order(&app, access, audit_context, now, order_lane, &proposal).await {
        Ok(placed) => placed,
        Err(error) => {
            if error.status.is_client_error() {
                withdraw_proposal(&mut locked.tx, proposal_id).await?;
                locked.commit().await?;
            }
            return Err(error);
        }
    };
    let recorded = MandateOrder {
        actor,
        mandate_id,
        executed_via,
        reconciled: false,
    };
    let event = record_mandate_execution(&mut locked.tx, &recorded, &proposal, &placed).await?;
    let executed = owned_proposal(&mut locked.tx, &actor, proposal_id)
        .await?
        .ok_or_else(ApiError::internal)?;
    locked.commit().await?;
    Ok(MandateExecuted {
        proposal: executed.to_json(),
        event,
    })
}

/// Who placed one mandate order, and how it is recorded.
struct MandateOrder {
    actor: DeskActor,
    mandate_id: Uuid,
    executed_via: ExecutedVia,
    /// True when a later engine pass recorded an order that an interrupted
    /// execution had placed.
    reconciled: bool,
}

/// Mark the locked pending proposal `auto_executed` with its order, append
/// the receipt event and the evidence, in the caller's transaction. Returns
/// the receipt event.
async fn record_mandate_execution(
    conn: &mut PgConnection,
    order: &MandateOrder,
    proposal: &StoredProposal,
    placed: &PlacedOrder,
) -> Result<Value, ApiError> {
    let actor = &order.actor;
    sqlx::query(
        "UPDATE public.desk_proposals SET status = 'auto_executed', order_id = $2, \
         updated_at = now() WHERE id = $1",
    )
    .bind(proposal.id)
    .bind(placed.order_id)
    .execute(&mut *conn)
    .await
    .map_err(|_| ApiError::database())?;
    let receipt = execution_receipt(proposal, placed.order_id, order.executed_via);
    let event = feed::append_feed_event(
        &mut *conn,
        actor,
        FeedEventKind::ExecutionReceipt,
        &receipt_text(proposal),
        std::slice::from_ref(&receipt),
    )
    .await?;
    let evidence = AuditEvent {
        kind: AuditKind::MandateExecuted,
        mode: ActorMode::Mandate,
        user_id: Some(actor.user_id),
        organization_id: Some(actor.organization_id),
        thread_id: Some(proposal.thread_id),
        payload: json!({
            "mandate_id": order.mandate_id,
            "proposal_id": proposal.id,
            "order_id": placed.order_id,
            "replayed": placed.replayed,
            "reconciled": order.reconciled,
            "terms_digest": proposal.terms_digest,
            "quantity_mt": amounts::plain_text(proposal.terms.quantity_mt),
            "limit_price_usd": amounts::money_text(proposal.terms.limit_price_usd),
        }),
    };
    audit::append(conn, evidence)
        .await
        .map_err(|_| audit_unavailable())?;
    Ok(event)
}

// ---- reconciliation of mandate orders -------------------------------------------

/// One automatic reservation whose order outcome is not recorded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UnresolvedReservation {
    pub proposal_id: Uuid,
    pub mandate_id: Uuid,
    /// The proposal's owner; the role follows from the proposal's side.
    pub actor: DeskActor,
    pub executed_via: ExecutedVia,
}

/// What [`reconcile_reservation`] did with one reservation.
pub enum Reconciled {
    /// An order exists under the key: the proposal is `auto_executed` now,
    /// with its receipt event.
    Executed(MandateExecuted),
    /// No order exists and the proposal is past its expiry, so none can be
    /// placed: the proposal is `rejected`.
    Withdrawn,
    /// The outcome is still open: an execution holds the proposal, or the
    /// proposal can still be placed. It stays reserved.
    Open,
}

/// The oldest automatic reservations whose order outcome is not recorded,
/// at most `limit`, with or without an active mandate.
pub async fn unresolved_reservations(
    conn: &mut PgConnection,
    limit: i64,
) -> Result<Vec<UnresolvedReservation>, ApiError> {
    let sql = format!(
        "SELECT p.id, p.user_id, p.organization_id, p.side, m.id AS mandate_id, m.kind \
         FROM public.desk_proposals p \
         JOIN public.desk_mandates m ON m.id = p.executed_by_mandate_id \
         WHERE {UNRESOLVED_RESERVATION} ORDER BY p.created_at, p.id LIMIT $1"
    );
    let rows: Vec<(Uuid, Uuid, Uuid, String, Uuid, String)> =
        sqlx::query_as(sqlx::AssertSqlSafe(sql))
            .bind(limit)
            .fetch_all(conn)
            .await
            .map_err(|_| ApiError::database())?;
    rows.into_iter()
        .map(
            |(proposal_id, user_id, organization_id, side, mandate_id, kind)| {
                let role = match Side::parse(&side) {
                    Some(Side::Bid) => DeskRole::Buyer,
                    Some(Side::Ask) => DeskRole::Supplier,
                    None => return Err(ApiError::internal()),
                };
                let executed_via = match kind.as_str() {
                    "buyer_mandate" => ExecutedVia::BuyerMandate,
                    "supplier_quote_rule" => ExecutedVia::SupplierQuoteRule,
                    _ => return Err(ApiError::internal()),
                };
                Ok(UnresolvedReservation {
                    proposal_id,
                    mandate_id,
                    actor: DeskActor {
                        user_id,
                        organization_id,
                        role,
                    },
                    executed_via,
                })
            },
        )
        .collect()
}

/// Settle one automatic reservation by its order key, in one READ WRITE
/// transaction under the proposal's row lock. A proposal whose row an
/// execution holds is skipped (`SKIP LOCKED`), and the status check under
/// the lock records each outcome at most once.
pub async fn reconcile_reservation(
    app: &AppState,
    reservation: UnresolvedReservation,
) -> Result<Reconciled, ApiError> {
    let policy = app.policy.clone();
    crate::run_admitted(app, move |conn| {
        Box::pin(async move { reconcile_in(conn, &policy, reservation).await })
    })
    .await
}

async fn reconcile_in(
    conn: &mut PgConnection,
    policy: &MarketPolicy,
    reservation: UnresolvedReservation,
) -> Result<Reconciled, ApiError> {
    let UnresolvedReservation {
        proposal_id,
        mandate_id,
        actor,
        executed_via,
    } = reservation;
    let database = |_| ApiError::database();
    let mut tx = conn.begin_with(BEGIN_READ_WRITE).await.map_err(database)?;
    let sql = format!(
        "SELECT p.id FROM public.desk_proposals p \
         WHERE p.id = $1 AND p.user_id = $2 AND p.organization_id = $3 \
         AND {UNRESOLVED_RESERVATION} FOR UPDATE OF p SKIP LOCKED"
    );
    let locked: Option<Uuid> = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(proposal_id)
        .bind(actor.user_id)
        .bind(actor.organization_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(database)?;
    if locked.is_none() {
        return Ok(Reconciled::Open);
    }
    let proposal = owned_proposal(&mut tx, &actor, proposal_id)
        .await?
        .ok_or_else(ApiError::internal)?;
    let outcome = match order_under_key(&mut tx, &actor, proposal_id).await? {
        Some((order_id, _)) => {
            // The public order route shares the key namespace, so an order
            // with other terms is not the mandate's order: the reservation
            // stays unresolved, without a receipt.
            if !has_proposal_terms(&mut tx, policy, &proposal, order_id).await? {
                return Err(conflict(
                    "PROPOSAL_ORDER_MISMATCH",
                    "An order with this proposal's key exists but does not have its terms.",
                ));
            }
            let order = MandateOrder {
                actor,
                mandate_id,
                executed_via,
                reconciled: true,
            };
            let placed = PlacedOrder {
                order_id,
                replayed: true,
            };
            let event = record_mandate_execution(&mut tx, &order, &proposal, &placed).await?;
            let executed = owned_proposal(&mut tx, &actor, proposal_id)
                .await?
                .ok_or_else(ApiError::internal)?;
            Reconciled::Executed(MandateExecuted {
                proposal: executed.to_json(),
                event,
            })
        }
        // The order command refuses an order past the proposal's expiry, and
        // an execution needs this row lock, so no order can follow.
        None if proposal.past_expiry => {
            withdraw_proposal(&mut tx, proposal_id).await?;
            Reconciled::Withdrawn
        }
        None => Reconciled::Open,
    };
    tx.commit().await.map_err(database)?;
    Ok(outcome)
}

/// Whether an order has the request hash and creation method that the order
/// command stores for the proposal's self-service order, as a replay checks.
/// The order command parsed its request at the order's creation time.
async fn has_proposal_terms(
    conn: &mut PgConnection,
    policy: &MarketPolicy,
    proposal: &StoredProposal,
    order_id: Uuid,
) -> Result<bool, ApiError> {
    let (stored_hash, creation_method, created_at): (Option<String>, String, DateTime<Utc>) =
        sqlx::query_as(
            "SELECT idempotency_request_hash, creation_method::text, created_at \
             FROM public.orderbook_orders WHERE id = $1",
        )
        .bind(order_id)
        .fetch_one(conn)
        .await
        .map_err(|_| ApiError::database())?;
    let Ok(body) = order_body(policy, proposal) else {
        return Ok(false);
    };
    let expected_hash =
        CreateInput::parse(body, created_at).and_then(|input| input.request_hash(false));
    Ok(creation_method == "SELF_SERVICE"
        && expected_hash.is_ok_and(|expected| stored_hash.as_deref() == Some(expected.as_str())))
}

/// Mark a pending proposal `rejected`: the order command refused its order.
async fn withdraw_proposal(conn: &mut PgConnection, proposal_id: Uuid) -> Result<(), ApiError> {
    sqlx::query(
        "UPDATE public.desk_proposals SET status = 'rejected', updated_at = now() \
         WHERE id = $1 AND status = 'pending' AND order_id IS NULL",
    )
    .bind(proposal_id)
    .execute(conn)
    .await
    .map_err(|_| ApiError::database())?;
    Ok(())
}

/// The receipt line of the feed: the exact terms of the order.
fn receipt_text(proposal: &StoredProposal) -> String {
    let terms = &proposal.terms;
    format!(
        "Your mandate placed a {} order: {} t of {} at {}, {} USD/t.",
        terms.side.as_str(),
        amounts::plain_text(terms.quantity_mt),
        terms.market_product,
        terms.delivery_point,
        amounts::money_text(terms.limit_price_usd),
    )
}

// ---- discard -------------------------------------------------------------------

/// Mark one pending proposal `rejected` under its row lock. A proposal with an
/// order under its key is refused: its order is live, and the next confirm
/// marks it confirmed.
pub async fn discard_proposal(
    app: &AppState,
    actor: DeskActor,
    proposal_id: Uuid,
) -> Result<Value, ApiError> {
    crate::run_admitted(app, move |conn| {
        Box::pin(async move {
            let mut tx = conn
                .begin_with(BEGIN_READ_WRITE)
                .await
                .map_err(|_| ApiError::database())?;
            sqlx::query(SET_LOCK_TIMEOUT)
                .execute(&mut *tx)
                .await
                .map_err(|_| ApiError::database())?;
            let found = lock_owned_proposal(&mut tx, &actor, proposal_id)
                .await
                .map_err(lock_error)?;
            if !found {
                return Err(proposal_not_found());
            }
            let proposal = owned_proposal(&mut tx, &actor, proposal_id)
                .await?
                .ok_or_else(proposal_not_found)?;
            if proposal.stored_status == ProposalStatus::Rejected {
                tx.commit().await.map_err(|_| ApiError::database())?;
                return Ok(json!({"proposal": proposal.to_json()}));
            }
            if proposal.status() != ProposalStatus::Pending {
                let mut error = conflict("PROPOSAL_NOT_PENDING", "The proposal is not pending.");
                error.detail["status"] = json!(proposal.status());
                return Err(error);
            }
            if order_under_key(&mut tx, &actor, proposal_id)
                .await?
                .is_some()
            {
                return Err(conflict(
                    "PROPOSAL_HAS_ORDER",
                    "An order was placed for this proposal. Confirm it to record the order.",
                ));
            }
            profile::ensure_not_paused(&mut tx, &actor).await?;
            sqlx::query(
                "UPDATE public.desk_proposals SET status = 'rejected', updated_at = now() \
                 WHERE id = $1 AND status = 'pending'",
            )
            .bind(proposal_id)
            .execute(&mut *tx)
            .await
            .map_err(|_| ApiError::database())?;
            let event = AuditEvent {
                kind: AuditKind::ProposalDiscarded,
                mode: ActorMode::UserClick,
                user_id: Some(actor.user_id),
                organization_id: Some(actor.organization_id),
                thread_id: Some(proposal.thread_id),
                payload: json!({"proposal_id": proposal_id, "terms_digest": proposal.terms_digest}),
            };
            audit::append(&mut tx, event)
                .await
                .map_err(|_| audit_unavailable())?;
            let discarded = owned_proposal(&mut tx, &actor, proposal_id)
                .await?
                .ok_or_else(ApiError::internal)?;
            tx.commit().await.map_err(|_| ApiError::database())?;
            Ok(json!({"proposal": discarded.to_json()}))
        })
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::desk::policy::{ProposalKind, ProposalTerms};
    use rust_decimal::Decimal;

    fn policy() -> MarketPolicy {
        serde_json::from_str(include_str!("../../../../deploy/rust/market-policy.json")).unwrap()
    }

    fn stored(side: Side, snapshot: Option<Value>) -> StoredProposal {
        let now = Utc::now();
        StoredProposal {
            id: Uuid::from_u128(7),
            thread_id: Uuid::from_u128(8),
            event_id: None,
            terms: ProposalTerms {
                kind: ProposalKind::SingleOrder,
                user_id: Uuid::from_u128(1),
                organization_id: Uuid::from_u128(2),
                side,
                market_product: "B100".to_owned(),
                delivery_point: "Singapore".to_owned(),
                availability_window: "SPOT".to_owned(),
                quantity_mt: Decimal::new(2505, 1),
                limit_price_usd: Decimal::new(90525, 2),
                expires_at: None,
                ladder_group_id: None,
                ladder_row_index: None,
                compliance_snapshot: snapshot,
            },
            compliance_profile_id: None,
            terms_digest: String::new(),
            source_text: "Bid 250.5 tonnes.".to_owned(),
            stored_status: ProposalStatus::Pending,
            past_expiry: false,
            order_id: None,
            created_at: now,
            updated_at: now,
        }
    }

    #[test]
    fn the_idempotency_key_names_the_proposal() {
        assert_eq!(
            order_key(Uuid::from_u128(7)),
            "desk-proposal-00000000-0000-0000-0000-000000000007"
        );
        assert_eq!(ORDER_DEADLINE, Duration::from_secs(40));
    }

    #[test]
    fn confirm_slots_hold_fewer_than_half_of_the_read_permits() {
        for (read_slots, expected) in [(16, 2), (6, 2), (4, 1), (3, 1), (2, 0)] {
            assert_eq!(confirm_slot_capacity(read_slots), expected, "{read_slots}");
        }
    }

    #[test]
    fn a_bid_body_has_no_supplier_terms() {
        let body = order_body(&policy(), &stored(Side::Bid, None)).unwrap();
        assert_eq!(body["side"], "BID");
        assert_eq!(body["quantity_mt"], "250.5");
        assert_eq!(body["price_per_mt_usd"], "905.25");
        assert_eq!(body["is_anonymous"], true);
        assert!(body.get("feedstock").is_none());
    }

    #[test]
    fn an_ask_body_copies_the_compliance_snapshot() {
        let snapshot = json!({
            "label": "Singapore methanol",
            "certification_declared": true,
            "certification_scheme": "ISCC EU",
            "specification_standard": "IMPCA",
            "feedstock": "Biogas",
            "origin": "Singapore",
            "carbon_intensity_gco2_mj": "18.4",
            "msds_available": true,
        });
        let body = order_body(&policy(), &stored(Side::Ask, Some(snapshot))).unwrap();
        assert_eq!(body["side"], "ASK");
        assert_eq!(body["certification_scheme"], "ISCC EU");
        assert_eq!(body["carbon_intensity_gco2_mj"], "18.4");
        assert_eq!(body["msds_available"], true);
        assert!(body.get("label").is_none());
        let missing = order_body(&policy(), &stored(Side::Ask, None));
        assert_eq!(missing.unwrap_err().status, StatusCode::CONFLICT);
    }
}
