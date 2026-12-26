//! The round-robin scan positions of the proactive passes.
//!
//! A pass reads a bounded page of reservations, mandates or triggers. A pass that
//! always read the oldest rows would never reach a row after the first page
//! while the earlier rows stay active, so each pass continues after the last
//! row that the previous pass evaluated, in `(created_at, id)` order, and
//! wraps to the first row after the last one. A position moves when a row is
//! evaluated, not when it fires: a trigger's `last_fired_at` is used only for
//! its cooldown.
//!
//! The positions live in the process (`AppState::desk_scans`). Two processes
//! each keep their own positions; the claims and locks of the passes keep
//! their work exclusive.
//!
//! A pass checks its [`PassStop`] between work items, so a stop does not
//! wait for the rest of a long pass. A work item that has started (for
//! example a mandate order) runs to its own recoverable end.
use std::sync::{Arc, Mutex, MutexGuard};

use chrono::{DateTime, Utc};
use tokio::sync::watch;
use uuid::Uuid;

use crate::AppState;

/// The stop request that a pass checks between its work items.
#[derive(Clone, Debug, Default)]
pub struct PassStop {
    signal: Option<watch::Receiver<bool>>,
}

impl PassStop {
    /// A pass that only the process shutdown stops, as a test runs it.
    pub fn never() -> Self {
        Self::default()
    }

    /// A pass that also stops when `signal` turns true.
    pub fn watching(signal: watch::Receiver<bool>) -> Self {
        Self {
            signal: Some(signal),
        }
    }

    /// True once the reactor or the process is stopping.
    pub fn requested(&self, app: &AppState) -> bool {
        app.shutdown.is_stopping() || self.signal.as_ref().is_some_and(|signal| *signal.borrow())
    }
}

/// The keyset position of one row: the last row that a pass evaluated.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScanCursor {
    pub created_at: DateTime<Utc>,
    pub id: Uuid,
}

/// The independent scans of the reactor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScanLane {
    /// Automatic orders whose recording is unresolved.
    Reservations,
    /// The mandate engine's active mandates.
    Mandates,
    /// The triggers that a market change can fire.
    MarketTriggers,
    /// The morning briefs and the matched-trade triggers.
    ScheduledTriggers,
}

#[derive(Debug, Default)]
struct Positions {
    reservations: Option<ScanCursor>,
    mandates: Option<ScanCursor>,
    market_triggers: Option<ScanCursor>,
    scheduled_triggers: Option<ScanCursor>,
}

impl Positions {
    fn slot(&mut self, lane: ScanLane) -> &mut Option<ScanCursor> {
        match lane {
            ScanLane::Reservations => &mut self.reservations,
            ScanLane::Mandates => &mut self.mandates,
            ScanLane::MarketTriggers => &mut self.market_triggers,
            ScanLane::ScheduledTriggers => &mut self.scheduled_triggers,
        }
    }
}

/// The scan positions of one process. Clones share the positions.
#[derive(Clone, Debug, Default)]
pub struct ScanPositions {
    inner: Arc<Mutex<Positions>>,
}

impl ScanPositions {
    fn lock(&self) -> MutexGuard<'_, Positions> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The last row that the previous pass of `lane` evaluated, or `None`
    /// to start at the first row.
    pub fn position(&self, lane: ScanLane) -> Option<ScanCursor> {
        *self.lock().slot(lane)
    }

    /// Record that a pass of `lane` evaluated the row at `cursor`.
    pub fn advance(&self, lane: ScanLane, cursor: ScanCursor) {
        *self.lock().slot(lane) = Some(cursor);
    }
}

/// The rows of one bounded pass in scan order: the rows after `start`, then,
/// when fewer than `limit` follow it, the rows from the first row up to and
/// including `start`. Every row is read at most once per pass.
///
/// `read_page(after, through, limit)` returns the rows strictly after
/// `after` and at or before `through` (each bound absent means open), in
/// `(created_at, id)` order, at most `limit` of them.
pub async fn wrapped_page<T, F, Fut, E>(
    start: Option<ScanCursor>,
    limit: i64,
    mut read_page: F,
) -> Result<Vec<T>, E>
where
    F: FnMut(Option<ScanCursor>, Option<ScanCursor>, i64) -> Fut,
    Fut: std::future::Future<Output = Result<Vec<T>, E>>,
{
    let mut rows = read_page(start, None, limit).await?;
    let read = i64::try_from(rows.len()).unwrap_or(limit);
    let remaining = limit.saturating_sub(read);
    if start.is_some() && remaining > 0 {
        rows.extend(read_page(None, start, remaining).await?);
    }
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cursor(n: u128) -> ScanCursor {
        ScanCursor {
            created_at: DateTime::from_timestamp(1_764_806_400, 0).unwrap(),
            id: Uuid::from_u128(n),
        }
    }

    /// Rows 1..=total in scan order, read as the database would read them.
    async fn read(
        total: u128,
        after: Option<ScanCursor>,
        through: Option<ScanCursor>,
        limit: i64,
    ) -> Result<Vec<u128>, ()> {
        let limit = usize::try_from(limit).unwrap();
        Ok((1..=total)
            .filter(|row| after.is_none_or(|after| cursor(*row).id > after.id))
            .filter(|row| through.is_none_or(|through| cursor(*row).id <= through.id))
            .take(limit)
            .collect())
    }

    #[tokio::test]
    async fn a_pass_continues_after_the_last_row_and_wraps_to_the_first() {
        let first = wrapped_page(None, 3, |a, t, l| read(5, a, t, l)).await;
        assert_eq!(first, Ok(vec![1, 2, 3]));
        let second = wrapped_page(Some(cursor(3)), 3, |a, t, l| read(5, a, t, l)).await;
        assert_eq!(second, Ok(vec![4, 5, 1]));
        let third = wrapped_page(Some(cursor(1)), 3, |a, t, l| read(5, a, t, l)).await;
        assert_eq!(third, Ok(vec![2, 3, 4]));
        // Fewer rows than the page: each row once, from the position on.
        let small = wrapped_page(Some(cursor(2)), 10, |a, t, l| read(3, a, t, l)).await;
        assert_eq!(small, Ok(vec![3, 1, 2]));
        let empty = wrapped_page(Some(cursor(2)), 10, |a, t, l| read(0, a, t, l)).await;
        assert_eq!(empty, Ok(Vec::new()));
    }

    #[test]
    fn each_lane_keeps_its_own_position() {
        let positions = ScanPositions::default();
        positions.advance(ScanLane::Reservations, cursor(1));
        assert_eq!(positions.position(ScanLane::Mandates), None);
        positions.advance(ScanLane::MarketTriggers, cursor(7));
        assert_eq!(
            positions.position(ScanLane::MarketTriggers),
            Some(cursor(7))
        );
        assert_eq!(positions.position(ScanLane::ScheduledTriggers), None);
        let shared = positions.clone();
        shared.advance(ScanLane::Mandates, cursor(9));
        assert_eq!(positions.position(ScanLane::Mandates), Some(cursor(9)));
        assert_eq!(shared.position(ScanLane::Reservations), Some(cursor(1)));
    }
}
