//! Synchronous `use_skill`: blocks the caller's turn until its skill fork
//! resolves, returning the result directly instead of an inbox message.
//! [`SyncParked`] frees the caller's `max_concurrent` slot for the awaited
//! fork — without it, concurrent sync skills could starve their own forks
//! and deadlock. [`is_awaited`] skips the redundant inbox send; [`wake`] ends
//! a [`block_for_skill_result`] wait, which also re-reads the callback slowly.

use crate::db::{self, CallbackStatus, SqlitePool};
use std::collections::HashSet;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;
use tokio::sync::{broadcast, Notify};
use tokio::time::Instant;

/// Spawn-callback ids awaited by blocking `use_skill` callers — one entry
/// per caller (a turn's tool loop is sequential, so at most one skill at a time).
#[derive(Default)]
pub struct Parked {
    callbacks: Mutex<HashSet<String>>,
    /// The dispatcher's wake-up, so that it refills the slot parking frees.
    dispatcher: Arc<Notify>,
}

impl Parked {
    pub(crate) fn waking(dispatcher: Arc<Notify>) -> SyncParked {
        Arc::new(Self {
            dispatcher,
            ..Self::default()
        })
    }

    pub(crate) fn count(&self) -> usize {
        self.callbacks.lock().unwrap().len()
    }
}

pub type SyncParked = Arc<Parked>;

/// Empty parked-set, created once in the dispatcher and cloned into every
/// `ExecutorContext`/`ToolContext`. In-memory by design: resetting on
/// restart is correct since blocked turns don't survive a crash anyway.
pub fn new_parked() -> SyncParked {
    SyncParked::default()
}

/// Whether a sync `use_skill` caller awaits this exact callback. `send_message`
/// uses it to suppress the redundant inbox response (caller reads
/// `response_payload` directly). Poisoned lock degrades to "not awaited".
pub fn is_awaited(set: &SyncParked, callback_id: &str) -> bool {
    let callbacks = set.callbacks.lock();
    callbacks.is_ok_and(|callbacks| callbacks.contains(callback_id))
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
        set.callbacks.lock().unwrap().insert(callback_id.clone());
        set.dispatcher.notify_one();
        Self { set, callback_id }
    }
}

impl Drop for ParkGuard {
    fn drop(&mut self) {
        // Guard a poisoned lock during unwind — a destructor must never double-panic.
        if let Ok(mut callbacks) = self.set.callbacks.lock() {
            callbacks.remove(&self.callback_id);
        }
    }
}

/// Unwoken callers re-read their callback once every this many poll intervals.
const RECHECK_POLLS: u32 = 10;

/// Callback ids as they resolve; `None` stands for any that went unseen.
static RESOLVED: LazyLock<broadcast::Sender<Option<String>>> =
    LazyLock::new(|| broadcast::channel(64).0);

/// Wakes the caller blocked on `callback_id`, or every caller when `None`.
/// Call after the resolution commits.
pub(crate) fn wake(callback_id: Option<&str>) {
    let _ = RESOLVED.send(callback_id.map(str::to_string));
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
    DbError(String),
}

/// Waits until `callback_id` is fulfilled/failed or `timeout` elapses. Without
/// a [`wake`] the row is re-read every [`RECHECK_POLLS`] poll intervals.
pub async fn block_for_skill_result(
    pool: &SqlitePool,
    callback_id: &str,
    timeout: Duration,
    poll_interval: Duration,
) -> SkillBlockOutcome {
    // Subscribed before the first read, so no resolution slips in between.
    let mut resolved = RESOLVED.subscribe();
    let deadline = Instant::now() + timeout;
    loop {
        match db::get_callback(pool, callback_id).await {
            Ok(Some(cb)) => match cb.status {
                CallbackStatus::Fulfilled => {
                    return SkillBlockOutcome::Fulfilled(cb.response_payload)
                }
                CallbackStatus::Failed => return SkillBlockOutcome::Failed,
                CallbackStatus::Pending => {}
            },
            Ok(None) => return SkillBlockOutcome::Vanished,
            Err(e) => return SkillBlockOutcome::DbError(e.to_string()),
        }
        let now = Instant::now();
        if now >= deadline {
            return SkillBlockOutcome::TimedOut;
        }
        let recheck = deadline.min(now + poll_interval * RECHECK_POLLS);
        // A lagged receiver may have missed this id, which ends the wait too.
        let woken =
            async { while matches!(resolved.recv().await, Ok(Some(id)) if id != callback_id) {} };
        let _ = tokio::time::timeout_at(recheck, woken).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A scan that ran before the caller parked refused its fork the slot.
    #[tokio::test]
    async fn parking_wakes_the_dispatcher() {
        let dispatcher = Arc::new(Notify::new());
        let _guard = ParkGuard::new(Parked::waking(dispatcher.clone()), "cb-1".into());
        let woken = tokio::time::timeout(Duration::from_secs(5), dispatcher.notified());
        woken.await.expect("the freed slot went unannounced");
    }

    #[test]
    fn park_guard_membership_drives_is_awaited() {
        let set = new_parked();
        assert!(!is_awaited(&set, "cb-1"));
        let a = ParkGuard::new(set.clone(), "cb-1".into());
        let b = ParkGuard::new(set.clone(), "cb-2".into());
        // One entry per parked caller: the dispatcher frees that many slots.
        assert_eq!(set.count(), 2);
        assert!(is_awaited(&set, "cb-1"));
        assert!(!is_awaited(&set, "cb-3"));
        drop(a);
        assert!(!is_awaited(&set, "cb-1"));
        drop(b);
        assert_eq!(set.count(), 0);
    }
}
