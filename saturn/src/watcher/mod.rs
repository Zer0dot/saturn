//! Watcher runtime — agent-defined polling primitive.
//!
//! Solves the gap left by schedules / webhooks / MCP push-notifications:
//! "wake the agent when something happens out there, cheaply." The agent
//! owns a `poll_command`; Saturn owns the schedule, sandbox, output capture,
//! and the fire-on-non-empty-stdout gate. Empty stdout = no fire = no LLM
//! cost. Combined with `interval_seconds=0` (continuous long-poll mode),
//! this lands chat-style triggers (Telegram, Slack-without-MCP, etc.) at
//! sub-3-second end-to-end latency without burning tokens during idle.
//!
//! ## Tick model
//!
//! `WatcherRuntime::tick` is called from the dispatcher loop alongside
//! `scheduler::tick`. The tick fn:
//! 1. Lists watchers with `next_fire_at <= now` AND `enabled = true`
//!    (filter at the SQL level via `db::list_due_watchers`).
//! 2. For each, checks the in-memory `in_flight` set. If already running,
//!    skips this tick (overlap-skip semantics — no concurrent-poll
//!    pile-up under sustained slowness).
//! 3. Otherwise inserts the id into `in_flight` and **spawns** a tokio
//!    task running `run_watcher_poll`. The tick fn returns immediately;
//!    the dispatcher continues to its next steps (auto-terminate,
//!    dispatch, etc.) without waiting on the poll itself, which can take
//!    tens of seconds for HTTP long-polls.
//!
//! ## In-memory state
//!
//! `in_flight: Arc<Mutex<HashSet<String>>>` — `integration_id`s of polls
//! currently executing. Set on spawn, cleared on completion (in a
//! `tokio::spawn` finalizer). In-memory only because crash recovery is
//! automatic: on restart, any due watchers reappear in `list_due_watchers`
//! and the first tick spawns fresh polls. No DB-backed `is_running` flag
//! to risk going stale across crashes.
//!
//! ## Module layout
//!
//! A poll run flows through the phase submodules in order:
//! [`credentials`] (resolve + decrypt refs) → [`poll`] (dispatch the
//! shell or http_poll request) → [`outcome`] (fire / error / no-fire
//! handling) → [`state_write`] (the single post-poll DB write
//! chokepoint). [`diag`] holds the credential-scrub + truncation
//! helpers shared by every phase that persists output.

mod credentials;
mod diag;
mod outcome;
mod poll;
mod state_write;

use crate::api::integrations::WatcherConfig;
use crate::config::Config;
use crate::credentials::CredentialKey;
use crate::db::{self, SqlitePool};
use crate::events::SystemEvent;
use crate::tools::sandbox::SandboxPolicy;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use tokio::sync::broadcast;
use tokio::task::AbortHandle;
use tracing::trace;

/// Seed `next_fire_at = now()` for the given watcher if (and only if)
/// every entry in its `credential_refs` resolves to an existing
/// credential. Used after credential-collection callbacks complete to
/// gate the runtime from polling a watcher whose credentials haven't
/// all landed yet.
///
/// Returns `Ok(true)` if the seed happened, `Ok(false)` if at least one
/// credential is still missing (or if the watcher already had a
/// `next_fire_at` set, or wasn't kind=watcher). Idempotent.
///
/// Called from `handle_callback_response`:
/// - on `mcp_credential` last-of-batch: scans every dependent watcher.
/// - on `watcher_credential` last-of-batch: invoked for the specific
///   watcher that just got its last own-credential.
pub async fn seed_if_credentials_ready(
    pool: &SqlitePool,
    watcher_integration_id: &str,
) -> Result<bool, sqlx::Error> {
    let Some(integration) = db::get_integration(pool, watcher_integration_id).await? else {
        return Ok(false);
    };
    if integration.kind != "watcher" {
        return Ok(false);
    }
    if integration.next_fire_at.is_some() {
        // Already seeded; idempotent no-op.
        return Ok(false);
    }
    let Ok(cfg) = serde_json::from_value::<WatcherConfig>(integration.config.clone()) else {
        return Ok(false);
    };
    if !cfg.enabled {
        return Ok(false);
    }
    for cref in &cfg.credential_refs {
        let exists = db::get_encrypted_credential_by_name(pool, &cref.source_credential_name)
            .await?
            .is_some();
        if !exists {
            return Ok(false);
        }
    }
    let now_secs = chrono::Utc::now().timestamp();
    db::set_integration_next_fire_at(pool, watcher_integration_id, now_secs).await?;
    Ok(true)
}

/// Find every kind=watcher integration whose credential_refs reference
/// any credential under `mcp:<mcp_integration_id>:*`. Used after an
/// MCP credential lands to identify which watchers might now be ready
/// for `seed_if_credentials_ready`. Returns integration IDs.
pub async fn watchers_dependent_on_mcp(
    pool: &SqlitePool,
    mcp_integration_id: &str,
) -> Result<Vec<String>, sqlx::Error> {
    // SQLite json_each produces one row per credential_refs element.
    // We filter on the source_credential_name prefix matching this
    // MCP's namespace. Returns unique integration ids.
    let prefix = format!("mcp:{}:", mcp_integration_id);
    let pattern = format!("{}%", prefix);
    let rows: Vec<(String,)> = sqlx::query_as(
        "SELECT DISTINCT i.id FROM integrations i, json_each(i.config, '$.credential_refs') je \
         WHERE i.kind = 'watcher' \
           AND i.next_fire_at IS NULL \
           AND json_extract(je.value, '$.source_credential_name') LIKE ?",
    )
    .bind(pattern)
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(|(id,)| id).collect())
}

/// RAII guard: ensures the `in_flight` slot for a watcher is cleared
/// even if `run_watcher_poll` panics. Without this, a panic anywhere
/// inside the spawned task would leave the watcher permanently marked
/// in-flight and silently dark — subsequent ticks would skip it forever
/// with no error signal. The Drop impl runs during unwind, including on
/// panic; mutex-poisoning is recovered via `into_inner` since the slot
/// owner ID is the only state and a stale `HashSet` write is harmless.
struct InFlightGuard {
    in_flight: Arc<Mutex<HashSet<String>>>,
    cancels: Arc<Mutex<HashMap<String, AbortHandle>>>,
    id: String,
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        match self.in_flight.lock() {
            Ok(mut g) => {
                g.remove(&self.id);
            }
            Err(poisoned) => {
                poisoned.into_inner().remove(&self.id);
            }
        }
        // Drop our abort handle too: the poll is finishing, so it's stale.
        match self.cancels.lock() {
            Ok(mut g) => {
                g.remove(&self.id);
            }
            Err(poisoned) => {
                poisoned.into_inner().remove(&self.id);
            }
        }
    }
}

/// Register a poll task's abort handle so `WatcherRuntime::cancel` can reach
/// it. Skips registration when the task has ALREADY finished: on the
/// multi-threaded runtime a fast poll can complete on another worker before
/// this runs, and its `InFlightGuard` (which removes the entry) then has
/// nothing to remove — inserting afterward would leak a stale handle for a
/// watcher that never repolls. Holding the lock across the `is_finished` check
/// closes the window: a task is only marked finished after its guard's removal
/// runs, and that removal contends for this same lock.
fn register_poll_abort(
    cancels: &Arc<Mutex<HashMap<String, AbortHandle>>>,
    id: String,
    handle: AbortHandle,
) {
    let mut guard = match cancels.lock() {
        Ok(g) => g,
        Err(poisoned) => poisoned.into_inner(),
    };
    if !handle.is_finished() {
        guard.insert(id, handle);
    }
}

/// Public-facing state for the watcher event loop. Cheap to clone — only
/// the in-flight tracker is shared.
#[derive(Clone)]
pub struct WatcherRuntime {
    in_flight: Arc<Mutex<HashSet<String>>>,
    /// `integration_id` → abort handle for that watcher's currently in-flight
    /// poll task. Lets `cancel` abort a running poll the instant its watcher is
    /// deleted; aborting drops the poll's `run_oneshot` future, whose
    /// group-kill guard then reaps the whole subprocess tree. Best-effort: a
    /// stale handle (poll already finished) aborts nothing. Cleared by
    /// `InFlightGuard` on completion; `register_poll_abort` additionally skips
    /// registering an already-finished task, so the map holds only genuinely
    /// in-flight polls (no stale entries for watchers that never repoll).
    cancels: Arc<Mutex<HashMap<String, AbortHandle>>>,
}

impl WatcherRuntime {
    pub fn new() -> Self {
        Self {
            in_flight: Arc::new(Mutex::new(HashSet::new())),
            cancels: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Abort the in-flight poll for `integration_id`, if any, and forget it.
    /// Idempotent — a no-op when nothing is in flight. Called from the watcher
    /// delete paths so a deleted watcher's subprocess tree dies immediately
    /// rather than after `timeout_seconds`.
    pub fn cancel(&self, integration_id: &str) {
        let handle = {
            let mut guard = match self.cancels.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            guard.remove(integration_id)
        };
        if let Some(h) = handle {
            h.abort();
        }
    }

    /// Run one watcher tick. Spawns per-watcher poll tasks for due rows
    /// and returns the count spawned. Errors during a single watcher's
    /// processing are logged and skipped so one bad row can't take down
    /// the whole tick.
    pub async fn tick(
        &self,
        pool: &SqlitePool,
        events: &broadcast::Sender<SystemEvent>,
        config: &Arc<Config>,
        sandbox: &Arc<SandboxPolicy>,
        credential_key: &Arc<CredentialKey>,
    ) -> Result<usize, sqlx::Error> {
        let now_secs = chrono::Utc::now().timestamp();
        let due = db::list_due_watchers(pool, now_secs).await?;
        if due.is_empty() {
            return Ok(0);
        }

        let mut spawned = 0usize;
        for watcher in due {
            // Overlap-skip: if a previous poll for this watcher is still
            // in flight, don't spawn a second one. `HashSet::insert`
            // returns false when the key was already present.
            let inserted = {
                let mut guard = self.in_flight.lock().unwrap();
                guard.insert(watcher.id.clone())
            };
            if !inserted {
                // Overlap-skip is normal steady-state for slow polls — keep it
                // at trace so it doesn't flood debug logs every tick.
                trace!(
                    integration_id = %watcher.id,
                    "watcher tick: skip — previous poll still in flight"
                );
                continue;
            }

            // Spawn the poll. `InFlightGuard` clears the slot on Drop,
            // so the cleanup runs even if `run_watcher_poll` panics —
            // critical because a leaked slot makes the watcher silently
            // dark forever (subsequent ticks see "still in flight" and
            // skip with no error signal).
            let pool = pool.clone();
            let events = events.clone();
            let config = config.clone();
            let sandbox = sandbox.clone();
            let credential_key = credential_key.clone();
            let in_flight = self.in_flight.clone();
            let cancels = self.cancels.clone();
            let watcher_id = watcher.id.clone();
            let cancel_key = watcher.id.clone();
            let join = tokio::spawn(async move {
                let _guard = InFlightGuard {
                    in_flight,
                    cancels,
                    id: watcher_id,
                };
                poll::run_watcher_poll(&pool, &events, &config, &sandbox, &credential_key, watcher)
                    .await;
                // _guard drops here on success; on panic, the unwind
                // also runs Drop. Either way the slot + cancel handle clear.
            });
            // Register the abort handle so `cancel` can reach this poll on
            // delete.
            register_poll_abort(&self.cancels, cancel_key, join.abort_handle());
            spawned += 1;
        }
        Ok(spawned)
    }
}

impl Default for WatcherRuntime {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn cancel_aborts_registered_in_flight_poll() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let rt = WatcherRuntime::new();
        let completed = Arc::new(AtomicBool::new(false));
        let flag = completed.clone();
        let join = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(30)).await;
            flag.store(true, Ordering::SeqCst);
        });
        rt.cancels
            .lock()
            .unwrap()
            .insert("w1".to_string(), join.abort_handle());

        rt.cancel("w1");

        // Aborted: awaiting yields a cancelled JoinError, the body never ran,
        // and the registry entry is gone.
        let res = join.await;
        assert!(res.is_err() && res.unwrap_err().is_cancelled());
        assert!(!completed.load(Ordering::SeqCst));
        assert!(rt.cancels.lock().unwrap().is_empty());
    }

    #[test]
    fn cancel_unknown_id_is_noop() {
        let rt = WatcherRuntime::new();
        rt.cancel("does-not-exist"); // must not panic
        assert!(rt.cancels.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn register_poll_abort_skips_already_finished_task() {
        // The multi-thread runtime can finish a fast poll before `tick` runs
        // the insert; its guard then removes nothing, so registering the stale
        // handle would leak an entry for a watcher that never repolls.
        let cancels = Arc::new(Mutex::new(HashMap::new()));
        let join = tokio::spawn(async {});
        let handle = join.abort_handle();
        join.await.unwrap();
        assert!(handle.is_finished());

        register_poll_abort(&cancels, "w1".to_string(), handle);
        assert!(
            cancels.lock().unwrap().is_empty(),
            "a finished task's handle must not be registered (no stale leak)"
        );
    }

    #[tokio::test]
    async fn register_poll_abort_registers_running_task() {
        let cancels = Arc::new(Mutex::new(HashMap::new()));
        let join = tokio::spawn(async { tokio::time::sleep(Duration::from_secs(30)).await });
        register_poll_abort(&cancels, "w1".to_string(), join.abort_handle());
        assert!(
            cancels.lock().unwrap().contains_key("w1"),
            "a running poll's handle must be registered so cancel can reach it"
        );
        join.abort();
    }

    #[tokio::test]
    async fn in_flight_guard_clears_both_maps_on_drop() {
        let in_flight = Arc::new(Mutex::new(HashSet::new()));
        let cancels = Arc::new(Mutex::new(HashMap::new()));
        let join = tokio::spawn(async {});
        in_flight.lock().unwrap().insert("w1".to_string());
        cancels
            .lock()
            .unwrap()
            .insert("w1".to_string(), join.abort_handle());
        {
            let _g = InFlightGuard {
                in_flight: in_flight.clone(),
                cancels: cancels.clone(),
                id: "w1".to_string(),
            };
        }
        assert!(
            in_flight.lock().unwrap().is_empty(),
            "in_flight cleared on drop"
        );
        assert!(
            cancels.lock().unwrap().is_empty(),
            "cancel handle cleared on drop"
        );
        let _ = join.await;
    }

    #[test]
    fn watcher_runtime_in_flight_starts_empty() {
        let rt = WatcherRuntime::new();
        assert!(rt.in_flight.lock().unwrap().is_empty());
    }
}
