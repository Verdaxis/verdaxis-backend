//! The graceful shutdown of work that outlives its HTTP request.
//!
//! The HTTP server's graceful shutdown waits for open requests, but an
//! upgraded WebSocket is no longer a request: without this signal a voice
//! session would be cut off when the process exits, before it could store its
//! partial turn and its end. `serve` calls [`Shutdown::begin`] when the stop
//! signal arrives and then waits, for a bounded time, until every
//! [`ShutdownHold`] is released.
use std::{sync::Arc, time::Duration};

use tokio::sync::watch;

/// The shutdown state of one serving process. Clones share the state.
#[derive(Clone, Debug)]
pub struct Shutdown {
    /// True after the shutdown began.
    stopping: Arc<watch::Sender<bool>>,
    /// The number of open holds.
    holds: Arc<watch::Sender<usize>>,
}

impl Default for Shutdown {
    fn default() -> Self {
        Self::new()
    }
}

impl Shutdown {
    pub fn new() -> Self {
        Self {
            stopping: Arc::new(watch::Sender::new(false)),
            holds: Arc::new(watch::Sender::new(0)),
        }
    }

    /// Start the shutdown: every open hold sees the signal, and no new hold
    /// is given.
    pub fn begin(&self) {
        self.stopping.send_replace(true);
    }

    pub fn is_stopping(&self) -> bool {
        *self.stopping.borrow()
    }

    /// A receiver that turns true when the shutdown begins.
    pub fn signal(&self) -> watch::Receiver<bool> {
        self.stopping.subscribe()
    }

    /// Hold the shutdown open while long-lived work runs, or `None` after
    /// the shutdown began. Dropping the hold releases it.
    pub fn hold(&self) -> Option<ShutdownHold> {
        if self.is_stopping() {
            return None;
        }
        self.holds
            .send_modify(|open| *open = open.saturating_add(1));
        Some(ShutdownHold {
            holds: Arc::clone(&self.holds),
        })
    }

    /// Wait until every hold is released, or at most `limit`. True when all
    /// were released.
    pub async fn drained(&self, limit: Duration) -> bool {
        let mut holds = self.holds.subscribe();
        tokio::time::timeout(limit, holds.wait_for(|open| *open == 0))
            .await
            .is_ok_and(|released| released.is_ok())
    }
}

/// One unit of work that the shutdown waits for.
#[derive(Debug)]
pub struct ShutdownHold {
    holds: Arc<watch::Sender<usize>>,
}

impl Drop for ShutdownHold {
    fn drop(&mut self) {
        self.holds
            .send_modify(|open| *open = open.saturating_sub(1));
    }
}

/// Wait until `signal` turns true. A dropped sender never stops the wait,
/// so work without a shutdown owner runs to its own end. Cancel-safe.
pub async fn stopped(signal: &mut watch::Receiver<bool>) {
    loop {
        if *signal.borrow_and_update() {
            return;
        }
        if signal.changed().await.is_err() {
            return std::future::pending().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn holds_end_the_drain_and_none_are_given_after_the_start() {
        let shutdown = Shutdown::new();
        let hold = shutdown.hold().expect("a hold before the shutdown");
        let mut signal = shutdown.signal();
        shutdown.begin();
        stopped(&mut signal).await;
        assert!(shutdown.hold().is_none());
        assert!(!shutdown.drained(Duration::from_millis(10)).await);
        drop(hold);
        assert!(shutdown.drained(Duration::from_millis(10)).await);
    }
}
