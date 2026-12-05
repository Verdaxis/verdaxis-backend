//! The one sealed order-book write boundary: transaction, locks, receipt and
//! outbox for a single command.
//!
//! Everything that mutates the order book goes through [`execute_order_command`].
//! It owns the transaction lifetime, the lock order, the receipt, the outbox and
//! the bounded retry, and it exposes no connection, no statement and no lock to
//! any other module.
//!
//! The reviewed order of work, which this shell reproduces:
//!
//! 1. `SET LOCAL lock_timeout = '500ms'` and `SET LOCAL statement_timeout = '5s'`
//!    before the first lock.
//! 2. The idempotency advisory lock, then the stored-receipt read.
//! 3. The sorted, deduplicated market-slice advisory locks.
//! 4. The `orderbook_orders` row locks, in the order the operation declares.
//! 5. The actor user rows, then the organization rows, each by ascending id.
//!
//! Steps 4 and 5 describe this shell only, which no business command uses yet.
//! The market operation graph takes the organization and user rows before the
//! order rows, and every borrowed subcommand (`invalidate_organization`, the
//! reminder locks) follows the graph, not this shell.
//! 6. The outbox events, then the receipt.
//! 7. `COMMIT`. A failed commit is ambiguous and is never replayed.
//!
//! [`WriteSession`] is the one database port. It is a port rather than an
//! exposed connection so a wider route, a test or a future command cannot lock
//! or write an order-book row directly.

// No business command is enabled in Task 20. Keep the compiled PostgreSQL
// shell private until a separately reviewed command can use it.
#![allow(dead_code)]

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use axum::http::StatusCode;
use serde_json::{Value, json};
use sqlx::{PgConnection, Row};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use uuid::Uuid;

use super::command::{
    CommandContext, Operation, OrderCommand, OutboxEvent, Receipt, ReceiptRecord,
    command_request_hash, validate_receipt,
};
use super::locks::{
    MARKET_LOCK_TIMEOUT, MARKET_STATEMENT_TIMEOUT, idempotency_lock_key, normalize_idempotency_key,
    ordered_slice_lock_keys,
};
use crate::{ApiError, ApiErrorKind, AppState};

/// The reviewed attempt bound. The second attempt starts in a fresh transaction
/// on the same request-scoped session.
pub const DEFAULT_MARKET_TRANSACTION_ATTEMPTS: usize = 2;

pub(crate) mod system;

/// The bound the reviewed retry factory itself enforces.
pub const MAX_MARKET_TRANSACTION_ATTEMPTS: usize = 3;

pub const RETRYABLE_SQLSTATES: [&str; 2] = ["40001", "40P01"];
pub const LOCK_BUSY_SQLSTATE: &str = "55P03";
pub const LOCK_TIMEOUT_SQLSTATE: &str = "57014";

pub const MARKET_ORGANIZATION_REQUIRED: &str = "Market organization is required";
pub const REPLAY_CONFLICT_MESSAGE: &str =
    "Idempotency-Key was reused with a different request or actor context";
pub const SLICE_BUSY_MESSAGE: &str = "Market slice is busy; retry the request";
pub const SLICE_TIMEOUT_MESSAGE: &str = "Market slice lock timed out; retry the request";
pub const IDEMPOTENCY_BUSY_MESSAGE: &str = "Idempotency key is busy; retry the same request";
pub const IDEMPOTENCY_TIMEOUT_MESSAGE: &str = "Idempotency lock timed out; retry the request";
pub const SERIALIZATION_FAILED_MESSAGE: &str =
    "Market transaction serialization failed; retry the request";
pub const ORDER_NOT_FOUND_MESSAGE: &str = "Order not found";

/// One owned future the port returns. A boxed future keeps the shell generic
/// over the session type without an async trait or a refinement obligation.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// One database failure as the port reports it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WriteError {
    /// The PostgreSQL SQLSTATE, when the server produced one.
    pub sqlstate: Option<String>,
    /// A failed `COMMIT`. The transaction outcome is unknown, so the command is
    /// never replayed and the caller must not assume it did not commit.
    pub ambiguous_commit: bool,
}

impl WriteError {
    pub const fn other() -> Self {
        Self {
            sqlstate: None,
            ambiguous_commit: false,
        }
    }

    pub const fn ambiguous() -> Self {
        Self {
            sqlstate: None,
            ambiguous_commit: true,
        }
    }

    /// SQLSTATE 40001 and 40P01 are the only failures a full rerun may repeat.
    pub fn is_retryable(&self) -> bool {
        RETRYABLE_SQLSTATES.contains(&self.sqlstate.as_deref().unwrap_or_default())
    }
}

/// One committed command result, or the stored result a replay returned.
#[derive(Clone, Debug, PartialEq)]
pub struct CommittedCommand {
    pub response_status: u16,
    pub response_body: Value,
    /// `true` when a stored receipt answered this request and nothing ran again.
    pub replayed: bool,
    /// How many trades a fresh create matched, so post-commit conversion
    /// delivery can schedule one event per trade. Always zero elsewhere and
    /// on replay, where no fresh effect ran.
    pub matched_trades: usize,
}

impl CommittedCommand {
    /// Every command that does not compose inline matching reports none.
    pub fn new(status: u16, body: Value, replayed: bool) -> Self {
        Self {
            response_status: status,
            response_body: body,
            replayed,
            matched_trades: 0,
        }
    }
}

/// The one database port of the order-book write boundary.
///
/// Each method is one reviewed statement group, so the shell never composes
/// SQL and no caller can acquire a lock or write a row on its own. The live
/// PostgreSQL session implements it, and the boundary tests drive the shell
/// through a recording double.
trait WriteSession {
    #[cfg(feature = "contract-tests")]
    fn prepare_response<'a>(&'a mut self) -> BoxFuture<'a, Result<(), WriteError>> {
        Box::pin(async { Ok(()) })
    }
    /// Set the transaction-local lock and statement bounds.
    fn lock_bounds<'a>(&'a mut self) -> BoxFuture<'a, Result<(), WriteError>>;
    /// Take the transaction-scoped idempotency advisory lock.
    fn lock_idempotency<'a>(&'a mut self, lock_key: i64) -> BoxFuture<'a, Result<(), WriteError>>;
    /// Take one transaction-scoped market-slice advisory lock.
    fn lock_slice<'a>(&'a mut self, lock_key: i64) -> BoxFuture<'a, Result<(), WriteError>>;
    /// Read the stored receipt for one actor, operation and key.
    fn load_receipt<'a>(
        &'a mut self,
        actor_user_id: Uuid,
        operation: &'a str,
        idempotency_key: &'a str,
    ) -> BoxFuture<'a, Result<Option<Receipt>, WriteError>>;
    /// Lock one `orderbook_orders` row. `false` means the row does not exist.
    fn lock_order_row<'a>(&'a mut self, order_id: Uuid) -> BoxFuture<'a, Result<bool, WriteError>>;
    /// Lock one actor user row.
    fn lock_actor_user<'a>(&'a mut self, user_id: Uuid) -> BoxFuture<'a, Result<(), WriteError>>;
    /// Lock one organization row.
    fn lock_organization<'a>(
        &'a mut self,
        organization_id: Uuid,
    ) -> BoxFuture<'a, Result<(), WriteError>>;
    /// Insert one participant-scoped outbox event.
    fn insert_outbox<'a>(
        &'a mut self,
        event: &'a OutboxEvent,
    ) -> BoxFuture<'a, Result<(), WriteError>>;
    /// Insert the receipt for a successful command.
    fn insert_receipt<'a>(
        &'a mut self,
        receipt: &'a ReceiptRecord,
    ) -> BoxFuture<'a, Result<(), WriteError>>;
    /// Commit. A failure here is ambiguous.
    fn commit<'a>(&'a mut self) -> BoxFuture<'a, Result<(), WriteError>>;
    /// Roll back the current attempt.
    fn rollback<'a>(&'a mut self) -> BoxFuture<'a, Result<(), WriteError>>;
}

/// Which lock the attempt was taking, so a contention failure maps to its own
/// reviewed message instead of one shared refusal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LockPhase {
    Transaction,
    Idempotency,
    Slice,
    Row,
}

/// The per-attempt projection of one command.
struct WritePlan {
    operation: Operation,
    actor_user_id: Uuid,
    effective_organization_id: Uuid,
    support_context_id: Option<Uuid>,
    idempotency_key: Option<String>,
    request_hash: String,
    resource_id: Uuid,
}

enum AttemptOutcome {
    Committed(CommittedCommand),
    Replayed(CommittedCommand),
}

enum AttemptFailure {
    /// A failed commit: never replayed, never rolled back.
    Ambiguous,
    OrderNotFound,
    ReplayConflict,
    Refusal(ApiError),
    ReceiptRace,
    Database {
        error: WriteError,
        phase: LockPhase,
    },
}

/// Run one command to a committed result, or to its stored replay, through the
/// one write boundary.
pub async fn execute_order_command(
    state: &AppState,
    context: CommandContext,
    command: OrderCommand,
) -> Result<CommittedCommand, ApiError> {
    let _ = (state, context, command);
    // Market HTTP writes stay on Python. A caller cannot manufacture a receipt
    // or an event for an operation this phase does not implement.
    Err(expected(
        StatusCode::NOT_IMPLEMENTED,
        "Rust order commands are not enabled",
    ))
}

/// Private transaction scaffold. No production command uses it in Task 20.
/// Tests exercise the lock, retry, receipt and outbox protocol.
async fn run_write_unit<S, F>(
    mut opener: F,
    context: CommandContext,
    command: OrderCommand,
) -> Result<CommittedCommand, ApiError>
where
    S: WriteSession + Send + 'static,
    F: FnMut() -> BoxFuture<'static, Result<S, WriteError>> + Send + 'static,
{
    let effective_organization_id = context
        .effective_organization_id
        .ok_or_else(|| expected(StatusCode::FORBIDDEN, MARKET_ORGANIZATION_REQUIRED))?;
    let idempotency_key = match context.idempotency_key.as_deref() {
        Some(raw) => Some(normalize_idempotency_key(raw)?),
        None => None,
    };
    let plan = WritePlan {
        operation: command.operation,
        actor_user_id: context.actor_user_id,
        effective_organization_id,
        support_context_id: context.support_context_id,
        idempotency_key,
        request_hash: command_request_hash(&command.payload),
        resource_id: command.resource_id,
    };
    let slice_keys = ordered_slice_lock_keys(&command.locks.slices)?;

    for attempt in 0..DEFAULT_MARKET_TRANSACTION_ATTEMPTS {
        let mut session = match opener().await {
            Ok(session) => session,
            Err(error) => return Err(map_database_failure(LockPhase::Transaction, &error)),
        };
        match run_attempt(&mut session, &plan, &slice_keys, &command).await {
            Ok(AttemptOutcome::Committed(committed)) => return Ok(committed),
            Ok(AttemptOutcome::Replayed(committed)) => {
                // A replay wrote nothing, so end the transaction without
                // committing: no outbox event can be emitted a second time.
                let _ = session.rollback().await;
                return Ok(committed);
            }
            Err(AttemptFailure::Ambiguous) => {
                return Err(market_refusal(
                    super::error::MarketErrorCode::CommitOutcomeUnknown,
                ));
            }
            Err(AttemptFailure::Refusal(error)) => {
                let _ = session.rollback().await;
                return Err(error);
            }
            Err(AttemptFailure::ReceiptRace) => {
                // The losing transaction includes effects: discard all of them.
                session.rollback().await.map_err(|_| ApiError::database())?;
                let mut reader = opener().await.map_err(|_| ApiError::database())?;
                let result = async {
                    let key = plan
                        .idempotency_key
                        .as_deref()
                        .ok_or_else(ApiError::database)?;
                    let receipt = reader
                        .load_receipt(plan.actor_user_id, plan.operation.as_str(), key)
                        .await
                        .map_err(|_| ApiError::database())?
                        .ok_or_else(ApiError::database)?;
                    validate_plan_receipt(&receipt, &plan)?;
                    Ok(CommittedCommand::new(
                        receipt.response_status,
                        receipt.response_body,
                        true,
                    ))
                }
                .await;
                reader.rollback().await.map_err(|_| ApiError::database())?;
                return result;
            }
            Err(AttemptFailure::OrderNotFound) => {
                let _ = session.rollback().await;
                return Err(expected(StatusCode::NOT_FOUND, ORDER_NOT_FOUND_MESSAGE));
            }
            Err(AttemptFailure::ReplayConflict) => {
                let _ = session.rollback().await;
                return Err(expected(StatusCode::CONFLICT, REPLAY_CONFLICT_MESSAGE));
            }
            Err(AttemptFailure::Database { error, phase }) => {
                // Exactly one rollback per failed attempt.
                let _ = session.rollback().await;
                if error.is_retryable() {
                    if attempt + 1 >= DEFAULT_MARKET_TRANSACTION_ATTEMPTS {
                        return Err(expected(
                            StatusCode::SERVICE_UNAVAILABLE,
                            SERIALIZATION_FAILED_MESSAGE,
                        ));
                    }
                    continue;
                }
                return Err(map_database_failure(phase, &error));
            }
        }
    }
    Err(expected(
        StatusCode::SERVICE_UNAVAILABLE,
        SERIALIZATION_FAILED_MESSAGE,
    ))
}

async fn run_attempt<S: WriteSession>(
    session: &mut S,
    plan: &WritePlan,
    slice_keys: &[i64],
    command: &OrderCommand,
) -> Result<AttemptOutcome, AttemptFailure> {
    session
        .lock_bounds()
        .await
        .map_err(|error| AttemptFailure::Database {
            error,
            phase: LockPhase::Transaction,
        })?;

    if let Some(key) = plan.idempotency_key.as_deref() {
        let lock_key = idempotency_lock_key(plan.actor_user_id, plan.operation.as_str(), key);
        session
            .lock_idempotency(lock_key)
            .await
            .map_err(|error| AttemptFailure::Database {
                error,
                phase: LockPhase::Idempotency,
            })?;
        let stored = session
            .load_receipt(plan.actor_user_id, plan.operation.as_str(), key)
            .await
            .map_err(|error| AttemptFailure::Database {
                error,
                phase: LockPhase::Idempotency,
            })?;
        if let Some(stored) = stored {
            validate_plan_receipt(&stored, plan).map_err(AttemptFailure::Refusal)?;
            return Ok(AttemptOutcome::Replayed(CommittedCommand::new(
                stored.response_status,
                stored.response_body,
                true,
            )));
        }
    }

    #[cfg(feature = "contract-tests")]
    session
        .prepare_response()
        .await
        .map_err(|error| AttemptFailure::Database {
            error,
            phase: LockPhase::Row,
        })?;

    for lock_key in slice_keys {
        session
            .lock_slice(*lock_key)
            .await
            .map_err(|error| AttemptFailure::Database {
                error,
                phase: LockPhase::Slice,
            })?;
    }

    for order_id in &command.locks.order_rows {
        if !session
            .lock_order_row(*order_id)
            .await
            .map_err(|error| AttemptFailure::Database {
                error,
                phase: LockPhase::Row,
            })?
        {
            return Err(AttemptFailure::OrderNotFound);
        }
    }

    let mut actor_users = command.locks.actor_users.clone();
    actor_users.sort();
    actor_users.dedup();
    for user_id in actor_users {
        session
            .lock_actor_user(user_id)
            .await
            .map_err(|error| AttemptFailure::Database {
                error,
                phase: LockPhase::Row,
            })?;
    }

    let mut organizations = command.locks.organizations.clone();
    organizations.sort();
    organizations.dedup();
    for organization_id in organizations {
        session
            .lock_organization(organization_id)
            .await
            .map_err(|error| AttemptFailure::Database {
                error,
                phase: LockPhase::Row,
            })?;
    }

    for event in &command.events {
        session
            .insert_outbox(event)
            .await
            .map_err(|error| AttemptFailure::Database {
                error,
                phase: LockPhase::Row,
            })?;
    }
    // Fully own the result before COMMIT. No response read or assembly follows it.
    let prepared = CommittedCommand::new(
        command.response_status,
        command.response_body.clone(),
        false,
    );
    if let Some(key) = plan.idempotency_key.as_deref() {
        let receipt = ReceiptRecord {
            id: Uuid::new_v4(),
            actor_user_id: plan.actor_user_id,
            effective_organization_id: plan.effective_organization_id,
            support_context_id: plan.support_context_id,
            operation: plan.operation,
            idempotency_key: key.to_owned(),
            request_hash: plan.request_hash.clone(),
            resource_id: plan.resource_id,
            response_status: command.response_status,
            response_body: command.response_body.clone(),
        };
        session.insert_receipt(&receipt).await.map_err(|error| {
            if error.sqlstate.as_deref() == Some("receipt-race") {
                AttemptFailure::ReceiptRace
            } else {
                AttemptFailure::Database {
                    error,
                    phase: LockPhase::Row,
                }
            }
        })?;
    }

    session.commit().await.map_err(|error| {
        if error.ambiguous_commit {
            AttemptFailure::Ambiguous
        } else {
            AttemptFailure::Database {
                error,
                phase: LockPhase::Row,
            }
        }
    })?;
    Ok(AttemptOutcome::Committed(prepared))
}

fn expected(status: StatusCode, detail: &str) -> ApiError {
    ApiError {
        status,
        detail: json!(detail),
        retry_after: None,
        kind: ApiErrorKind::Expected,
    }
}

fn map_database_failure(phase: LockPhase, error: &WriteError) -> ApiError {
    match (phase, error.sqlstate.as_deref()) {
        (LockPhase::Idempotency, Some(LOCK_BUSY_SQLSTATE)) => {
            expected(StatusCode::SERVICE_UNAVAILABLE, IDEMPOTENCY_BUSY_MESSAGE)
        }
        (LockPhase::Idempotency, Some(LOCK_TIMEOUT_SQLSTATE)) => {
            expected(StatusCode::SERVICE_UNAVAILABLE, IDEMPOTENCY_TIMEOUT_MESSAGE)
        }
        (LockPhase::Slice, Some(LOCK_BUSY_SQLSTATE)) => {
            expected(StatusCode::CONFLICT, SLICE_BUSY_MESSAGE)
        }
        (LockPhase::Slice, Some(LOCK_TIMEOUT_SQLSTATE)) => {
            expected(StatusCode::SERVICE_UNAVAILABLE, SLICE_TIMEOUT_MESSAGE)
        }
        #[cfg(feature = "contract-tests")]
        (_, Some("admission-refused")) => {
            expected(StatusCode::FORBIDDEN, "Fresh execution refused")
        }
        _ => ApiError::database(),
    }
}

/// The live session. It owns the admission permit and the connection, so a
/// cancelled caller cannot leave an unowned row lock behind.
struct PgWriteSession {
    transaction: Option<sqlx::Transaction<'static, sqlx::Postgres>>,
    _permit: OwnedSemaphorePermit,
    #[cfg(feature = "contract-tests")]
    fixture: Option<Value>,
    #[cfg(feature = "contract-tests")]
    replay_fault: ReplayFault,
    #[cfg(feature = "contract-tests")]
    observation: Arc<ReplayObservation>,
}

impl PgWriteSession {
    fn connection(&mut self) -> Result<&mut PgConnection, WriteError> {
        #[cfg(feature = "contract-tests")]
        if self
            .observation
            .committed
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            self.observation
                .queries_after_commit
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            return Err(WriteError::other());
        }
        self.transaction
            .as_deref_mut()
            .ok_or_else(WriteError::other)
    }

    /// SQLx owns rollback-on-drop, including panic and task cancellation paths.
    async fn finish(&mut self, commit: bool) -> Result<(), WriteError> {
        let Some(transaction) = self.transaction.take() else {
            return Err(WriteError::other());
        };
        if commit {
            // Never return an uncertain commit connection to the pool.
            transaction.commit().await.map_err(|error| {
                // A server ErrorResponse proves failure; lost transport does not.
                if error.as_database_error().is_some() {
                    write_error(&error)
                } else {
                    WriteError::ambiguous()
                }
            })
        } else {
            transaction
                .rollback()
                .await
                .map_err(|error| write_error(&error))
        }
    }
}

impl WriteSession for PgWriteSession {
    #[cfg(feature = "contract-tests")]
    fn prepare_response<'a>(&'a mut self) -> BoxFuture<'a, Result<(), WriteError>> {
        Box::pin(async move {
            match &self.replay_fault {
                ReplayFault::BeforeResponse => Err(WriteError::other()),
                ReplayFault::RejectFresh => Err(WriteError {
                    sqlstate: Some("admission-refused".into()),
                    ambiguous_commit: false,
                }),
                ReplayFault::ReceiptRace(barrier) => {
                    barrier.wait().await;
                    Ok(())
                }
                _ => Ok(()),
            }
        })
    }
    fn lock_bounds<'a>(&'a mut self) -> BoxFuture<'a, Result<(), WriteError>> {
        Box::pin(async move {
            // Values come from the reviewed constants, so the executed text and
            // the pinned spec text cannot drift apart.
            let statements = [
                format!("SET LOCAL lock_timeout = '{MARKET_LOCK_TIMEOUT}'"),
                format!("SET LOCAL statement_timeout = '{MARKET_STATEMENT_TIMEOUT}'"),
            ];
            let connection = self.connection()?;
            for statement in statements {
                sqlx::query(sqlx::AssertSqlSafe(statement))
                    .execute(&mut *connection)
                    .await
                    .map_err(|error| write_error(&error))?;
            }
            Ok(())
        })
    }

    fn lock_idempotency<'a>(&'a mut self, lock_key: i64) -> BoxFuture<'a, Result<(), WriteError>> {
        Box::pin(async move {
            #[cfg(feature = "contract-tests")]
            if matches!(self.replay_fault, ReplayFault::ReceiptRace(_)) {
                return Ok(());
            }
            let connection = self.connection()?;
            sqlx::query("SELECT pg_advisory_xact_lock($1)")
                .bind(lock_key)
                .execute(&mut *connection)
                .await
                .map_err(|error| write_error(&error))?;
            Ok(())
        })
    }

    fn lock_slice<'a>(&'a mut self, lock_key: i64) -> BoxFuture<'a, Result<(), WriteError>> {
        Box::pin(async move {
            let connection = self.connection()?;
            sqlx::query("SELECT pg_advisory_xact_lock($1)")
                .bind(lock_key)
                .execute(&mut *connection)
                .await
                .map_err(|error| write_error(&error))?;
            Ok(())
        })
    }

    fn load_receipt<'a>(
        &'a mut self,
        actor_user_id: Uuid,
        operation: &'a str,
        idempotency_key: &'a str,
    ) -> BoxFuture<'a, Result<Option<Receipt>, WriteError>> {
        Box::pin(async move {
            let connection = self.connection()?;
            let row = sqlx::query(
                "SELECT request_hash, effective_organization_id, support_context_id, resource_type, \
                 resource_id, response_status, response_body::text AS response_body \
                 FROM market_command_results \
                 WHERE actor_user_id = $1 AND operation = $2 AND idempotency_key = $3",
            )
            .bind(actor_user_id)
            .bind(operation)
            .bind(idempotency_key)
            .fetch_optional(&mut *connection)
            .await
            .map_err(|error| write_error(&error))?;
            let Some(row) = row else {
                return Ok(None);
            };
            let response_status: i16 = row
                .try_get("response_status")
                .map_err(|error| write_error(&error))?;
            let response_body: Option<String> = row
                .try_get("response_body")
                .map_err(|error| write_error(&error))?;
            Ok(Some(Receipt {
                request_hash: row
                    .try_get("request_hash")
                    .map_err(|error| write_error(&error))?,
                effective_organization_id: row
                    .try_get("effective_organization_id")
                    .map_err(|error| write_error(&error))?,
                support_context_id: row
                    .try_get("support_context_id")
                    .map_err(|error| write_error(&error))?,
                resource_type: row
                    .try_get("resource_type")
                    .map_err(|error| write_error(&error))?,
                resource_id: row
                    .try_get("resource_id")
                    .map_err(|error| write_error(&error))?,
                response_status: u16::try_from(response_status).map_err(|_| WriteError::other())?,
                response_body: decode_body(response_body)?,
            }))
        })
    }

    fn lock_order_row<'a>(&'a mut self, order_id: Uuid) -> BoxFuture<'a, Result<bool, WriteError>> {
        Box::pin(async move {
            let connection = self.connection()?;
            let row = sqlx::query("SELECT id FROM orderbook_orders WHERE id = $1 FOR UPDATE")
                .bind(order_id)
                .fetch_optional(&mut *connection)
                .await
                .map_err(|error| write_error(&error))?;
            Ok(row.is_some())
        })
    }

    fn lock_actor_user<'a>(&'a mut self, user_id: Uuid) -> BoxFuture<'a, Result<(), WriteError>> {
        Box::pin(async move {
            let connection = self.connection()?;
            sqlx::query("SELECT id FROM users WHERE id = $1 FOR UPDATE")
                .bind(user_id)
                .execute(&mut *connection)
                .await
                .map_err(|error| write_error(&error))?;
            Ok(())
        })
    }

    fn lock_organization<'a>(
        &'a mut self,
        organization_id: Uuid,
    ) -> BoxFuture<'a, Result<(), WriteError>> {
        Box::pin(async move {
            let connection = self.connection()?;
            sqlx::query("SELECT id FROM organizations WHERE id = $1 FOR UPDATE")
                .bind(organization_id)
                .execute(&mut *connection)
                .await
                .map_err(|error| write_error(&error))?;
            Ok(())
        })
    }

    fn insert_outbox<'a>(
        &'a mut self,
        event: &'a OutboxEvent,
    ) -> BoxFuture<'a, Result<(), WriteError>> {
        Box::pin(async move {
            let participants = serde_json::to_string(&event.participant_org_ids)
                .map_err(|_| WriteError::other())?;
            let payload = serde_json::to_string(&event.payload).map_err(|_| WriteError::other())?;
            let event_id = Uuid::new_v4();
            #[cfg(feature = "contract-tests")]
            let event_id = self
                .fixture
                .as_ref()
                .map(|v| v["id"].as_str().unwrap().parse().unwrap())
                .unwrap_or(event_id);
            let statement = "INSERT INTO market_event_outbox (id, event_type, aggregate_type, aggregate_id, participant_org_ids, payload) VALUES ($1, $2, $3, $4, $5::json, $6::json)";
            #[cfg(feature = "contract-tests")]
            let statement = if self.fixture.is_some() {
                "INSERT INTO market_event_outbox (id, event_type, aggregate_type, aggregate_id, participant_org_ids, payload, created_at) VALUES ($1, $2, $3, $4, $5::json, $6::json, '2026-10-19T00:00:00Z')"
            } else {
                statement
            };
            let connection = self.connection()?;
            sqlx::query(statement)
                .bind(event_id)
                .bind(&event.event_type)
                .bind(&event.aggregate_type)
                .bind(&event.aggregate_id)
                .bind(participants)
                .bind(payload)
                .execute(&mut *connection)
                .await
                .map_err(|error| write_error(&error))?;
            wake_market_event_dispatchers(connection)
                .await
                .map_err(|error| write_error(&error))?;
            Ok(())
        })
    }

    fn insert_receipt<'a>(
        &'a mut self,
        receipt: &'a ReceiptRecord,
    ) -> BoxFuture<'a, Result<(), WriteError>> {
        Box::pin(async move {
            let response_body =
                serde_json::to_string(&receipt.response_body).map_err(|_| WriteError::other())?;
            #[cfg(feature = "contract-tests")]
            if let Some(fixture) = self.fixture.clone() {
                return contract::insert_fixture_receipt(self, receipt, &fixture).await;
            }
            let connection = self.connection()?;
            sqlx::query(
                "INSERT INTO market_command_results (id, actor_user_id, effective_organization_id, \
                 support_context_id, operation, idempotency_key, request_hash, resource_type, \
                 resource_id, response_status, response_body) \
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11::jsonb)",
            )
            .bind(receipt.id)
            .bind(receipt.actor_user_id)
            .bind(receipt.effective_organization_id)
            .bind(receipt.support_context_id)
            .bind(receipt.operation.as_str())
            .bind(&receipt.idempotency_key)
            .bind(&receipt.request_hash)
            .bind(receipt.operation.resource_type())
            .bind(receipt.resource_id)
            .bind(receipt.response_status as i16)
            .bind(response_body)
            .execute(&mut *connection)
            .await
            .map_err(|error| {
                if is_command_receipt_collision(&error) {
                    WriteError {
                        sqlstate: Some("receipt-race".into()),
                        ambiguous_commit: false,
                    }
                } else {
                    write_error(&error)
                }
            })?;
            Ok(())
        })
    }

    fn commit<'a>(&'a mut self) -> BoxFuture<'a, Result<(), WriteError>> {
        Box::pin(async move {
            #[cfg(feature = "contract-tests")]
            if let ReplayFault::CommitFailure(state) = self.replay_fault {
                self.finish(false).await?;
                return Err(WriteError {
                    sqlstate: Some(state.into()),
                    ambiguous_commit: false,
                });
            }
            self.finish(true).await?;
            #[cfg(feature = "contract-tests")]
            self.observation
                .committed
                .store(true, std::sync::atomic::Ordering::SeqCst);
            // AfterCommit leaves the connection tripwire armed. Any response
            // query now fails and increments the independently observed count.
            #[cfg(feature = "contract-tests")]
            if matches!(self.replay_fault, ReplayFault::LostCommitAck) {
                return Err(WriteError::ambiguous());
            }
            Ok(())
        })
    }

    fn rollback<'a>(&'a mut self) -> BoxFuture<'a, Result<(), WriteError>> {
        Box::pin(self.finish(false))
    }
}

/// Acquire one admission slot, one connection and the command transaction.
async fn open_session(
    permits: Arc<Semaphore>,
    pool: sqlx::PgPool,
) -> Result<PgWriteSession, WriteError> {
    let permit = tokio::time::timeout(Duration::from_secs(30), permits.acquire_owned())
        .await
        .map_err(|_| WriteError::other())?
        .map_err(|_| WriteError::other())?;
    let mut connection = pool.acquire().await.map_err(|error| write_error(&error))?;
    // The scaffold is unused in production. Close its connection on every exit
    // so even a lost COMMIT acknowledgement cannot return it to the pool.
    connection.close_on_drop();
    let mut transaction = sqlx::Transaction::begin(connection, None)
        .await
        .map_err(|error| write_error(&error))?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL READ COMMITTED READ WRITE")
        .execute(&mut *transaction)
        .await
        .map_err(|error| write_error(&error))?;
    Ok(PgWriteSession {
        transaction: Some(transaction),
        _permit: permit,
        #[cfg(feature = "contract-tests")]
        fixture: None,
        #[cfg(feature = "contract-tests")]
        replay_fault: ReplayFault::None,
        #[cfg(feature = "contract-tests")]
        observation: Arc::new(ReplayObservation::default()),
    })
}

fn write_error(error: &sqlx::Error) -> WriteError {
    WriteError {
        sqlstate: error
            .as_database_error()
            .and_then(|failure| failure.code())
            .map(|code| code.to_string()),
        ambiguous_commit: false,
    }
}

#[cfg(test)]
#[path = "transaction_tests.rs"]
mod tests;

fn decode_body(text: Option<String>) -> Result<Value, WriteError> {
    match text {
        None => Ok(Value::Null),
        Some(text) => serde_json::from_str(&text).map_err(|_| WriteError::other()),
    }
}

// Stock operations borrow the caller's transaction after L5/L8 locks. The
// complete ID sets are fixed before the first movement; no late locks occur.
use super::decimal::StockQuantity;
use super::error::{MarketErrorCode, MarketWriteError};
use super::expiry::{ExpiryEffect, ExpirySlice, MAX_EXPIRY_ORDERS};
use chrono::{DateTime, Utc};
use rust_decimal::Decimal;

pub(super) fn inconsistent_stock() -> MarketWriteError {
    MarketWriteError::new(MarketErrorCode::InventoryInconsistent)
}

fn stock_value(value: Decimal) -> Result<Decimal, MarketWriteError> {
    StockQuantity::checked(value)
        .map(|q| q.value())
        .map_err(|_| inconsistent_stock())
}

fn stock_add(a: Decimal, b: Decimal) -> Result<Decimal, MarketWriteError> {
    stock_value(a.checked_add(b).ok_or_else(inconsistent_stock)?)
}

fn stock_sub(a: Decimal, b: Decimal) -> Result<Decimal, MarketWriteError> {
    stock_value(a.checked_sub(b).ok_or_else(inconsistent_stock)?)
}

pub(super) struct StockLedger<'a> {
    conn: &'a mut PgConnection,
    inventory_ids: Vec<Uuid>,
    order_ids: Vec<Uuid>,
}

pub(super) struct StockOrder {
    pub id: Uuid,
    pub organization: Uuid,
    pub item: Option<Uuid>,
    pub status: String,
    pub total: Decimal,
    pub remaining: Decimal,
    pub version: i32,
    pub expires_at: Option<DateTime<Utc>>,
}

impl StockOrder {
    fn live(&self) -> bool {
        matches!(self.status.as_str(), "OPEN" | "PARTIALLY_FILLED")
    }
}

impl<'a> StockLedger<'a> {
    // Only transaction.rs can construct this port. The coordinator has already
    // acquired every declared order and inventory row in ascending UUID order.
    pub(super) fn new(
        conn: &'a mut PgConnection,
        inventory_ids: &[Uuid],
        order_ids: &[Uuid],
    ) -> Self {
        Self {
            conn,
            inventory_ids: inventory_ids.to_vec(),
            order_ids: order_ids.to_vec(),
        }
    }

    fn owns_item(&self, id: Uuid) -> Result<(), MarketWriteError> {
        if self.inventory_ids.contains(&id) {
            Ok(())
        } else {
            Err(inconsistent_stock())
        }
    }

    pub(super) async fn order(&mut self, id: Uuid) -> Result<StockOrder, MarketWriteError> {
        if !self.order_ids.contains(&id) {
            return Err(inconsistent_stock());
        }
        let row = sqlx::query("SELECT id,organization_id,inventory_item_id,status::text AS status,quantity_mt,remaining_quantity_mt,version,expires_at FROM orderbook_orders WHERE id=$1")
            .bind(id).fetch_optional(&mut *self.conn).await?.ok_or_else(inconsistent_stock)?;
        let order = StockOrder {
            id: row.try_get("id")?,
            organization: row.try_get("organization_id")?,
            item: row.try_get("inventory_item_id")?,
            status: row.try_get("status")?,
            total: row.try_get("quantity_mt")?,
            remaining: row.try_get("remaining_quantity_mt")?,
            version: row.try_get("version")?,
            expires_at: row.try_get("expires_at")?,
        };
        if let Some(item) = order.item {
            self.owns_item(item)?;
        }
        stock_value(order.remaining)?;
        super::decimal::OrderQuantity::checked(order.total).map_err(|_| inconsistent_stock())?;
        if order.remaining > order.total || order.version < 1 {
            return Err(inconsistent_stock());
        }
        Ok(order)
    }

    async fn balance(&mut self, item: Uuid) -> Result<(Decimal, Decimal), MarketWriteError> {
        self.owns_item(item)?;
        let row = sqlx::query("SELECT current_stock_mt,reserved_stock_mt,incoming_stock_mt FROM inventory_items WHERE id=$1")
            .bind(item).fetch_optional(&mut *self.conn).await?.ok_or_else(inconsistent_stock)?;
        let current = stock_value(row.try_get("current_stock_mt")?)?;
        let reserved = stock_value(row.try_get("reserved_stock_mt")?)?;
        stock_value(row.try_get("incoming_stock_mt")?)?;
        Ok((current, reserved))
    }

    async fn committed(&mut self, order: Uuid) -> Result<Decimal, MarketWriteError> {
        let values: Vec<Decimal> = sqlx::query_scalar("SELECT quantity_mt FROM trades WHERE (bid_order_id=$1 OR ask_order_id=$1) AND status::text IN ('PENDING_CONFIRMATION','CONFIRMED','DELIVERED','PAID')")
            .bind(order).fetch_all(&mut *self.conn).await?;
        let mut total = Decimal::ZERO;
        for value in values {
            super::decimal::TradeQuantity::checked(value).map_err(|_| inconsistent_stock())?;
            total = stock_add(total, value)?;
        }
        Ok(total)
    }

    async fn check_order_remainder(
        &mut self,
        order: &StockOrder,
        remaining: Decimal,
        live: bool,
    ) -> Result<(), MarketWriteError> {
        stock_value(remaining)?;
        if remaining > order.total {
            return Err(inconsistent_stock());
        }
        if live {
            let expected = stock_sub(order.total, self.committed(order.id).await?)?;
            if expected != remaining {
                return Err(inconsistent_stock());
            }
            debug_assert_eq!(expected, remaining);
        }
        Ok(())
    }

    async fn expected_reserved(&mut self, item: Uuid) -> Result<Decimal, MarketWriteError> {
        self.projected_reserved(item, None).await
    }

    async fn projected_reserved(
        &mut self,
        item: Uuid,
        change: Option<(Uuid, Decimal, &str)>,
    ) -> Result<Decimal, MarketWriteError> {
        let orders = sqlx::query("SELECT id,quantity_mt,remaining_quantity_mt,status::text AS status FROM orderbook_orders WHERE inventory_item_id=$1")
            .bind(item).fetch_all(&mut *self.conn).await?;
        let mut expected = Decimal::ZERO;
        for row in orders {
            let id: Uuid = row.try_get("id")?;
            let total: Decimal = row.try_get("quantity_mt")?;
            let stored_remaining = stock_value(row.try_get("remaining_quantity_mt")?)?;
            super::decimal::OrderQuantity::checked(total).map_err(|_| inconsistent_stock())?;
            let stored_status: String = row.try_get("status")?;
            let (remaining, status) = match change {
                Some((changed, remaining, status)) if changed == id => {
                    (stock_value(remaining)?, status)
                }
                _ => (stored_remaining, stored_status.as_str()),
            };
            if remaining > total {
                return Err(inconsistent_stock());
            }
            if matches!(status, "OPEN" | "PARTIALLY_FILLED") {
                let calculated = stock_sub(total, self.committed(id).await?)?;
                if calculated != remaining {
                    return Err(inconsistent_stock());
                }
                debug_assert_eq!(calculated, remaining);
                expected = stock_add(expected, remaining)?;
            }
        }
        let pending: Vec<Decimal> = sqlx::query_scalar("SELECT t.quantity_mt FROM trades t WHERE t.status::text='PENDING_CONFIRMATION' AND EXISTS (SELECT 1 FROM orderbook_orders o WHERE o.inventory_item_id=$1 AND (o.id=t.bid_order_id OR o.id=t.ask_order_id))")
            .bind(item).fetch_all(&mut *self.conn).await?;
        for value in pending {
            super::decimal::TradeQuantity::checked(value).map_err(|_| inconsistent_stock())?;
            expected = stock_add(expected, value)?;
        }
        Ok(expected)
    }

    /// Checks every locked item's identity and every declared live order. The
    /// per-order check also applies to orders without inventory backing.
    pub(super) async fn verify_invariants(&mut self) -> Result<(), MarketWriteError> {
        for id in self.inventory_ids.clone() {
            let (_, reserved) = self.balance(id).await?;
            let expected = self.expected_reserved(id).await?;
            if reserved != expected {
                return Err(inconsistent_stock());
            }
            debug_assert_eq!(reserved, expected);
        }
        for id in self.order_ids.clone() {
            let order = self.order(id).await?;
            self.check_order_remainder(&order, order.remaining, order.live())
                .await?;
        }
        Ok(())
    }

    async fn write_balance(
        &mut self,
        item: Uuid,
        current: Decimal,
        reserved: Decimal,
    ) -> Result<(), MarketWriteError> {
        stock_value(current)?;
        stock_value(reserved)?;
        let expected = self.expected_reserved(item).await?;
        if reserved != expected {
            return Err(inconsistent_stock());
        }
        debug_assert_eq!(reserved, expected);
        sqlx::query(
            "UPDATE inventory_items SET current_stock_mt=$2,reserved_stock_mt=$3 WHERE id=$1",
        )
        .bind(item)
        .bind(current)
        .bind(reserved)
        .execute(&mut *self.conn)
        .await?;
        self.verify_invariants().await
    }

    /// The caller has staged the matching order/trade changes in this same
    /// transaction. Check their projected identity before the inventory write.
    pub(super) async fn reserve(
        &mut self,
        item: Uuid,
        quantity: StockQuantity,
    ) -> Result<(), MarketWriteError> {
        let (current, reserved) = self.balance(item).await?;
        let next_current = stock_sub(current, quantity.value())?;
        let next_reserved = stock_add(reserved, quantity.value())?;
        self.write_balance(item, next_current, next_reserved).await
    }

    pub(super) async fn release(
        &mut self,
        item: Uuid,
        quantity: StockQuantity,
        to_current: bool,
    ) -> Result<(), MarketWriteError> {
        let (current, reserved) = self.balance(item).await?;
        let next_current = if to_current {
            stock_add(current, quantity.value())?
        } else {
            current
        };
        let next_reserved = stock_sub(reserved, quantity.value())?;
        self.write_balance(item, next_current, next_reserved).await
    }

    pub(super) async fn consume_reserved(
        &mut self,
        item: Uuid,
        quantity: StockQuantity,
    ) -> Result<(), MarketWriteError> {
        self.release(item, quantity, false).await
    }

    /// Withdraw a live order's unfilled remainder. `bump_version` follows the
    /// caller's rule for invalidating reviewed terms; Python bumps the version
    /// only for assisted orders and executable B100 (`bump_version()`).
    pub(super) async fn withdraw_order(
        &mut self,
        order: &StockOrder,
        status: &str,
        bump_version: bool,
    ) -> Result<(), MarketWriteError> {
        if !order.live() || !matches!(status, "CANCELLED" | "EXPIRED") {
            return Err(inconsistent_stock());
        }
        self.verify_invariants().await?;
        let version = if bump_version {
            order
                .version
                .checked_add(1)
                .ok_or_else(inconsistent_stock)?
        } else {
            order.version
        };
        // Validate the resulting stock before changing either row.
        if let Some(item) = order.item {
            let (current, reserved) = self.balance(item).await?;
            stock_add(current, order.remaining)?;
            let projected = stock_sub(reserved, order.remaining)?;
            let expected = self
                .projected_reserved(item, Some((order.id, order.remaining, status)))
                .await?;
            if projected != expected {
                return Err(inconsistent_stock());
            }
        }
        sqlx::query("UPDATE orderbook_orders SET status=$2,version=$3 WHERE id=$1")
            .bind(order.id)
            .bind(status)
            .bind(version)
            .execute(&mut *self.conn)
            .await?;
        if let Some(item) = order.item {
            self.release(
                item,
                StockQuantity::checked(order.remaining).map_err(|_| inconsistent_stock())?,
                true,
            )
            .await?;
        }
        self.verify_invariants().await
    }

    /// The caller has changed exactly one committed trade to DECLINED/CANCELLED.
    /// Restore its quantity without resurrecting a terminal or elapsed order.
    pub(super) async fn restore_order_remainder(
        &mut self,
        id: Uuid,
        quantity: StockQuantity,
        now: DateTime<Utc>,
    ) -> Result<(), MarketWriteError> {
        let order = self.order(id).await?;
        let remaining = stock_add(order.remaining, quantity.value())?;
        let restorable = matches!(
            order.status.as_str(),
            "OPEN" | "PARTIALLY_FILLED" | "FILLED"
        );
        self.check_order_remainder(&order, remaining, restorable)
            .await?;
        let elapsed = restorable && order.expires_at.is_some_and(|at| at <= now);
        let release = if elapsed {
            remaining
        } else if !restorable {
            quantity.value()
        } else {
            Decimal::ZERO
        };
        if let Some(item) = order.item {
            let (current, reserved) = self.balance(item).await?;
            stock_add(current, release)?;
            stock_sub(reserved, release)?;
        }
        let status = if elapsed {
            "EXPIRED"
        } else if restorable {
            if remaining == order.total {
                "OPEN"
            } else if remaining.is_zero() {
                "FILLED"
            } else {
                "PARTIALLY_FILLED"
            }
        } else {
            order.status.as_str()
        };
        if let Some(item) = order.item {
            let (_, reserved) = self.balance(item).await?;
            let projected = stock_sub(reserved, release)?;
            let expected = self
                .projected_reserved(item, Some((id, remaining, status)))
                .await?;
            if projected != expected {
                return Err(inconsistent_stock());
            }
        }
        let version = order
            .version
            .checked_add(1)
            .ok_or_else(inconsistent_stock)?;
        // Every order change records its instant, as the model's update hook does.
        sqlx::query(
            "UPDATE orderbook_orders SET remaining_quantity_mt=$2,status=$3,version=$4,updated_at=$5 WHERE id=$1",
        )
        .bind(id)
        .bind(remaining)
        .bind(status)
        .bind(version)
        .bind(now)
        .execute(&mut *self.conn)
        .await?;
        if let Some(item) = order.item
            && !release.is_zero()
        {
            self.release(
                item,
                StockQuantity::checked(release).map_err(|_| inconsistent_stock())?,
                true,
            )
            .await?;
        }
        self.verify_invariants().await
    }

    pub(super) async fn expire_slice(
        &mut self,
        slice: &ExpirySlice<'_>,
        now: DateTime<Utc>,
    ) -> Result<Vec<ExpiryEffect>, MarketWriteError> {
        super::expiry::expire_slice(self, slice, now).await
    }

    pub(super) async fn expired_orders(
        &mut self,
        slice: &ExpirySlice<'_>,
        now: DateTime<Utc>,
    ) -> Result<Vec<StockOrder>, MarketWriteError> {
        let ids: Vec<Uuid> = sqlx::query_scalar("SELECT id FROM orderbook_orders WHERE product_id=$1 AND delivery_point_id IS NOT DISTINCT FROM $2 AND availability_window=$3 AND side::text=$4 AND status::text IN ('OPEN','PARTIALLY_FILLED') AND expires_at <= $5 ORDER BY id LIMIT $6")
            .bind(slice.product_id).bind(slice.delivery_point_id).bind(slice.availability_window).bind(slice.side).bind(now).bind(MAX_EXPIRY_ORDERS as i64)
            .fetch_all(&mut *self.conn).await?;
        let mut orders = Vec::with_capacity(ids.len());
        for id in ids {
            orders.push(self.order(id).await?);
        }
        Ok(orders)
    }
}

/// A bounded snapshot of the selected expiry rows and their inventory totals.
/// Aggregate inputs stay in PostgreSQL; only one result per selected key leaves it.
pub(super) struct ExpiryBatch<'a> {
    conn: &'a mut PgConnection,
    pub orders: Vec<StockOrder>,
    balances: std::collections::BTreeMap<Uuid, (Decimal, Decimal, Decimal)>,
}

impl ExpiryBatch<'_> {
    pub(super) async fn withdraw(&mut self, order: &StockOrder) -> Result<(), MarketWriteError> {
        let version = order
            .version
            .checked_add(1)
            .ok_or_else(inconsistent_stock)?;
        let balance = if let Some(item) = order.item {
            let (current, reserved, expected) =
                *self.balances.get(&item).ok_or_else(inconsistent_stock)?;
            let next = (
                stock_add(current, order.remaining)?,
                stock_sub(reserved, order.remaining)?,
                stock_sub(expected, order.remaining)?,
            );
            if next.1 != next.2 {
                return Err(inconsistent_stock());
            }
            debug_assert_eq!(next.1, next.2);
            Some((item, next))
        } else {
            None
        };
        sqlx::query(
            "UPDATE orderbook_orders SET status='EXPIRED',version=$2,updated_at=now() WHERE id=$1",
        )
        .bind(order.id)
        .bind(version)
        .execute(&mut *self.conn)
        .await?;
        if let Some((item, next)) = balance {
            sqlx::query(
                "UPDATE inventory_items SET current_stock_mt=$2,reserved_stock_mt=$3 WHERE id=$1",
            )
            .bind(item)
            .bind(next.0)
            .bind(next.1)
            .execute(&mut *self.conn)
            .await?;
            self.balances.insert(item, next);
        }
        Ok(())
    }
}

impl StockLedger<'_> {
    pub(super) async fn prepare_expiry(
        &mut self,
        slice: &ExpirySlice<'_>,
        now: DateTime<Utc>,
    ) -> Result<ExpiryBatch<'_>, MarketWriteError> {
        let rows = sqlx::query("SELECT id,organization_id,inventory_item_id,status::text AS status,quantity_mt,remaining_quantity_mt,version,expires_at FROM orderbook_orders WHERE product_id=$1 AND delivery_point_id IS NOT DISTINCT FROM $2 AND availability_window=$3 AND side::text=$4 AND status::text IN ('OPEN','PARTIALLY_FILLED') AND expires_at <= $5 ORDER BY id LIMIT $6")
            .bind(slice.product_id).bind(slice.delivery_point_id).bind(slice.availability_window).bind(slice.side).bind(now).bind(MAX_EXPIRY_ORDERS as i64)
            .fetch_all(&mut *self.conn).await?;
        let mut orders = Vec::with_capacity(rows.len());
        for row in rows {
            let order = StockOrder {
                id: row.try_get("id")?,
                organization: row.try_get("organization_id")?,
                item: row.try_get("inventory_item_id")?,
                status: row.try_get("status")?,
                total: row.try_get("quantity_mt")?,
                remaining: row.try_get("remaining_quantity_mt")?,
                version: row.try_get("version")?,
                expires_at: row.try_get("expires_at")?,
            };
            if !self.order_ids.contains(&order.id) {
                return Err(inconsistent_stock());
            }
            if let Some(item) = order.item {
                self.owns_item(item)?;
            }
            stock_value(order.remaining)?;
            super::decimal::OrderQuantity::checked(order.total)
                .map_err(|_| inconsistent_stock())?;
            if order.remaining > order.total || order.version < 1 || order.version == i32::MAX {
                return Err(inconsistent_stock());
            }
            orders.push(order);
        }
        let ids: Vec<Uuid> = orders.iter().map(|order| order.id).collect();
        let items: Vec<Uuid> = orders
            .iter()
            .filter_map(|order| order.item)
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect();
        // Each aggregate returns one row per selected order, irrespective of its
        // trade history. No LIMIT truncates the quantity being validated.
        let commitments = sqlx::query("SELECT o.id,COALESCE(sum(t.quantity_mt),0) AS committed,COALESCE(bool_and(t.quantity_mt>0 AND t.quantity_mt<=100000 AND scale(t.quantity_mt)<=2),true) AS valid FROM orderbook_orders o LEFT JOIN trades t ON (t.bid_order_id=o.id OR t.ask_order_id=o.id) AND t.status::text IN ('PENDING_CONFIRMATION','CONFIRMED','DELIVERED','PAID') WHERE o.id=ANY($1) GROUP BY o.id")
            .bind(&ids).fetch_all(&mut *self.conn).await?;
        let mut committed = std::collections::BTreeMap::new();
        for row in commitments {
            if !row.try_get::<bool, _>("valid")? {
                return Err(inconsistent_stock());
            }
            committed.insert(
                row.try_get::<Uuid, _>("id")?,
                stock_value(row.try_get("committed")?)?,
            );
        }
        for order in &orders {
            let expected = stock_sub(
                order.total,
                *committed.get(&order.id).ok_or_else(inconsistent_stock)?,
            )?;
            if expected != order.remaining {
                return Err(inconsistent_stock());
            }
            debug_assert_eq!(expected, order.remaining);
        }
        // Existing indexes and the selected inventory keys bound the result.
        // Pending quantities on terminal orders remain part of the reservation.
        let totals = sqlx::query("SELECT i.id,i.current_stock_mt,i.reserved_stock_mt,i.incoming_stock_mt,COALESCE(l.remaining,0)+COALESCE(p.pending,0) AS expected,COALESCE(l.valid,true) AND COALESCE(p.valid,true) AS valid FROM inventory_items i LEFT JOIN LATERAL (SELECT sum(o.remaining_quantity_mt) AS remaining,bool_and(o.remaining_quantity_mt>=0 AND o.remaining_quantity_mt<=o.quantity_mt AND o.quantity_mt>0 AND o.quantity_mt<=100000 AND scale(o.remaining_quantity_mt)<=2 AND scale(o.quantity_mt)<=2 AND o.remaining_quantity_mt=o.quantity_mt-COALESCE((SELECT sum(c.quantity_mt) FROM trades c WHERE (c.bid_order_id=o.id OR c.ask_order_id=o.id) AND c.status::text IN ('PENDING_CONFIRMATION','CONFIRMED','DELIVERED','PAID')),0)) AS valid FROM orderbook_orders o WHERE o.inventory_item_id=i.id AND o.status::text IN ('OPEN','PARTIALLY_FILLED')) l ON true LEFT JOIN LATERAL (SELECT sum(t.quantity_mt) AS pending,bool_and(t.quantity_mt>0 AND t.quantity_mt<=100000 AND scale(t.quantity_mt)<=2) AS valid FROM trades t WHERE t.status::text='PENDING_CONFIRMATION' AND EXISTS (SELECT 1 FROM orderbook_orders o WHERE o.inventory_item_id=i.id AND (o.id=t.bid_order_id OR o.id=t.ask_order_id))) p ON true WHERE i.id=ANY($1)")
            .bind(&items).fetch_all(&mut *self.conn).await?;
        let mut balances = std::collections::BTreeMap::new();
        for row in totals {
            let id: Uuid = row.try_get("id")?;
            let current = stock_value(row.try_get("current_stock_mt")?)?;
            let reserved = stock_value(row.try_get("reserved_stock_mt")?)?;
            stock_value(row.try_get("incoming_stock_mt")?)?;
            let expected = stock_value(row.try_get("expected")?)?;
            if !row.try_get::<bool, _>("valid")? || reserved != expected {
                return Err(inconsistent_stock());
            }
            debug_assert_eq!(reserved, expected);
            balances.insert(id, (current, reserved, expected));
        }
        if balances.len() != items.len() {
            return Err(inconsistent_stock());
        }
        // Validate every projected movement before issuing the first write.
        let mut projected = balances.clone();
        for order in &orders {
            if let Some(item) = order.item {
                let (current, reserved, expected) =
                    projected.get_mut(&item).ok_or_else(inconsistent_stock)?;
                *current = stock_add(*current, order.remaining)?;
                *reserved = stock_sub(*reserved, order.remaining)?;
                *expected = stock_sub(*expected, order.remaining)?;
                if *reserved != *expected {
                    return Err(inconsistent_stock());
                }
            }
        }
        Ok(ExpiryBatch {
            conn: self.conn,
            orders,
            balances,
        })
    }
}

#[cfg(feature = "contract-tests")]
pub mod stock_contract {
    use super::*;
    use sqlx::Connection;

    pub async fn lock(conn: &mut PgConnection, ids: &[Uuid]) -> Result<(), MarketWriteError> {
        sqlx::query("SELECT id FROM inventory_items WHERE id=ANY($1) ORDER BY id FOR UPDATE")
            .bind(ids)
            .fetch_all(conn)
            .await?;
        Ok(())
    }

    async fn ledger(conn: &mut PgConnection) -> Result<StockLedger<'_>, MarketWriteError> {
        let orders: Vec<Uuid> =
            sqlx::query_scalar("SELECT id FROM orderbook_orders ORDER BY id FOR UPDATE")
                .fetch_all(&mut *conn)
                .await?;
        let items: Vec<Uuid> =
            sqlx::query_scalar("SELECT id FROM inventory_items ORDER BY id FOR UPDATE")
                .fetch_all(&mut *conn)
                .await?;
        Ok(StockLedger::new(conn, &items, &orders))
    }

    pub async fn verify(conn: &mut PgConnection, ids: &[Uuid]) -> Result<(), MarketWriteError> {
        let mut port = ledger(conn).await?;
        if ids.iter().any(|id| !port.inventory_ids.contains(id)) {
            return Err(inconsistent_stock());
        }
        port.verify_invariants().await
    }

    pub async fn reserve(
        conn: &mut PgConnection,
        id: Uuid,
        q: StockQuantity,
    ) -> Result<(), MarketWriteError> {
        let mut tx = conn.begin().await?;
        let mut port = ledger(&mut tx).await?;
        port.inventory_ids.retain(|item| *item == id);
        let orders: Vec<Uuid> = sqlx::query_scalar(
            "SELECT id FROM orderbook_orders WHERE inventory_item_id=$1 ORDER BY id",
        )
        .bind(id)
        .fetch_all(&mut *port.conn)
        .await?;
        port.order_ids = orders;
        port.reserve(id, q).await?;
        tx.commit().await?;
        Ok(())
    }

    pub async fn consume(
        conn: &mut PgConnection,
        id: Uuid,
        q: StockQuantity,
    ) -> Result<(), MarketWriteError> {
        let mut tx = conn.begin().await?;
        ledger(&mut tx).await?.consume_reserved(id, q).await?;
        tx.commit().await?;
        Ok(())
    }

    pub async fn withdraw(
        conn: &mut PgConnection,
        id: Uuid,
        status: &str,
    ) -> Result<(), MarketWriteError> {
        let mut tx = conn.begin().await?;
        let mut port = ledger(&mut tx).await?;
        let order = port.order(id).await?;
        port.withdraw_order(&order, status, true).await?;
        tx.commit().await?;
        Ok(())
    }

    pub async fn restore(
        conn: &mut PgConnection,
        id: Uuid,
        q: StockQuantity,
        now: DateTime<Utc>,
    ) -> Result<(), MarketWriteError> {
        let mut tx = conn.begin().await?;
        ledger(&mut tx)
            .await?
            .restore_order_remainder(id, q, now)
            .await?;
        tx.commit().await?;
        Ok(())
    }

    pub async fn expire(
        conn: &mut PgConnection,
        product: Uuid,
        delivery: Option<Uuid>,
        window: &str,
        side: &str,
        now: DateTime<Utc>,
    ) -> Result<Vec<ExpiryEffect>, MarketWriteError> {
        let mut tx = conn.begin().await?;
        let order_ids: Vec<Uuid> = sqlx::query_scalar("SELECT id FROM orderbook_orders WHERE product_id=$1 AND delivery_point_id IS NOT DISTINCT FROM $2 AND availability_window=$3 AND side::text=$4 AND status::text IN ('OPEN','PARTIALLY_FILLED') AND expires_at<=$5 ORDER BY id LIMIT 100 FOR UPDATE")
            .bind(product).bind(delivery).bind(window).bind(side).bind(now).fetch_all(&mut *tx).await?;
        let item_ids: Vec<Uuid> = sqlx::query_scalar("SELECT DISTINCT inventory_item_id FROM orderbook_orders WHERE id=ANY($1) AND inventory_item_id IS NOT NULL")
            .bind(&order_ids).fetch_all(&mut *tx).await?;
        lock(&mut tx, &item_ids).await?;
        let result = super::super::expiry::expire_slice(
            &mut StockLedger::new(&mut tx, &item_ids, &order_ids),
            &ExpirySlice {
                product_id: product,
                delivery_point_id: delivery,
                availability_window: window,
                side,
            },
            now,
        )
        .await?;
        tx.commit().await?;
        Ok(result)
    }
}

#[cfg(feature = "contract-tests")]
#[path = "contract.rs"]
pub(super) mod contract;

fn market_refusal(code: super::error::MarketErrorCode) -> ApiError {
    let error = super::error::MarketWriteError::new(code);
    ApiError {
        status: error.status,
        detail: json!({"code":error.code.as_str(),"message":error.message}),
        retry_after: None,
        kind: ApiErrorKind::Expected,
    }
}

fn validate_plan_receipt(receipt: &Receipt, plan: &WritePlan) -> Result<(), ApiError> {
    let context = CommandContext {
        actor_user_id: plan.actor_user_id,
        effective_organization_id: Some(plan.effective_organization_id),
        support_context_id: plan.support_context_id,
        idempotency_key: plan.idempotency_key.clone(),
    };
    validate_receipt(
        receipt,
        &context,
        plan.operation,
        plan.resource_id,
        &plan.request_hash,
    )
    .map_err(|error| market_refusal(error.code))
}

fn is_command_receipt_collision(error: &sqlx::Error) -> bool {
    error.as_database_error().is_some_and(|failure| {
        failure.code().as_deref() == Some("23505")
            && matches!(
                failure.constraint(),
                Some(
                    "uq_market_command_results_actor_operation_key"
                        | "uq_trades_initiator_operation_idempotency"
                )
            )
    })
}

#[cfg(feature = "contract-tests")]
#[derive(Clone, Default)]
pub(super) enum ReplayFault {
    #[default]
    None,
    RejectFresh,
    BeforeResponse,
    AfterCommit,
    LostCommitAck,
    ReceiptRace(Arc<tokio::sync::Barrier>),
    CommitFailure(&'static str),
}

#[cfg(feature = "contract-tests")]
#[derive(Default)]
struct ReplayObservation {
    committed: std::sync::atomic::AtomicBool,
    queries_after_commit: std::sync::atomic::AtomicUsize,
}

#[cfg(feature = "contract-tests")]
pub(super) struct ReplayProbe {
    pub result: Result<CommittedCommand, ApiError>,
    pub attempts: usize,
    pub queries_after_commit: usize,
}

#[cfg(feature = "contract-tests")]
pub(super) async fn replay_probe(
    pool: sqlx::PgPool,
    context: CommandContext,
    command: OrderCommand,
    fault: ReplayFault,
) -> ReplayProbe {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let attempts = Arc::new(AtomicUsize::new(0));
    let count = attempts.clone();
    let observation = Arc::new(ReplayObservation::default());
    let observed = observation.clone();
    let opener = move || -> BoxFuture<'static, Result<PgWriteSession, WriteError>> {
        let pool = pool.clone();
        let mut fault = fault.clone();
        let observation = observed.clone();
        let attempt = count.fetch_add(1, Ordering::SeqCst);
        if attempt > 0 {
            fault = ReplayFault::None;
        }
        Box::pin(async move {
            let mut session = open_session(Arc::new(Semaphore::new(1)), pool).await?;
            session.replay_fault = fault;
            session.observation = observation;
            Ok(session)
        })
    };
    let result = run_write_unit(opener, context, command).await;
    ReplayProbe {
        result,
        attempts: attempts.load(Ordering::SeqCst),
        queries_after_commit: observation.queries_after_commit.load(Ordering::SeqCst),
    }
}

/// Caller supplies the recorded organization after ownership authorization;
/// current organization membership is not publication replay authority.
pub(super) async fn load_inventory_replay(
    connection: &mut PgConnection,
    actor: Uuid,
    organization: Uuid,
    key: &str,
    hash: &str,
) -> Result<Option<Uuid>, super::error::MarketWriteError> {
    let row = sqlx::query("SELECT id, owner_user_id, created_by_actor_user_id, idempotency_request_hash FROM orderbook_orders WHERE organization_id=$1 AND idempotency_operation='inventory.publish' AND idempotency_key=$2")
        .bind(organization).bind(key).fetch_optional(connection).await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let stored_hash: Option<String> = row.try_get("idempotency_request_hash")?;
    super::command::validate_inventory_replay(
        actor,
        row.try_get("owner_user_id")?,
        row.try_get("created_by_actor_user_id")?,
        stored_hash.as_deref().unwrap_or_default(),
        hash,
    )?;
    Ok(Some(row.try_get("id")?))
}

#[cfg(feature = "contract-tests")]
pub(super) async fn inventory_replay_probe(
    pool: &sqlx::PgPool,
    actor: Uuid,
    organization: Uuid,
    key: &str,
    hash: &str,
) -> Result<Option<Uuid>, super::error::MarketWriteError> {
    let mut tx = pool.begin().await?;
    let result = load_inventory_replay(&mut tx, actor, organization, key, hash).await;
    tx.rollback().await?;
    result
}

/// Typed market commands run only inside the sealed, organization-first owner.
pub trait MarketCommand: Send + Sync + 'static {
    type Output: Send + 'static;
    /// Only an order-row create key may use order-owned replay recovery.
    fn uses_order_create_replay(&self) -> bool {
        false
    }
    /// Whether a planned row that is gone when the owner locks it means the
    /// preview is out of date. If so, the attempt ends as preview drift and
    /// the next attempt, within the same attempt bound, plans again; otherwise
    /// the changed plan is refused.
    fn replans_missing_lock_rows(&self) -> bool {
        false
    }
    fn preview_drift_error(&self) -> MarketAttemptError {
        MarketAttemptError::PreviewChanged
    }
    fn recovers_publication_flush(&self) -> bool {
        false
    }
    fn before_publication_recovery(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }
    fn prepare_response(&self, _value: &Self::Output) -> Result<(), MarketAttemptError> {
        Ok(())
    }
    /// Authorize the recorded resource/context and replay before fresh admission.
    /// This hook must not mutate. Recovery invokes only this hook.
    fn replay<'a>(
        &'a self,
        _tx: &'a mut LockedMarketTransaction<'_>,
        _actor: &'a super::AuthenticatedActor,
    ) -> BoxFuture<'a, Result<Option<Self::Output>, MarketAttemptError>> {
        Box::pin(async { Ok(None) })
    }
    fn preview<'a>(
        &'a self,
        conn: &'a mut PgConnection,
        actor: Uuid,
    ) -> BoxFuture<'a, Result<MarketPreview, MarketAttemptError>>;
    fn execute<'a>(
        &'a self,
        tx: &'a mut LockedMarketTransaction<'_>,
        actor: &'a super::AuthenticatedActor,
    ) -> BoxFuture<'a, Result<Self::Output, MarketAttemptError>>;
}

#[derive(Clone, Debug, PartialEq)]
pub struct MarketPreview {
    pub parties: super::locks::PartyLockPreview,
    pub locks: super::locks::OperationLockPlan,
}

pub struct LockedMarketTransaction<'a> {
    conn: &'a mut PgConnection,
    plan: std::borrow::Cow<'a, super::locks::OperationLockPlan>,
    locked: &'a super::locks::Locked,
}
impl LockedMarketTransaction<'_> {
    pub(super) fn freeze<'a>(
        &'a mut self,
        actor: &'a super::AuthenticatedActor,
    ) -> Result<super::freeze::FreezePort<'a>, super::MarketWriteError> {
        super::freeze::FreezePort::new(self.conn, self.locked, actor)
    }
    pub(super) async fn freeze_audit(
        &mut self,
        fact: super::freeze::FreezeAudit,
        context: &super::effects::AuditContext,
    ) -> Result<(), super::MarketWriteError> {
        self.locked.require_economic_phase()?;
        super::effects::append_freeze_audit(self.conn, fact, context).await
    }
    pub(super) fn reassignment<'a>(
        &'a mut self,
        actor: &'a super::AuthenticatedActor,
    ) -> Result<super::reassignment::ReassignmentPort<'a>, super::MarketWriteError> {
        super::reassignment::ReassignmentPort::new(self.conn, self.locked, actor)
    }
    pub(super) fn lifecycle(
        &mut self,
    ) -> Result<super::trade_lifecycle::LifecyclePort<'_>, super::MarketWriteError> {
        super::trade_lifecycle::LifecyclePort::new(self.conn, self.locked)
    }
    pub(super) async fn settlement_context(
        &mut self,
        actor: &super::AuthenticatedActor,
        trade: Uuid,
        pay: bool,
        _now: DateTime<Utc>,
    ) -> Result<super::WriteContext, super::MarketWriteError> {
        let organization = self
            .lifecycle()?
            .settlement_viewer(actor, trade, pay)
            .await?;
        let buyer: Uuid = sqlx::query_scalar("SELECT buyer_id FROM trades WHERE id=$1")
            .bind(trade)
            .fetch_one(&mut *self.conn)
            .await?;
        let side = if organization == buyer {
            super::authority::TradeSide::Buyer
        } else {
            super::authority::TradeSide::Seller
        };
        let access = actor.access();
        super::authority::admission::cleanup_context_for_trade(
            self.conn,
            self.locked,
            crate::auth::VerifiedAccess {
                subject: access.subject,
                expires_at: access.expires_at,
                issued_at: access.issued_at,
                issuance_out_of_range: access.issuance_out_of_range,
            },
            trade,
            side,
        )
        .await
    }
    pub(super) async fn lifecycle_context(
        &mut self,
        actor: &super::AuthenticatedActor,
        organization: Uuid,
        now: DateTime<Utc>,
    ) -> Result<super::WriteContext, super::MarketWriteError> {
        super::authority::admission::order_context(
            self.conn,
            self.locked,
            actor,
            organization,
            None,
            now,
        )
        .await
    }
    pub(super) fn trades(
        &mut self,
    ) -> Result<super::trades::TradePort<'_>, super::MarketWriteError> {
        super::trades::TradePort::new(self.conn, self.locked)
    }
    pub(super) async fn resolve_trade_context(
        &mut self,
        actor: &super::AuthenticatedActor,
        id: Uuid,
        enabled: bool,
        now: chrono::DateTime<chrono::Utc>,
        policy: &crate::MarketPolicy,
        config: &crate::Config,
    ) -> Result<Option<Uuid>, super::MarketWriteError> {
        self.support()?
            .resolve_trade_read(actor, id, enabled, now, policy, config)
            .await
    }
    pub(super) fn support(
        &mut self,
    ) -> Result<super::support::SupportPort<'_>, super::MarketWriteError> {
        self.locked.require_economic_phase()?;
        Ok(super::support::SupportPort::new(self.conn, self.locked))
    }
    pub(super) async fn publication_resources(
        &mut self,
        candidate: &super::matching::OrderRow,
        bound: super::matching::MatchBound<'_>,
        matching: bool,
    ) -> Result<Vec<super::matching::OrderRow>, super::MarketWriteError> {
        self.locked.require_economic_phase()?;
        let (rows, orders, items) = super::inventory::lock_publication_resources(
            self.conn,
            self.locked,
            candidate,
            bound,
            matching,
        )
        .await?;
        self.plan
            .to_mut()
            .record_matching_resources(&orders, &items);
        Ok(rows)
    }
    pub(super) fn register_publication(&mut self, id: Uuid) -> Result<(), super::MarketWriteError> {
        self.locked
            .record_matching_resource(super::locks::LockClass::Order, id)
    }
    pub(super) fn inventory(
        &mut self,
    ) -> Result<super::inventory::InventoryPort<'_>, super::MarketWriteError> {
        self.locked.require_economic_phase()?;
        Ok(super::inventory::InventoryPort::new(self.conn, self.locked))
    }
    #[cfg(feature = "contract-tests")]
    pub(super) fn matching_trace(&self) -> Vec<(super::locks::LockClass, Uuid)> {
        self.locked.matching_trace()
    }
    pub(super) async fn matching_order(
        &mut self,
        id: Uuid,
    ) -> Result<super::matching::OrderRow, super::MarketWriteError> {
        self.locked.require_economic_phase()?;
        super::matching::load_order(self.conn, id).await
    }
    /// `bound` carries the validated catalog policy, the KYC execution switch
    /// and the command's single clock sample.
    pub(super) async fn prepare_match(
        &mut self,
        aggressor: &super::matching::OrderRow,
        bound: super::matching::MatchBound<'_>,
    ) -> Result<super::matching::MatchPlan, super::MarketWriteError> {
        let plan = super::matching::MatchingPort::new(self.conn, &self.plan, self.locked)?
            .plan_match(aggressor, bound)
            .await?;
        let orders = plan.locked_order_ids();
        let items = plan.inventory_ids();
        for id in &orders {
            self.locked
                .record_matching_resource(super::locks::LockClass::Order, *id)?;
        }
        for id in &items {
            sqlx::query("SELECT id FROM inventory_items WHERE id=$1 FOR UPDATE")
                .bind(id)
                .fetch_optional(&mut *self.conn)
                .await?
                .ok_or_else(|| {
                    super::MarketWriteError::new(super::MarketErrorCode::InventoryInconsistent)
                })?;
            self.locked
                .record_matching_resource(super::locks::LockClass::Inventory, *id)?;
        }
        self.plan
            .to_mut()
            .record_matching_resources(&orders, &items);
        Ok(plan)
    }
    pub(super) async fn apply_match(
        &mut self,
        plan: &super::matching::MatchPlan,
    ) -> Result<super::matching::MatchOutcome, super::MarketWriteError> {
        if plan
            .locked_order_ids()
            .iter()
            .any(|id| !self.plan.order_ids().contains(id))
        {
            return Err(super::MarketWriteError::new(
                super::MarketErrorCode::MarketSliceChanged,
            ));
        }
        super::matching::MatchingPort::new(self.conn, &self.plan, self.locked)?
            .apply_plan(plan)
            .await
    }
    /// Complete a prepared match on the same declared resource graph.
    pub(super) async fn complete_match(
        &mut self,
        plan: &super::matching::MatchPlan,
        fees: &crate::subscriptions::FeeConfig,
        is_anonymous: bool,
    ) -> Result<super::matching::MatchOutcome, super::MarketWriteError> {
        self.locked.require_economic_phase()?;
        if plan
            .locked_order_ids()
            .iter()
            .any(|id| !self.plan.order_ids().contains(id))
            || plan
                .inventory_ids()
                .iter()
                .any(|id| !self.plan.inventory_ids().contains(id))
        {
            return Err(super::MarketWriteError::new(
                super::MarketErrorCode::MarketSliceChanged,
            ));
        }
        let outcome =
            super::matching::apply_plan_with_fees(self.conn, plan, Some(fees), is_anonymous)
                .await?;
        for (item, quantity) in plan.reserved_consumption()? {
            StockLedger::new(self.conn, &[item], &[])
                .consume_reserved(item, super::StockQuantity::checked(quantity)?)
                .await?;
        }
        Ok(outcome)
    }
    #[cfg(feature = "contract-tests")]
    pub(super) async fn match_receipt_context(
        &mut self,
        actor: &super::AuthenticatedActor,
        organization: Uuid,
        at: chrono::DateTime<chrono::Utc>,
    ) -> Result<super::WriteContext, super::MarketWriteError> {
        super::authority::admission::order_context(
            self.conn,
            self.locked,
            actor,
            organization,
            None,
            at,
        )
        .await
    }
    pub(super) async fn match_order(
        &mut self,
        aggressor: &super::matching::OrderRow,
        bound: super::matching::MatchBound<'_>,
    ) -> Result<super::matching::MatchOutcome, super::MarketWriteError> {
        let plan = self.prepare_match(aggressor, bound).await?;
        self.apply_match(&plan).await
    }
    /// Post-only assessment of an assisted order before its insert. Candidate
    /// rows are recorded in the lock evidence; nothing is written.
    pub(super) async fn assess_post_only(
        &mut self,
        candidate: &super::matching::OrderRow,
        organization: Uuid,
        bound: super::matching::MatchBound<'_>,
    ) -> Result<super::post_only::PostOnlyAssessment, super::MarketWriteError> {
        super::post_only::PostOnlyPort::new(self.conn, &self.plan, self.locked)?
            .assess(candidate, organization, bound)
            .await
    }
    pub(super) fn commissions(
        &mut self,
        actor: &super::AuthenticatedActor,
    ) -> Result<super::commission::CommissionPort<'_>, super::MarketWriteError> {
        super::commission::CommissionPort::new(self.conn, self.locked, actor)
    }
    /// Borrow only stock rows in the owner's complete locked sets (A's bridge).
    pub(super) fn stock_ledger(&mut self) -> Result<StockLedger<'_>, super::MarketWriteError> {
        self.locked.require_economic_phase()?;
        Ok(StockLedger::new(
            self.conn,
            self.plan.inventory_ids(),
            self.plan.order_ids(),
        ))
    }
    #[cfg(feature = "contract-tests")]
    pub(super) fn from_effect_fixture<'a>(
        conn: &'a mut PgConnection,
        plan: &'a super::locks::OperationLockPlan,
        locked: &'a super::locks::Locked,
    ) -> LockedMarketTransaction<'a> {
        LockedMarketTransaction {
            conn,
            plan: std::borrow::Cow::Borrowed(plan),
            locked,
        }
    }
    /// Borrow the final effect phase of this ordered transaction.
    pub(super) fn effects(
        &mut self,
    ) -> Result<super::effects::EffectPort<'_>, super::MarketWriteError> {
        self.locked.require_economic_phase()?;
        Ok(super::effects::EffectPort::new(
            self.conn,
            self.plan.order_ids(),
            self.locked,
        ))
    }
    pub(super) async fn execution_context(
        &mut self,
        actor: &super::AuthenticatedActor,
        organization: Uuid,
        now: chrono::DateTime<chrono::Utc>,
        gate_enabled: bool,
    ) -> Result<super::WriteContext, super::MarketWriteError> {
        self.locked.require_economic_phase()?;
        let access = crate::auth::VerifiedAccess {
            subject: actor.user_id(),
            expires_at: actor.access().expires_at,
            issued_at: actor.access().issued_at,
            issuance_out_of_range: actor.access().issuance_out_of_range,
        };
        let actor = super::authority::admission::authenticate(
            self.conn,
            self.locked,
            access,
            super::authority::admission::AdmissionClass::Execution,
        )
        .await?;
        super::authority::admission::execution_context(
            self.conn,
            self.locked,
            actor,
            organization,
            None,
            now,
            gate_enabled,
        )
        .await
    }
    #[cfg(feature = "contract-tests")]
    pub(super) async fn effect_descriptor(
        &mut self,
        probe: &super::effects::contract::EffectProbe,
        policy: &crate::MarketPolicy,
        at: chrono::DateTime<chrono::Utc>,
    ) -> Result<super::effects::MutationEffect, super::MarketWriteError> {
        self.locked.require_economic_phase()?;
        super::effects::contract::effect(self.conn, probe, policy, at).await
    }
    #[cfg(feature = "contract-tests")]
    pub(super) async fn effect_stage_order(
        &mut self,
        id: Uuid,
        status: &str,
    ) -> Result<(), super::MarketWriteError> {
        self.locked.require_economic_phase()?;
        if !self.plan.order_ids().contains(&id) {
            return Err(super::MarketWriteError::new(
                super::MarketErrorCode::MarketSliceChanged,
            ));
        }
        sqlx::query(
            "UPDATE orderbook_orders SET status=$2,version=version+1,updated_at=now() WHERE id=$1",
        )
        .bind(id)
        .bind(status)
        .execute(&mut *self.conn)
        .await?;
        Ok(())
    }
    #[cfg(feature = "contract-tests")]
    pub(super) async fn effect_reacquire(
        &mut self,
        plan: &super::locks::OperationLockPlan,
    ) -> Result<(), super::MarketWriteError> {
        self.locked.require_economic_phase()?;
        let _ = plan.acquire(self.conn).await?;
        Ok(())
    }
    pub(super) async fn require_execution(
        &mut self,
        party: &super::authority::admission::PartyRef,
        now: chrono::DateTime<chrono::Utc>,
        gate_enabled: bool,
    ) -> Result<(), super::MarketWriteError> {
        super::authority::admission::require_execution(
            self.conn,
            self.locked,
            party,
            now,
            gate_enabled,
        )
        .await
    }
}

#[derive(Debug)]
pub enum MarketAttemptError {
    Database(sqlx::Error),
    Refusal(super::MarketWriteError),
    PreviewChanged,
    PublicationFlush(sqlx::Error),
    RecoveryAbsent,
}
impl From<sqlx::Error> for MarketAttemptError {
    fn from(error: sqlx::Error) -> Self {
        Self::Database(error)
    }
}
impl From<super::MarketWriteError> for MarketAttemptError {
    fn from(error: super::MarketWriteError) -> Self {
        Self::Refusal(error)
    }
}
impl MarketAttemptError {
    fn retryable(&self) -> bool {
        match self {
            Self::Database(error) | Self::PublicationFlush(error) => error
                .as_database_error()
                .and_then(|error| error.code())
                .is_some_and(|code| matches!(code.as_ref(), "40001" | "40P01")),
            Self::PreviewChanged => true,
            Self::RecoveryAbsent => false,
            Self::Refusal(error) => error.is_retryable(),
        }
    }
    fn response(self) -> super::MarketWriteError {
        match self {
            Self::Database(error) | Self::PublicationFlush(error) => error.into(),
            Self::Refusal(error) => error,
            Self::PreviewChanged => {
                super::MarketWriteError::new(super::MarketErrorCode::TransactionRetryExhausted)
            }
            Self::RecoveryAbsent => {
                super::MarketWriteError::new(super::MarketErrorCode::IdempotencyConflict)
            }
        }
    }
}

/// How a market command gets its read admission permit and its connection.
pub enum CommandPermit {
    /// Wait up to 30 s for a permit of these read admission permits. Each
    /// attempt then takes a connection from the pool.
    Wait(Arc<Semaphore>),
    /// A permit and a pool connection that the caller reserved, because the
    /// caller holds a lock while the command runs. Some pool users hold
    /// connections without a permit, so a free permit does not prove a free
    /// connection. Every attempt of the command, a retry and a recovery
    /// attempt too, runs on the reserved connection, so the command never
    /// waits for the pool. No attempt starts and no commit is sent after
    /// `deadline`.
    Reserved {
        permit: OwnedSemaphorePermit,
        connection: sqlx::pool::PoolConnection<sqlx::Postgres>,
        deadline: tokio::time::Instant,
    },
}

/// The reserved connection of a command between its attempts.
pub(super) struct ReservedConnection {
    /// `None` after an attempt that left the connection unusable.
    connection: Option<sqlx::pool::PoolConnection<sqlx::Postgres>>,
    deadline: tokio::time::Instant,
}

impl ReservedConnection {
    fn new(
        connection: sqlx::pool::PoolConnection<sqlx::Postgres>,
        deadline: tokio::time::Instant,
    ) -> Self {
        Self {
            connection: Some(connection),
            deadline,
        }
    }

    fn deadline_passed(&self) -> bool {
        tokio::time::Instant::now() >= self.deadline
    }

    /// The connection for the next attempt. A reserved command never takes a
    /// pool connection instead: without a usable connection it ends.
    fn take_for_attempt(
        &mut self,
    ) -> Result<sqlx::pool::PoolConnection<sqlx::Postgres>, MarketAttemptError> {
        if self.deadline_passed() {
            return Err(deadline_passed());
        }
        let connection = self.connection.take();
        connection.ok_or_else(|| {
            super::MarketWriteError::new(super::MarketErrorCode::DatabaseError).into()
        })
    }

    /// Keep a connection that an attempt left clean for the next attempt.
    fn give_back(&mut self, connection: sqlx::pool::PoolConnection<sqlx::Postgres>) {
        self.connection = Some(connection);
    }
}

/// The deadline of a reserved command passed. Not retryable.
fn deadline_passed() -> MarketAttemptError {
    super::MarketWriteError::new(super::MarketErrorCode::MarketTimeout).into()
}

/// Cancellation does not release the permit or connection while SQL still runs.
/// Preview drift and genuine aborts rebuild discovery, at most twice.
pub async fn run_market_command<C: MarketCommand>(
    pool: sqlx::PgPool,
    permits: Arc<Semaphore>,
    access: crate::auth::VerifiedAccess,
    command: C,
    class: super::authority::admission::AdmissionClass,
) -> Result<C::Output, super::MarketWriteError> {
    let permit = CommandPermit::Wait(permits);
    run_market_command_with(pool, permit, access, command, class).await
}

/// [`run_market_command`] with the permit that `permit` gives.
pub async fn run_market_command_with<C: MarketCommand>(
    pool: sqlx::PgPool,
    permit: CommandPermit,
    access: crate::auth::VerifiedAccess,
    command: C,
    class: super::authority::admission::AdmissionClass,
) -> Result<C::Output, super::MarketWriteError> {
    tokio::spawn(async move {
        let (_permit, mut reserved) = match permit {
            CommandPermit::Wait(permits) => (wait_for_permit(permits).await?, None),
            CommandPermit::Reserved {
                permit,
                connection,
                deadline,
            } => (permit, Some(ReservedConnection::new(connection, deadline))),
        };
        let access = Arc::new(access);
        let user_attempt = UserAttempt {
            command: &command,
            access: &access,
            class,
        };
        for attempt in 0..DEFAULT_MARKET_TRANSACTION_ATTEMPTS {
            match market_attempt(&pool, reserved.as_mut(), &user_attempt, false).await {
                Ok(value) => return Ok(value),
                Err(MarketAttemptError::PublicationFlush(error))
                    if command.recovers_publication_flush() =>
                {
                    command.before_publication_recovery().await;
                    let recovery = market_attempt(&pool, reserved.as_mut(), &user_attempt, true);
                    return match recovery.await {
                        Ok(value) => Ok(value),
                        Err(MarketAttemptError::RecoveryAbsent) => Err(error.into()),
                        Err(other) => Err(other.response()),
                    };
                }
                Err(MarketAttemptError::Database(error))
                    if is_command_receipt_collision(&error)
                        || (command.uses_order_create_replay()
                            && error.as_database_error().is_some_and(|e| {
                                e.code().as_deref() == Some("23505")
                                    && e.constraint()
                                        == Some("uq_orderbook_orders_org_operation_idempotency")
                            })) =>
                {
                    return market_attempt(&pool, reserved.as_mut(), &user_attempt, true)
                        .await
                        .map_err(MarketAttemptError::response);
                }
                Err(error)
                    if error.retryable() && attempt + 1 < DEFAULT_MARKET_TRANSACTION_ATTEMPTS =>
                {
                    continue;
                }
                Err(error) => return Err(error.response()),
            }
        }
        unreachable!()
    })
    .await
    .map_err(|_| super::MarketWriteError::new(super::MarketErrorCode::DatabaseError))?
}

/// Wait up to 30 s for one of `permits`.
async fn wait_for_permit(
    permits: Arc<Semaphore>,
) -> Result<OwnedSemaphorePermit, super::MarketWriteError> {
    let permit = tokio::time::timeout(Duration::from_secs(30), permits.acquire_owned())
        .await
        .map_err(|_| super::MarketWriteError::new(super::MarketErrorCode::MarketBusy))?
        .map_err(|_| super::MarketWriteError::new(super::MarketErrorCode::DatabaseError))?;
    Ok(permit)
}

/// What differs between a user command and an actorless system command
/// inside one attempt: discovery, admission with replay, and the command's
/// own drift and response rules. Everything else (preview, lock acquisition,
/// drift check, commit and its outcome rules) is [`market_attempt`].
pub(super) trait AttemptAuthority: Send + Sync {
    type Output: Send + 'static;
    fn preview<'a>(
        &'a self,
        conn: &'a mut PgConnection,
    ) -> BoxFuture<'a, Result<MarketPreview, MarketAttemptError>>;
    /// Admit the locked transaction and run the command. A recovery-only
    /// attempt replays a recorded outcome or ends as `RecoveryAbsent`.
    fn admit_and_run<'a, 'b: 'a>(
        &'a self,
        port: &'a mut LockedMarketTransaction<'b>,
        recovery_only: bool,
    ) -> BoxFuture<'a, Result<Self::Output, MarketAttemptError>>;
    fn replans_missing_lock_rows(&self) -> bool;
    fn preview_drift_error(&self) -> MarketAttemptError;
    fn prepare_response(&self, value: &Self::Output) -> Result<(), MarketAttemptError>;
}

/// A user command: authenticate (cleanup class), replay, authenticate with
/// the command's class, execute.
struct UserAttempt<'c, C> {
    command: &'c C,
    access: &'c Arc<crate::auth::VerifiedAccess>,
    class: super::authority::admission::AdmissionClass,
}

impl<C: MarketCommand> AttemptAuthority for UserAttempt<'_, C> {
    type Output = C::Output;
    fn preview<'a>(
        &'a self,
        conn: &'a mut PgConnection,
    ) -> BoxFuture<'a, Result<MarketPreview, MarketAttemptError>> {
        self.command.preview(conn, self.access.subject)
    }
    fn admit_and_run<'a, 'b: 'a>(
        &'a self,
        port: &'a mut LockedMarketTransaction<'b>,
        recovery_only: bool,
    ) -> BoxFuture<'a, Result<Self::Output, MarketAttemptError>> {
        Box::pin(async move {
            let actor = super::authority::admission::authenticate_shared(
                port.conn,
                port.locked,
                self.access.clone(),
                super::authority::admission::AdmissionClass::Cleanup,
            )
            .await?;
            if let Some(value) = self.command.replay(port, &actor).await? {
                return Ok(value);
            }
            if recovery_only {
                return Err(MarketAttemptError::RecoveryAbsent);
            }
            let actor = super::authority::admission::authenticate_shared(
                port.conn,
                port.locked,
                self.access.clone(),
                self.class,
            )
            .await?;
            self.command.execute(port, &actor).await
        })
    }
    fn replans_missing_lock_rows(&self) -> bool {
        self.command.replans_missing_lock_rows()
    }
    fn preview_drift_error(&self) -> MarketAttemptError {
        self.command.preview_drift_error()
    }
    fn prepare_response(&self, value: &Self::Output) -> Result<(), MarketAttemptError> {
        self.command.prepare_response(value)
    }
}

/// One attempt on the command's reserved connection, or on a new connection
/// from `pool` when the caller reserved none. A pool connection is closed
/// after its attempt. A reserved connection that the attempt left clean
/// after a failure stays reserved for the next attempt; it is closed in
/// every other case.
pub(super) async fn market_attempt<A: AttemptAuthority>(
    pool: &sqlx::PgPool,
    reserved: Option<&mut ReservedConnection>,
    authority: &A,
    recovery_only: bool,
) -> Result<A::Output, MarketAttemptError> {
    let Some(reserved) = reserved else {
        let mut connection = pool.acquire().await?;
        connection.close_on_drop();
        let mut state = AfterAttempt::Unusable;
        let result = attempt_on(&mut connection, None, authority, recovery_only, &mut state).await;
        let _ = connection.close().await;
        return result;
    };
    let mut connection = reserved.take_for_attempt()?;
    connection.close_on_drop();
    let deadline = Some(reserved.deadline);
    let mut state = AfterAttempt::Unusable;
    let result = attempt_on(
        &mut connection,
        deadline,
        authority,
        recovery_only,
        &mut state,
    )
    .await;
    if result.is_err() && state == AfterAttempt::Clean {
        reserved.give_back(connection);
    } else {
        let _ = connection.close().await;
    }
    result
}

/// Whether an attempt's connection can run another attempt.
#[derive(Clone, Copy, PartialEq, Eq)]
enum AfterAttempt {
    /// The attempt rolled back and the server answered a ping. A command
    /// changes only transaction-scoped state (`SET LOCAL`, transaction
    /// advisory locks), so the connection is as the pool gave it.
    Clean,
    /// The connection may have an open transaction or may be broken.
    Unusable,
}

/// The steps of one attempt on `connection`. `state` says afterwards whether
/// the connection can run another attempt. When `deadline` is given, no
/// commit is sent after it: the attempt rolls back instead.
async fn attempt_on<A: AttemptAuthority>(
    connection: &mut PgConnection,
    deadline: Option<tokio::time::Instant>,
    authority: &A,
    recovery_only: bool,
    state: &mut AfterAttempt,
) -> Result<A::Output, MarketAttemptError> {
    use sqlx::Connection;
    let mut preview_tx = connection
        .begin_with("BEGIN ISOLATION LEVEL READ COMMITTED READ ONLY")
        .await?;
    let preview = authority.preview(&mut preview_tx).await;
    if preview_tx.rollback().await.is_err() || connection.ping().await.is_err() {
        return Err(super::MarketWriteError::new(super::MarketErrorCode::DatabaseError).into());
    }
    *state = AfterAttempt::Clean;
    let preview = preview?;
    if !preview.locks.matches_parties(&preview.parties) {
        return Err(MarketAttemptError::PreviewChanged);
    }
    *state = AfterAttempt::Unusable;
    let mut tx = connection
        .begin_with("BEGIN ISOLATION LEVEL READ COMMITTED READ WRITE")
        .await?;
    let result = async {
        let locked = match preview.locks.acquire(&mut tx).await {
            Err(error)
                if error.code == super::MarketErrorCode::MarketSliceChanged
                    && authority.replans_missing_lock_rows() =>
            {
                return Err(MarketAttemptError::PreviewChanged);
            }
            acquired => acquired?,
        };
        // Discovery includes all resource identities, party membership and slice sets.
        // A new set never adds a lock here: it aborts the complete attempt.
        let current = authority.preview(&mut tx).await?;
        if current != preview {
            return Err(authority.preview_drift_error());
        }
        let mut port = LockedMarketTransaction {
            conn: &mut tx,
            plan: std::borrow::Cow::Borrowed(&preview.locks),
            locked: &locked,
        };
        authority.admit_and_run(&mut port, recovery_only).await
    }
    .await;
    let value = match result {
        Ok(value) => value,
        Err(error) => {
            if tx.rollback().await.is_err() || connection.ping().await.is_err() {
                return Err(
                    super::MarketWriteError::new(super::MarketErrorCode::DatabaseError).into(),
                );
            }
            *state = AfterAttempt::Clean;
            return Err(error);
        }
    };
    if let Err(error) = authority.prepare_response(&value) {
        tx.rollback().await?;
        return Err(error);
    }
    if deadline.is_some_and(|deadline| tokio::time::Instant::now() >= deadline) {
        tx.rollback().await?;
        return Err(deadline_passed());
    }
    if let Err(error) = tx.commit().await {
        let retryable = error
            .as_database_error()
            .and_then(|error| error.code())
            .is_some_and(|code| matches!(code.as_ref(), "40001" | "40P01"));
        return Err(if retryable || error.as_database_error().is_some() {
            MarketAttemptError::Database(error)
        } else {
            super::MarketWriteError::new(super::MarketErrorCode::CommitOutcomeUnknown).into()
        });
    }
    // No response query or failure can turn this known commit into a rerun.
    Ok(value)
}

#[cfg(feature = "contract-tests")]
impl LockedMarketTransaction<'_> {
    pub async fn test_stage_effect(&mut self) -> Result<(), super::MarketWriteError> {
        sqlx::query("UPDATE lock_effects SET value=value+1 WHERE id=1")
            .execute(&mut *self.conn)
            .await?;
        Ok(())
    }
    pub async fn test_server_abort(&mut self, state: &str) -> Result<(), super::MarketWriteError> {
        let statement = match state {
            "40001" => "DO $$ BEGIN RAISE EXCEPTION 'test abort' USING ERRCODE='40001'; END $$",
            "40P01" => "DO $$ BEGIN RAISE EXCEPTION 'test abort' USING ERRCODE='40P01'; END $$",
            "55P03" => "DO $$ BEGIN RAISE EXCEPTION 'test abort' USING ERRCODE='55P03'; END $$",
            "57014" => "DO $$ BEGIN RAISE EXCEPTION 'test abort' USING ERRCODE='57014'; END $$",
            _ => {
                return Err(super::MarketWriteError::new(
                    super::MarketErrorCode::ValidationFailed,
                ));
            }
        };
        sqlx::raw_sql(statement).execute(&mut *self.conn).await?;
        Ok(())
    }
}
#[cfg(feature = "contract-tests")]
pub async fn install_acquisition_abort(conn: &mut PgConnection, state: &str) {
    let state = match state {
        "40001" => "40001",
        "40P01" => "40P01",
        "55P03" => "55P03",
        "57014" => "57014",
        _ => panic!("invalid test state"),
    };
    sqlx::raw_sql("CREATE SEQUENCE acquisition_attempt; CREATE FUNCTION acquisition_probe() RETURNS boolean LANGUAGE plpgsql VOLATILE AS $$ BEGIN IF nextval('acquisition_attempt')=1 THEN RAISE EXCEPTION 'acquisition abort' USING ERRCODE='40001'; END IF; RETURN true; END $$; ALTER TABLE orderbook_orders ENABLE ROW LEVEL SECURITY; CREATE POLICY acquire_probe ON orderbook_orders USING(acquisition_probe()); GRANT USAGE,SELECT ON SEQUENCE acquisition_attempt TO rust_app;").execute(&mut *conn).await.unwrap();
    let body = format!(
        "CREATE OR REPLACE FUNCTION acquisition_probe() RETURNS boolean LANGUAGE plpgsql VOLATILE AS $$ BEGIN IF nextval('acquisition_attempt')=1 THEN RAISE EXCEPTION 'acquisition abort' USING ERRCODE='{state}'; END IF; RETURN true; END $$"
    );
    sqlx::raw_sql(sqlx::AssertSqlSafe(body))
        .execute(conn)
        .await
        .unwrap();
}

#[cfg(feature = "contract-tests")]
pub async fn protocol_hold_key(conn: &mut PgConnection, key: i64) {
    use sqlx::Connection;
    let mut tx = conn.begin().await.unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(key)
        .execute(&mut *tx)
        .await
        .unwrap();
    std::fs::write(std::env::var("RUST_PROTOCOL_READY").unwrap(), "locked").unwrap();
    let release = std::env::var("RUST_PROTOCOL_RELEASE").unwrap();
    tokio::time::timeout(Duration::from_secs(20), async {
        while !std::path::Path::new(&release).exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    tx.rollback().await.unwrap();
}

#[cfg(feature = "contract-tests")]
pub async fn protocol_preview(
    conn: &mut PgConnection,
) -> (Vec<Uuid>, Vec<Uuid>, Vec<Uuid>, Vec<super::locks::SliceKey>) {
    let organizations = sqlx::query_scalar("SELECT id FROM organizations ORDER BY id LIMIT 200")
        .fetch_all(&mut *conn)
        .await
        .unwrap();
    let users = sqlx::query_scalar("SELECT id FROM users ORDER BY id LIMIT 200")
        .fetch_all(&mut *conn)
        .await
        .unwrap();
    let rows=sqlx::query("SELECT id,product_id,delivery_point_id,availability_window FROM orderbook_orders ORDER BY id LIMIT 100").fetch_all(conn).await.unwrap();
    let orders = rows.iter().map(|row| row.get("id")).collect();
    let slices = rows
        .iter()
        .map(|row| super::locks::SliceKey {
            product_id: row.get("product_id"),
            delivery_point_id: row.get("delivery_point_id"),
            availability_window: row.get("availability_window"),
        })
        .collect();
    (organizations, users, orders, slices)
}

#[cfg(feature = "contract-tests")]
pub async fn run_paused_market_probe(
    pool: sqlx::PgPool,
    permits: Arc<Semaphore>,
    access: crate::auth::VerifiedAccess,
    entered: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
) -> Result<(), super::MarketWriteError> {
    struct Paused {
        entered: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
    }
    impl MarketCommand for Paused {
        type Output = ();
        fn preview<'a>(
            &'a self,
            _conn: &'a mut PgConnection,
            actor: Uuid,
        ) -> BoxFuture<'a, Result<MarketPreview, MarketAttemptError>> {
            Box::pin(async move {
                let parties = super::locks::PartyLockPreview::new(
                    [Uuid::from_u128(10), Uuid::from_u128(20)],
                    [Uuid::from_u128(1), Uuid::from_u128(2)],
                    actor,
                    Value::Null,
                );
                let mut locks =
                    super::locks::OperationLockPlan::new(super::locks::MarketOperation::Cancel);
                locks.parties(&parties)?;
                Ok(MarketPreview { parties, locks })
            })
        }
        fn execute<'a>(
            &'a self,
            tx: &'a mut LockedMarketTransaction<'_>,
            _actor: &'a super::AuthenticatedActor,
        ) -> BoxFuture<'a, Result<(), MarketAttemptError>> {
            Box::pin(async move {
                self.entered.notify_one();
                self.release.notified().await;
                tx.test_stage_effect().await?;
                Ok(())
            })
        }
    }
    run_market_command(
        pool,
        permits,
        access,
        Paused { entered, release },
        super::authority::admission::AdmissionClass::Cleanup,
    )
    .await
}

impl LockedMarketTransaction<'_> {
    pub(super) async fn replay_receipt(
        &mut self,
        context: &super::WriteContext,
        operation: Operation,
        resource_id: Uuid,
        key: &str,
        hash: &str,
    ) -> Result<Option<CommittedCommand>, super::MarketWriteError> {
        let normalized = normalize_idempotency_key(key)
            .map_err(|_| super::MarketWriteError::new(super::MarketErrorCode::ValidationFailed))?;
        let row=sqlx::query("SELECT request_hash,effective_organization_id,support_context_id,resource_type,resource_id,response_status,response_body::text AS response_body FROM market_command_results WHERE actor_user_id=$1 AND operation=$2 AND idempotency_key=$3")
            .bind(context.actor().user_id()).bind(operation.as_str()).bind(normalized).fetch_optional(&mut *self.conn).await?;
        let Some(row) = row else {
            return Ok(None);
        };
        let status: i16 = row.try_get("response_status")?;
        let body: Option<String> = row.try_get("response_body")?;
        let receipt = Receipt {
            request_hash: row.try_get("request_hash")?,
            effective_organization_id: row.try_get("effective_organization_id")?,
            support_context_id: row.try_get("support_context_id")?,
            resource_type: row.try_get("resource_type")?,
            resource_id: row.try_get("resource_id")?,
            response_status: u16::try_from(status)
                .map_err(|_| super::MarketWriteError::new(super::MarketErrorCode::DatabaseError))?,
            response_body: decode_body(body)
                .map_err(|_| super::MarketWriteError::new(super::MarketErrorCode::DatabaseError))?,
        };
        let command_context = CommandContext {
            actor_user_id: context.actor().user_id(),
            effective_organization_id: Some(context.effective_organization_id()),
            support_context_id: context.support_context_id(),
            idempotency_key: None,
        };
        validate_receipt(&receipt, &command_context, operation, resource_id, hash)?;
        Ok(Some(CommittedCommand::new(
            receipt.response_status,
            receipt.response_body,
            true,
        )))
    }

    pub(super) async fn record_receipt(
        &mut self,
        context: &super::WriteContext,
        record: &ReceiptRecord,
    ) -> Result<(), MarketAttemptError> {
        if record.actor_user_id != context.actor().user_id()
            || record.effective_organization_id != context.effective_organization_id()
            || record.support_context_id != context.support_context_id()
            || !(200..300).contains(&record.response_status)
        {
            return Err(
                super::MarketWriteError::new(super::MarketErrorCode::IdempotencyConflict).into(),
            );
        }
        let body = serde_json::to_string(&record.response_body)
            .map_err(|_| super::MarketWriteError::new(super::MarketErrorCode::ValidationFailed))?;
        sqlx::query("INSERT INTO market_command_results(id,actor_user_id,effective_organization_id,support_context_id,operation,idempotency_key,request_hash,resource_type,resource_id,response_status,response_body) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11::jsonb)")
            .bind(record.id).bind(record.actor_user_id).bind(record.effective_organization_id).bind(record.support_context_id).bind(record.operation.as_str()).bind(&record.idempotency_key).bind(&record.request_hash).bind(record.operation.resource_type()).bind(record.resource_id).bind(record.response_status as i16).bind(body).execute(&mut *self.conn).await?;
        Ok(())
    }

    pub(super) async fn replay_inventory(
        &mut self,
        context: &super::WriteContext,
        key: &str,
        hash: &str,
    ) -> Result<Option<Uuid>, super::MarketWriteError> {
        load_inventory_replay(
            self.conn,
            context.actor().user_id(),
            context.effective_organization_id(),
            key,
            hash,
        )
        .await
    }
}

impl LockedMarketTransaction<'_> {
    pub(super) async fn cleanup_context(
        &mut self,
        actor: &super::AuthenticatedActor,
        trade: Uuid,
        side: super::authority::TradeSide,
    ) -> Result<super::WriteContext, super::MarketWriteError> {
        let access = crate::auth::VerifiedAccess {
            subject: actor.user_id(),
            expires_at: actor.access().expires_at,
            issued_at: actor.access().issued_at,
            issuance_out_of_range: actor.access().issuance_out_of_range,
        };
        super::authority::admission::cleanup_context_for_trade(
            self.conn,
            self.locked,
            access,
            trade,
            side,
        )
        .await
    }
}

#[cfg(all(test, feature = "contract-tests"))]
#[path = "ordered_contract.rs"]
mod ordered_contract;

#[cfg(all(test, feature = "contract-tests"))]
pub(super) async fn ordered_receipt_case(name: &str) -> Value {
    ordered_contract::case(name).await
}

/// Append-only event store extension on the caller's transaction.
/// Transport fields and internal evidence use distinct explicit columns.
pub(super) async fn append_market_effect(
    conn: &mut PgConnection,
    event: &super::outbox::ParticipantEvent,
    participants: &[Uuid],
    payload: &serde_json::Value,
    evidence: &serde_json::Value,
    id: Uuid,
    at: chrono::DateTime<chrono::Utc>,
) -> Result<(), sqlx::Error> {
    let participants =
        serde_json::to_value(participants).map_err(|error| sqlx::Error::Encode(Box::new(error)))?;
    sqlx::query("INSERT INTO market_event_outbox(id,event_type,aggregate_type,aggregate_id,participant_org_ids,payload,producer_evidence,created_at) VALUES($1,$2,$3,$4,$5::json,$6::json,$7,$8)")
        .bind(id).bind(&event.event_type).bind(&event.aggregate_type)
        .bind(&event.aggregate_id).bind(participants).bind(payload).bind(evidence)
        .bind(at).execute(&mut *conn).await?;
    wake_market_event_dispatchers(conn).await
}

/// Wake the market event dispatchers when the caller's transaction commits.
///
/// This is the signal Python's writers send after an outbox insert
/// (`NOTIFY verdaxis_market_events`, empty payload): PostgreSQL delivers it
/// only on commit, so it never precedes the durable rows, and it folds
/// repeated identical signals of one transaction into one. A lost signal
/// only delays delivery until the dispatcher's next poll.
pub(super) async fn wake_market_event_dispatchers(
    conn: &mut PgConnection,
) -> Result<(), sqlx::Error> {
    sqlx::query("SELECT pg_notify($1, '')")
        .bind(crate::streams::election::WAKE_CHANNEL)
        .execute(conn)
        .await?;
    Ok(())
}

impl LockedMarketTransaction<'_> {
    pub(super) fn create_port(
        &mut self,
    ) -> Result<super::order_create::CreatePort<'_>, super::MarketWriteError> {
        super::order_create::CreatePort::new(self.conn, self.locked)
    }

    pub(super) fn order_port(
        &mut self,
    ) -> Result<super::orders::OrderPort<'_>, super::MarketWriteError> {
        super::orders::OrderPort::new(
            self.conn,
            self.locked,
            self.plan.order_ids(),
            self.plan.inventory_ids(),
        )
    }

    /// The amendment port on this transaction's connection, plan and locks.
    /// Every borrowed part shares the transaction's own lifetime.
    pub(super) fn amend_port<'a>(
        &'a mut self,
        command: &'a super::amend::AmendCommand,
        context: &'a super::WriteContext,
    ) -> Result<super::amend::AmendPort<'a>, super::MarketWriteError> {
        command.port_on(self.conn, &self.plan, self.locked, context)
    }

    /// The connection behind this transaction, for the amendment descriptor's
    /// own read statements. Nothing else in the boundary exposes it.
    pub(super) fn amend_conn(&mut self) -> &mut PgConnection {
        self.conn
    }

    /// Whether the order is public at the captured instant.
    pub(super) async fn amend_visibility(
        &mut self,
        id: Uuid,
        policy: &crate::MarketPolicy,
        config: &crate::Config,
        at: chrono::DateTime<chrono::Utc>,
    ) -> Result<bool, super::MarketWriteError> {
        super::effects::order_visible(self.conn, policy, config, id, at).await
    }
}
