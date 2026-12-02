//! The draft row lock that orders a confirm and a discard of the same draft.
//!
//! A confirm locks the draft row, runs the order command and marks the draft
//! `confirmed` in one transaction. A discard locks the same row. So one waits
//! for the other: a discard after a confirm sees `confirmed`, and a confirm
//! after a discard sees `rejected`. They never both win.
//!
//! Before a request takes the row lock, it takes everything that it needs:
//! one draft slot, and a read admission permit and a read pool connection for
//! each transaction. A confirm takes two of each (its own transaction and the
//! order command) and a discard one. A free permit does not prove a free
//! connection, because some pool users (agent turns, for example) hold
//! connections without a permit. So the request takes the connections too.
//! A request that holds the row lock therefore waits for no permit and no
//! connection: every attempt of the order command runs on its reserved
//! connection. Only a request with a slot can hold or wait for a draft row lock.
//!
//! The locked transaction does not lock the user's `users` row, because the
//! order command locks that row `FOR UPDATE` while the draft row is locked.
use std::time::Duration;

use axum::http::StatusCode;
use sqlx::{Postgres, SqlSafeStr, Transaction, pool::PoolConnection};
use tokio::{
    sync::OwnedSemaphorePermit,
    time::{Instant, timeout_at},
};

use super::routes::refusal;
use crate::{ApiError, AppState};

/// The most draft slots in one process. A request takes a slot only while it
/// has its user's turn (`draft_user_limit`), so one user holds at most one
/// slot, and with 2 slots a second user always finds a slot that the first
/// user cannot hold. A user's second request (a double click) waits for the
/// turn and holds no slot while it waits.
const MAX_DRAFT_SLOTS: u32 = 2;
/// The longest time that a request waits for its slot, permits and
/// connections together.
const RESERVE_WAIT: Duration = Duration::from_millis(500);
/// A request that waits longer than this for the draft row lock gets
/// `DRAFT_BUSY`. A confirm holds the lock while its order command runs.
const SET_DRAFT_LOCK_TIMEOUT: &str = "SET LOCAL lock_timeout = '3s'";
/// The PostgreSQL error code of a lock timeout.
const LOCK_NOT_AVAILABLE: &str = "55P03";
/// The seconds after which a busy client can try again.
const RETRY_AFTER_SECONDS: u32 = 1;

/// The number of draft slots for `read_admission_slots` read admission permits.
///
/// A slot holds at most two permits, so the slots must be fewer than half of
/// the permits: `2 * slots < read_admission_slots`. Then the requests that
/// hold or wait for a draft row lock never hold every permit. Examples:
/// 16 permits (the default) give 2 slots, which hold at most 4 permits;
/// 6 permits (the route tests) give 2 slots and 4 permits; 4 permits give
/// 1 slot and 2 permits; 3 permits give 1 slot and 2 permits; 2 permits or
/// fewer give no slot, and every confirm and discard gets `DRAFT_ACTIONS_BUSY`.
pub(crate) fn draft_slot_capacity(read_admission_slots: u32) -> usize {
    let below_half = read_admission_slots.saturating_sub(1) / 2;
    below_half.min(MAX_DRAFT_SLOTS) as usize
}

#[derive(Clone, Copy)]
pub(super) enum DraftAction {
    Confirm,
    Discard,
}

impl DraftAction {
    fn permits(self) -> u32 {
        match self {
            Self::Confirm => 2,
            Self::Discard => 1,
        }
    }
}

/// The read admission permit and the read pool connection of the order
/// command. Only a confirm reservation has them.
pub(super) struct OrderReservation {
    pub(super) permit: OwnedSemaphorePermit,
    pub(super) connection: PoolConnection<Postgres>,
}

/// What a request takes before it takes the draft row lock.
pub(super) struct DraftReservation {
    order: Option<OrderReservation>,
    transaction_connection: PoolConnection<Postgres>,
    held: HeldPermits,
}

/// The draft slot and the permit of the locked transaction.
struct HeldPermits {
    _transaction_permit: OwnedSemaphorePermit,
    _slot: OwnedSemaphorePermit,
}

impl DraftReservation {
    /// The permit and connection of the order command.
    pub(super) fn take_order(&mut self) -> Option<OrderReservation> {
        self.order.take()
    }
}

/// Take one draft slot and the permits and connections of `action`, or hold
/// nothing and answer 503 `DRAFT_ACTIONS_BUSY` after a short wait.
pub(super) async fn reserve(
    app: &AppState,
    action: DraftAction,
) -> Result<DraftReservation, ApiError> {
    let deadline = Instant::now() + RESERVE_WAIT;
    let slots = app.agent_draft_slots.clone();
    let slot = timeout_at(deadline, slots.acquire_owned())
        .await
        .map_err(|_| actions_busy())?
        .map_err(|_| ApiError::internal())?;
    // All permits at once, so the request never holds one while it waits for another.
    let permits = app.reads.clone().acquire_many_owned(action.permits());
    let mut transaction_permit = timeout_at(deadline, permits)
        .await
        .map_err(|_| actions_busy())?
        .map_err(|_| ApiError::internal())?;
    let transaction_connection = reserve_connection(app, deadline).await?;
    let order = match action {
        DraftAction::Confirm => {
            let permit = transaction_permit.split(1).ok_or_else(ApiError::internal)?;
            let connection = reserve_connection(app, deadline).await?;
            Some(OrderReservation { permit, connection })
        }
        DraftAction::Discard => None,
    };
    let held = HeldPermits {
        _transaction_permit: transaction_permit,
        _slot: slot,
    };
    Ok(DraftReservation {
        order,
        transaction_connection,
        held,
    })
}

/// One read pool connection by `deadline`, or `DRAFT_ACTIONS_BUSY`.
async fn reserve_connection(
    app: &AppState,
    deadline: Instant,
) -> Result<PoolConnection<Postgres>, ApiError> {
    timeout_at(deadline, app.pools.read.acquire())
        .await
        .map_err(|_| actions_busy())?
        .map_err(|_| ApiError::database())
}

/// A READ WRITE transaction with the draft lock timeout. It keeps the slot
/// and the permit of its reservation until it ends.
pub(super) struct DraftTransaction {
    // Declared first, so the transaction ends before the permits are released.
    pub(super) tx: Transaction<'static, Postgres>,
    _held: HeldPermits,
}

impl DraftTransaction {
    pub(super) async fn commit(self) -> Result<(), ApiError> {
        let Self { tx, _held } = self;
        tx.commit().await.map_err(|_| ApiError::database())
    }
}

/// Open the transaction of `reservation` on its reserved connection, so it
/// waits for no connection. A confirm takes its order reservation first;
/// one that is still here is released.
pub(super) async fn begin(reservation: DraftReservation) -> Result<DraftTransaction, ApiError> {
    let DraftReservation {
        order: _,
        transaction_connection,
        held,
    } = reservation;
    let begin = "BEGIN ISOLATION LEVEL READ COMMITTED READ WRITE".into_sql_str();
    // `Pool::begin_with` opens its transaction the same way, on a new connection.
    let mut tx = Transaction::<'static, Postgres>::begin(transaction_connection, Some(begin))
        .await
        .map_err(|_| ApiError::database())?;
    sqlx::query(SET_DRAFT_LOCK_TIMEOUT)
        .execute(&mut *tx)
        .await
        .map_err(|_| ApiError::database())?;
    Ok(DraftTransaction { tx, _held: held })
}

/// True when `error` is a lock timeout.
pub(super) fn is_lock_timeout(error: &sqlx::Error) -> bool {
    let code = error.as_database_error().and_then(|error| error.code());
    code.is_some_and(|code| code == LOCK_NOT_AVAILABLE)
}

/// Another request held the draft row lock for longer than the lock timeout.
pub(super) fn draft_busy() -> ApiError {
    let message = "Another request is using this draft. Try again.";
    let mut error = refusal(StatusCode::SERVICE_UNAVAILABLE, "DRAFT_BUSY", message);
    error.retry_after = Some(RETRY_AFTER_SECONDS);
    error
}

fn actions_busy() -> ApiError {
    let message = "Too many draft confirms and discards are running. Try again.";
    let code = "DRAFT_ACTIONS_BUSY";
    let mut error = refusal(StatusCode::SERVICE_UNAVAILABLE, code, message);
    error.retry_after = Some(RETRY_AFTER_SECONDS);
    error
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn draft_slots_hold_fewer_than_half_of_the_read_permits() {
        for (read_slots, expected) in [(16, 2), (6, 2), (4, 1), (3, 1), (2, 0), (1, 0)] {
            assert_eq!(draft_slot_capacity(read_slots), expected, "{read_slots}");
        }
        for read_slots in 1..=256_u32 {
            let slots = u32::try_from(draft_slot_capacity(read_slots)).unwrap();
            assert!(2 * slots < read_slots, "{read_slots}");
        }
    }
}
