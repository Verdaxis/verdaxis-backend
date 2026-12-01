//! One lock for each draft, so that a confirm and a discard of the same draft
//! never overlap.
//!
//! The confirm runs in three transactions and places the order between them,
//! so the draft row lock alone cannot keep a discard out. Both routes take
//! this lock before their first transaction and keep it until their last.
//!
//! The lock is a PostgreSQL session advisory lock on a connection of its own.
//! The routes take it before the authenticated transaction locks the user row,
//! and no request waits for it while it holds a row lock, so it adds no
//! lock cycle.
use std::{future::Future, time::Duration};

use axum::response::Response;
use serde_json::Value;
use sha2::{Digest, Sha256};
use sqlx::{Postgres, pool::PoolConnection};
use uuid::Uuid;

use super::routes::api_response;
use crate::{ApiError, AppState};

/// The longest time that a request waits for another request on the same draft.
const LOCK_WAIT: Duration = Duration::from_secs(10);
/// The time between two attempts to take the lock.
const LOCK_POLL: Duration = Duration::from_millis(25);

/// Run `work` while this request holds the lock of `draft_id`.
///
/// The work runs in a task of its own. If the client drops the request, the
/// task still holds the lock until the work is complete.
pub(super) async fn with_draft_lock<F>(
    app: AppState,
    draft_id: Uuid,
    work: F,
) -> Result<Value, Response>
where
    F: Future<Output = Result<Value, Response>> + Send + 'static,
{
    let task = tokio::spawn(async move {
        let _lock = lock_draft(&app, draft_id).await.map_err(api_response)?;
        work.await
    });
    match task.await {
        Ok(result) => result,
        Err(_) => Err(api_response(ApiError::internal())),
    }
}

/// The connection that holds the lock. Dropping it releases the lock.
struct DraftLock {
    _session: PoolConnection<Postgres>,
}

async fn lock_draft(app: &AppState, draft_id: Uuid) -> Result<DraftLock, ApiError> {
    let attempt = tokio::time::timeout(LOCK_WAIT, wait_for_lock(app, draft_id));
    attempt.await.map_err(|_| ApiError::database())?
}

async fn wait_for_lock(app: &AppState, draft_id: Uuid) -> Result<DraftLock, ApiError> {
    let mut session = app
        .pools
        .read
        .acquire()
        .await
        .map_err(|_| ApiError::database())?;
    // A session lock lives as long as the session. Closing the connection on
    // drop, not returning it to the pool, releases the lock on every path.
    session.close_on_drop();
    let key = lock_key(draft_id);
    loop {
        let acquired: bool = sqlx::query_scalar("SELECT pg_try_advisory_lock($1)")
            .bind(key)
            .fetch_one(&mut *session)
            .await
            .map_err(|_| ApiError::database())?;
        if acquired {
            return Ok(DraftLock { _session: session });
        }
        // Polling, not a blocking lock: the runtime's short SQL lock timeout
        // would end a blocking wait for a confirm that places its order.
        tokio::time::sleep(LOCK_POLL).await;
    }
}

/// The first eight bytes of a SHA-256 digest of the draft id.
fn lock_key(draft_id: Uuid) -> i64 {
    let input = [b"verdaxis-agent-draft:".as_slice(), draft_id.as_bytes()].concat();
    let hash = Sha256::digest(input);
    let mut bytes = [0_u8; 8];
    bytes.copy_from_slice(&hash[..8]);
    i64::from_be_bytes(bytes)
}
