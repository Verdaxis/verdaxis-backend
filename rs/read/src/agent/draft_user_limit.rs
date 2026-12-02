//! A per-user limit on the draft confirms and discards in flight.
//!
//! The draft slots (`draft_lock`) are per process and few. Without this limit,
//! one buyer who sends many confirms or discards at the same time fills the
//! slot queue, and the requests of other users get `DRAFT_ACTIONS_BUSY` while
//! the flood continues. With it, at most `MAX_DRAFT_ACTIONS_PER_USER` requests
//! of one user wait for or hold a slot; a further request gets 429 at once and
//! holds nothing.
//!
//! A request takes its place after authentication and the unlocked owner read,
//! and before it waits for a draft slot. A `DraftActionPlace` gives the place
//! back when it is dropped, so a place ends with the request's work, also in
//! a spawned task and also when the client goes away.
use std::{
    collections::HashMap,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use axum::http::StatusCode;
use uuid::Uuid;

use super::routes::refusal;
use crate::ApiError;

/// The most confirms and discards of one user in flight at the same time.
/// Two, so that a double click (two requests for one draft at the same time)
/// still gives the same order to both requests.
pub(crate) const MAX_DRAFT_ACTIONS_PER_USER: usize = 2;
/// The seconds after which a refused client can try again.
const RETRY_AFTER_SECONDS: u32 = 1;

/// The number of confirms and discards in flight of each user. A user without
/// a request in flight has no entry, so the map holds only active users.
#[derive(Default)]
pub(crate) struct DraftActionsInFlight {
    counts: Mutex<HashMap<Uuid, usize>>,
}

/// One place of a user's confirm or discard in flight.
pub(super) struct DraftActionPlace {
    in_flight: Arc<DraftActionsInFlight>,
    user: Uuid,
}

impl Drop for DraftActionPlace {
    fn drop(&mut self) {
        self.in_flight.release(self.user);
    }
}

impl DraftActionsInFlight {
    /// The counts. A panic while the lock is held cannot leave a count wrong,
    /// because each change is one statement, so a poisoned lock is used as is.
    fn counts(&self) -> MutexGuard<'_, HashMap<Uuid, usize>> {
        self.counts.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A place for one more request of `user`, or `None` when `user` has
    /// `MAX_DRAFT_ACTIONS_PER_USER` requests in flight. The voice call routes
    /// use a count of their own with this limit (`voice_call`).
    pub(super) fn try_take(self: &Arc<Self>, user: Uuid) -> Option<DraftActionPlace> {
        let mut counts = self.counts();
        let count = counts.entry(user).or_insert(0);
        if *count >= MAX_DRAFT_ACTIONS_PER_USER {
            return None;
        }
        *count += 1;
        Some(DraftActionPlace {
            in_flight: Arc::clone(self),
            user,
        })
    }

    /// Give back one place of `user`. The last place removes the entry.
    fn release(&self, user: Uuid) {
        let mut counts = self.counts();
        let Some(count) = counts.get_mut(&user) else {
            return;
        };
        *count = count.saturating_sub(1);
        if *count == 0 {
            counts.remove(&user);
        }
    }
}

/// A place for one confirm or discard of `user`, or 429
/// `DRAFT_TOO_MANY_REQUESTS` at once.
pub(super) fn take_place(
    in_flight: &Arc<DraftActionsInFlight>,
    user: Uuid,
) -> Result<DraftActionPlace, ApiError> {
    in_flight.try_take(user).ok_or_else(too_many_requests)
}

fn too_many_requests() -> ApiError {
    let message = "You have too many draft confirms and discards running. Try again.";
    let code = "DRAFT_TOO_MANY_REQUESTS";
    let mut error = refusal(StatusCode::TOO_MANY_REQUESTS, code, message);
    error.retry_after = Some(RETRY_AFTER_SECONDS);
    error
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tracked_users(in_flight: &DraftActionsInFlight) -> usize {
        in_flight.counts().len()
    }

    #[test]
    fn a_user_gets_at_most_the_limit_of_places() {
        let in_flight = Arc::new(DraftActionsInFlight::default());
        let user = Uuid::new_v4();
        let first = take_place(&in_flight, user).unwrap();
        let second = take_place(&in_flight, user).unwrap();
        let refused = take_place(&in_flight, user).err().unwrap();
        assert_eq!(refused.status, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(refused.detail["code"], "DRAFT_TOO_MANY_REQUESTS");
        assert_eq!(refused.retry_after, Some(RETRY_AFTER_SECONDS));
        // Another user is not limited by this user's places.
        let other = take_place(&in_flight, Uuid::new_v4()).unwrap();
        drop(first);
        let again = take_place(&in_flight, user).unwrap();
        drop((second, again, other));
    }

    #[test]
    fn the_entry_of_a_user_goes_when_the_last_place_ends() {
        let in_flight = Arc::new(DraftActionsInFlight::default());
        let user = Uuid::new_v4();
        let first = take_place(&in_flight, user).unwrap();
        let second = take_place(&in_flight, user).unwrap();
        assert_eq!(tracked_users(&in_flight), 1);
        drop(first);
        assert_eq!(tracked_users(&in_flight), 1);
        drop(second);
        assert_eq!(tracked_users(&in_flight), 0);
    }

    #[test]
    fn a_refused_request_leaves_no_entry() {
        let in_flight = Arc::new(DraftActionsInFlight::default());
        let user = Uuid::new_v4();
        let places: Vec<_> = (0..MAX_DRAFT_ACTIONS_PER_USER)
            .map(|_| take_place(&in_flight, user).unwrap())
            .collect();
        assert!(take_place(&in_flight, user).is_err());
        drop(places);
        assert_eq!(tracked_users(&in_flight), 0);
    }
}
