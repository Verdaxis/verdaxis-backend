//! A per-user limit on requests in flight, and the per-user turn of the draft
//! confirms and discards.
//!
//! The draft slots (`draft_lock`) are per process and few (2). Two rules keep
//! one buyer from holding them:
//!
//! 1. At most `MAX_REQUESTS_PER_USER` (2) requests of one user are in flight.
//!    A further request gets 429 at once and holds nothing. Two, so that a
//!    double click (two confirms of one draft at the same time) is admitted.
//! 2. The draft actions of one user run one after the other: a request waits
//!    for its user's turn (`UserRequestPlace::wait_for_turn`) before it takes
//!    a draft slot. A request that waits for the turn holds no slot, no read
//!    admission permit and no connection.
//!
//! So one user holds at most one draft slot, and with 2 slots the requests of
//! one user can never make the requests of another user wait for a slot. In a
//! double click the second confirm waits for the turn, then takes a slot,
//! finds the draft confirmed and returns the stored result.
//!
//! A request takes its place after authentication and the unlocked owner read.
//! A `UserRequestPlace` gives its turn and its place back when it is dropped,
//! so both end with the request's work, also in a spawned task and also when
//! the client goes away.
//!
//! The voice call routes use a `UserRequestsInFlight` of their own for rule 1
//! only (`voice_call`); they never wait for a turn.
use std::{
    collections::HashMap,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};

use axum::http::StatusCode;
use tokio::{
    sync::{Mutex as TurnLock, OwnedMutexGuard},
    time::timeout,
};
use uuid::Uuid;

use super::routes::refusal;
use crate::ApiError;

/// The most requests of one user in flight at the same time, running or
/// waiting for the user's turn.
pub(crate) const MAX_REQUESTS_PER_USER: usize = 2;
/// The longest time that a draft action waits for its user's turn. The same
/// as the draft row lock timeout (`draft_lock`), the wait that the turn now
/// comes before: a second click waits as long as it did at the row lock.
const TURN_WAIT: Duration = Duration::from_secs(3);
/// The seconds after which a refused client can try again.
const RETRY_AFTER_SECONDS: u32 = 1;
/// The debug log line of a draft action that waits for its user's turn.
const WAITS_FOR_TURN_LOG: &str = "a draft action waits for the user's earlier draft action";

/// The requests in flight of each user. A user without a request in flight
/// has no entry, so the map holds only active users.
#[derive(Default)]
pub(crate) struct UserRequestsInFlight {
    users: Mutex<HashMap<Uuid, UserRequests>>,
}

/// The requests in flight of one user.
struct UserRequests {
    /// The places taken: requests that run or wait for the turn.
    places: usize,
    /// The turn of the user's draft actions. Every place of the user shares
    /// it, so it lives exactly as long as the entry.
    turn: Arc<TurnLock<()>>,
}

/// One place of a user's request in flight.
pub(super) struct UserRequestPlace {
    in_flight: Arc<UserRequestsInFlight>,
    user: Uuid,
    turn: Arc<TurnLock<()>>,
    /// Present while this request has the user's turn.
    held_turn: Option<OwnedMutexGuard<()>>,
}

impl Drop for UserRequestPlace {
    fn drop(&mut self) {
        // The turn ends before the place: when the last place removes the
        // entry, no request holds the turn of that entry.
        drop(self.held_turn.take());
        self.in_flight.release(self.user);
    }
}

impl UserRequestPlace {
    /// Wait until no other draft action of the user runs, for at most
    /// `TURN_WAIT`, or answer 503 `DRAFT_BUSY`. The turn is held until the
    /// place is dropped. A request with the turn may take a draft slot.
    pub(super) async fn wait_for_turn(&mut self) -> Result<(), ApiError> {
        let turn = Arc::clone(&self.turn);
        let held_turn = match Arc::clone(&turn).try_lock_owned() {
            Ok(held_turn) => held_turn,
            Err(_) => {
                tracing::debug!("{WAITS_FOR_TURN_LOG}");
                timeout(TURN_WAIT, turn.lock_owned())
                    .await
                    .map_err(|_| turn_busy())?
            }
        };
        self.held_turn = Some(held_turn);
        Ok(())
    }
}

impl UserRequestsInFlight {
    /// The entries. A panic while the lock is held cannot leave an entry
    /// wrong, because each change is one statement, so a poisoned lock is
    /// used as is.
    fn users(&self) -> MutexGuard<'_, HashMap<Uuid, UserRequests>> {
        self.users.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A place for one more request of `user`, or `None` when `user` has
    /// `MAX_REQUESTS_PER_USER` requests in flight.
    pub(super) fn try_take(self: &Arc<Self>, user: Uuid) -> Option<UserRequestPlace> {
        let mut users = self.users();
        let requests = users.entry(user).or_insert_with(|| UserRequests {
            places: 0,
            turn: Arc::default(),
        });
        if requests.places >= MAX_REQUESTS_PER_USER {
            return None;
        }
        requests.places += 1;
        Some(UserRequestPlace {
            in_flight: Arc::clone(self),
            user,
            turn: Arc::clone(&requests.turn),
            held_turn: None,
        })
    }

    /// Give back one place of `user`. The last place removes the entry.
    fn release(&self, user: Uuid) {
        let mut users = self.users();
        let Some(requests) = users.get_mut(&user) else {
            return;
        };
        requests.places = requests.places.saturating_sub(1);
        if requests.places == 0 {
            users.remove(&user);
        }
    }
}

/// A place for one confirm or discard of `user`, or 429
/// `DRAFT_TOO_MANY_REQUESTS` at once.
pub(super) fn take_place(
    in_flight: &Arc<UserRequestsInFlight>,
    user: Uuid,
) -> Result<UserRequestPlace, ApiError> {
    in_flight.try_take(user).ok_or_else(too_many_requests)
}

fn too_many_requests() -> ApiError {
    let message = "You have too many draft confirms and discards running. Try again.";
    let code = "DRAFT_TOO_MANY_REQUESTS";
    let mut error = refusal(StatusCode::TOO_MANY_REQUESTS, code, message);
    error.retry_after = Some(RETRY_AFTER_SECONDS);
    error
}

/// The user's earlier draft action ran for longer than `TURN_WAIT`. The code
/// is the one of a draft row lock timeout, so clients treat both the same.
fn turn_busy() -> ApiError {
    let message = "Your earlier draft confirm or discard is still running. Try again.";
    let mut error = refusal(StatusCode::SERVICE_UNAVAILABLE, "DRAFT_BUSY", message);
    error.retry_after = Some(RETRY_AFTER_SECONDS);
    error
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tracked_users(in_flight: &UserRequestsInFlight) -> usize {
        in_flight.users().len()
    }

    #[test]
    fn a_user_gets_at_most_the_limit_of_places() {
        let in_flight = Arc::new(UserRequestsInFlight::default());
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
        let in_flight = Arc::new(UserRequestsInFlight::default());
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
        let in_flight = Arc::new(UserRequestsInFlight::default());
        let user = Uuid::new_v4();
        let places: Vec<_> = (0..MAX_REQUESTS_PER_USER)
            .map(|_| take_place(&in_flight, user).unwrap())
            .collect();
        assert!(take_place(&in_flight, user).is_err());
        drop(places);
        assert_eq!(tracked_users(&in_flight), 0);
    }

    #[tokio::test]
    async fn a_second_draft_action_of_a_user_waits_for_the_first() {
        let in_flight = Arc::new(UserRequestsInFlight::default());
        let user = Uuid::new_v4();
        let mut first = take_place(&in_flight, user).unwrap();
        let mut second = take_place(&in_flight, user).unwrap();
        first.wait_for_turn().await.unwrap();
        let waited = timeout(Duration::from_millis(50), second.wait_for_turn()).await;
        assert!(
            waited.is_err(),
            "the second request got the turn of the first"
        );
        // Another user's turn is free while the first user's turn is held.
        let mut other = take_place(&in_flight, Uuid::new_v4()).unwrap();
        other.wait_for_turn().await.unwrap();
        drop(first);
        second.wait_for_turn().await.unwrap();
        drop((second, other));
    }

    #[tokio::test]
    async fn the_entry_of_a_user_goes_when_the_last_request_with_a_turn_ends() {
        let in_flight = Arc::new(UserRequestsInFlight::default());
        let user = Uuid::new_v4();
        let mut first = take_place(&in_flight, user).unwrap();
        let mut second = take_place(&in_flight, user).unwrap();
        first.wait_for_turn().await.unwrap();
        let second_waits = async move {
            second.wait_for_turn().await.unwrap();
            second
        };
        let second_waits = tokio::spawn(second_waits);
        tokio::task::yield_now().await;
        drop(first);
        let second = second_waits.await.unwrap();
        assert_eq!(tracked_users(&in_flight), 1);
        drop(second);
        assert_eq!(tracked_users(&in_flight), 0);
        // A later request of the user starts a new entry with a free turn.
        let mut later = take_place(&in_flight, user).unwrap();
        later.wait_for_turn().await.unwrap();
        drop(later);
        assert_eq!(tracked_users(&in_flight), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn a_turn_that_stays_held_gives_draft_busy_after_the_turn_wait() {
        let in_flight = Arc::new(UserRequestsInFlight::default());
        let user = Uuid::new_v4();
        let mut first = take_place(&in_flight, user).unwrap();
        let mut second = take_place(&in_flight, user).unwrap();
        first.wait_for_turn().await.unwrap();
        let started = tokio::time::Instant::now();
        let refused = second.wait_for_turn().await.err().unwrap();
        assert!(started.elapsed() >= TURN_WAIT);
        assert_eq!(refused.status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(refused.detail["code"], "DRAFT_BUSY");
        assert_eq!(refused.retry_after, Some(RETRY_AFTER_SECONDS));
        drop((first, second));
        assert_eq!(tracked_users(&in_flight), 0);
    }
}
