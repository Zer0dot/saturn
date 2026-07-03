//! Synchronous `use_skill`: blocks the caller's turn until its skill fork
//! resolves, returning the result directly instead of an inbox message.
//! [`SyncParked`] frees the caller's `max_concurrent` slot for the awaited
//! fork — without it, concurrent sync skills could starve their own forks
//! and deadlock. [`is_awaited`] skips the redundant inbox send;
//! [`block_for_skill_result`] polls to terminal/timeout (crash-robust, costs latency).

use crate::db::{self, CallbackStatus, SqlitePool};
use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Spawn-callback ids awaited by blocking `use_skill` callers — one entry
/// per caller (a turn's tool loop is sequential, so at most one skill at a time).
pub type SyncParked = Arc<Mutex<HashSet<String>>>;

/// Empty parked-set, created once in the dispatcher and cloned into every
/// `ExecutorContext`/`ToolContext`. In-memory by design: resetting on
/// restart is correct since blocked turns don't survive a crash anyway.
pub fn new_parked() -> SyncParked {
    Arc::new(Mutex::new(HashSet::new()))
}

/// Whether a sync `use_skill` caller awaits this exact callback. `send_message`
/// uses it to suppress the redundant inbox response (caller reads
/// `response_payload` directly). Poisoned lock degrades to "not awaited".
pub fn is_awaited(set: &SyncParked, callback_id: &str) -> bool {
    set.lock().map(|s| s.contains(callback_id)).unwrap_or(false)
}

/// RAII membership in the parked-set: inserts on construction, removes on
/// drop. `Drop` is synchronous, so it fires on every exit path — normal
/// return, backstop timeout, or the tool future being dropped on interrupt.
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
        // Guard a poisoned lock during unwind — a destructor must never double-panic.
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

/// Polls `callback_id` every `poll_interval` until fulfilled/failed or
/// `timeout` elapses; the loop runs inside one `tokio::time::timeout`, so
/// the backstop fires regardless of where in the poll cycle we are.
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
        // The exact gate send_message uses to suppress the inbox response.
        let set = new_parked();
        assert!(!is_awaited(&set, "cb-1"));
        let g = ParkGuard::new(set.clone(), "cb-1".into());
        assert!(is_awaited(&set, "cb-1")); // parked → suppress inbox
        assert!(!is_awaited(&set, "cb-2")); // unrelated callback → never suppressed
        drop(g);
        assert!(!is_awaited(&set, "cb-1")); // un-parked → deliver normally
    }
}
