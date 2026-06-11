//! Synchronous `use_skill` support: a caller can block its own turn until a
//! skill-execution fork resolves, returning the fork's result as the tool
//! result (the "traditional skill" shape) instead of receiving it later as a
//! CallbackResponse inbox message.
//!
//! Two pieces:
//! - [`SyncParked`] — an in-memory set of the spawn-callback ids currently
//!   being awaited synchronously. The dispatcher subtracts its length from the
//!   executing-agent count so a parked caller (which is sleeping, not
//!   computing) doesn't consume a `max_concurrent` slot its own fork needs —
//!   otherwise enough concurrent sync skills would starve their forks of
//!   dispatch slots and deadlock. `send_message` consults the same set via
//!   [`is_awaited`] to suppress the redundant inbox delivery when a sync caller
//!   is already waiting on this specific callback.
//! - [`block_for_skill_result`] — polls the callback row until it reaches a
//!   terminal state or a backstop timeout fires. Polling (vs an in-memory
//!   signal) is crash-robust (no state to lose) and idiomatic to the
//!   dispatcher's polling design; completion latency is bounded by the poll
//!   interval, negligible for skills that run seconds-to-minutes.

use crate::db::{self, CallbackStatus, SqlitePool};
use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Spawn-callback ids currently awaited by a blocking `use_skill` caller.
/// One entry per parked caller (a turn's tool loop is sequential, so a caller
/// blocks on at most one skill at a time).
pub type SyncParked = Arc<Mutex<HashSet<String>>>;

/// Construct an empty parked-set. Created once per process in the dispatcher,
/// cloned into each `ExecutorContext`/`ToolContext`. In-memory by design —
/// resets on restart, which is correct (blocked turns don't survive a crash).
pub fn new_parked() -> SyncParked {
    Arc::new(Mutex::new(HashSet::new()))
}

/// Whether a synchronous `use_skill` caller is currently awaiting this exact
/// callback. `send_message`'s callback-fulfill path uses this to suppress the
/// redundant inbox CallbackResponse (the caller reads `response_payload`
/// directly). Keyed on the specific callback id, so an unrelated reply
/// arriving while a caller is parked is unaffected. Poison-tolerant: on a
/// poisoned lock it reports "not awaited", degrading to normal inbox delivery
/// (at worst a redundant message) rather than panicking the sender.
pub fn is_awaited(set: &SyncParked, callback_id: &str) -> bool {
    set.lock().map(|s| s.contains(callback_id)).unwrap_or(false)
}

/// RAII membership in the parked-set. Inserts `callback_id` on construction,
/// removes it on drop. `Drop` is synchronous (lock + `HashSet::remove`), so it
/// fires correctly on every `use_skill` exit path — normal return, backstop
/// timeout, and the executor dropping the tool future on an operator-stop /
/// priority interrupt (no async cleanup needed).
pub struct ParkGuard {
    set: SyncParked,
    callback_id: String,
}

impl ParkGuard {
    pub fn new(set: SyncParked, callback_id: String) -> Self {
        set.lock().unwrap().insert(callback_id.clone());
        Self { set, callback_id }
    }
}

impl Drop for ParkGuard {
    fn drop(&mut self) {
        // Defensive against a poisoned lock during unwind: never double-panic
        // from a destructor.
        if let Ok(mut s) = self.set.lock() {
            s.remove(&self.callback_id);
        }
    }
}

/// The terminal state a blocking caller observes.
#[derive(Debug)]
pub enum SkillBlockOutcome {
    /// Fork fulfilled the callback; carries the stored `response_payload`.
    Fulfilled(Option<String>),
    /// Fork's spawn callback was failed (fork terminated without answering).
    Failed,
    /// Backstop timeout elapsed while still pending.
    TimedOut,
    /// Callback row disappeared (should not happen; treated as an error).
    Vanished,
    /// DB error while polling.
    DbError(String),
}

/// Poll `callback_id` every `poll_interval` until it is fulfilled/failed or
/// `timeout` elapses. The whole poll loop is wrapped in a single
/// `tokio::time::timeout`, so the backstop fires regardless of where in the
/// cycle we are.
pub async fn block_for_skill_result(
    pool: &SqlitePool,
    callback_id: &str,
    timeout: Duration,
    poll_interval: Duration,
) -> SkillBlockOutcome {
    let poll = async {
        loop {
            tokio::time::sleep(poll_interval).await;
            match db::get_callback(pool, callback_id).await {
                Ok(Some(cb)) => match cb.status {
                    CallbackStatus::Fulfilled => {
                        return SkillBlockOutcome::Fulfilled(cb.response_payload)
                    }
                    CallbackStatus::Failed => return SkillBlockOutcome::Failed,
                    CallbackStatus::Pending => {
                        tracing::trace!(callback_id = %callback_id, "use_skill: still pending");
                        continue;
                    }
                },
                Ok(None) => return SkillBlockOutcome::Vanished,
                Err(e) => return SkillBlockOutcome::DbError(e.to_string()),
            }
        }
    };
    match tokio::time::timeout(timeout, poll).await {
        Ok(outcome) => outcome,
        Err(_) => SkillBlockOutcome::TimedOut,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn park_guard_inserts_then_removes_on_drop() {
        let set = new_parked();
        {
            let _g = ParkGuard::new(set.clone(), "cb-1".into());
            assert!(set.lock().unwrap().contains("cb-1"));
            assert_eq!(set.lock().unwrap().len(), 1);
        }
        assert!(!set.lock().unwrap().contains("cb-1"));
        assert!(set.lock().unwrap().is_empty());
    }

    #[test]
    fn park_guard_len_counts_distinct_parked_callers() {
        let set = new_parked();
        let _a = ParkGuard::new(set.clone(), "cb-a".into());
        let _b = ParkGuard::new(set.clone(), "cb-b".into());
        // Two parked callers → two entries → the dispatcher frees two slots.
        assert_eq!(set.lock().unwrap().len(), 2);
    }

    #[test]
    fn is_awaited_tracks_park_membership() {
        // The exact gate send_message uses to suppress the inbox CallbackResponse.
        let set = new_parked();
        assert!(!is_awaited(&set, "cb-1"));
        let g = ParkGuard::new(set.clone(), "cb-1".into());
        assert!(is_awaited(&set, "cb-1")); // parked → suppress inbox
        assert!(!is_awaited(&set, "cb-2")); // unrelated callback → never suppressed
        drop(g);
        assert!(!is_awaited(&set, "cb-1")); // un-parked → deliver normally
    }
}
