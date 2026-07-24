//! Watcher runtime: agent owns `poll_command`; Saturn owns scheduling, sandboxing,
//! and the fire-on-non-empty-stdout gate (no LLM cost on empty polls).
//!
//! `tick()` spawns a task per due watcher, returning immediately; in-memory `in_flight`
//! gives crash-safe overlap-skip. Flow: `credentials` → `poll` → `outcome` → `state_write`
//! (chokepoint); `diag` holds shared scrub/truncation helpers.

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

/// Seeds `next_fire_at = now()` iff every `credential_refs` entry resolves
/// to an existing credential (gates polling until credentials land).
/// Returns Ok(true) if seeded, Ok(false) if incomplete/already-seeded/not
/// kind=watcher. Idempotent.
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

/// Returns kind=watcher integration ids whose credential_refs reference
/// `mcp:<mcp_integration_id>:*` — candidates for `seed_if_credentials_ready`.
pub async fn watchers_dependent_on_mcp(
    pool: &SqlitePool,
    mcp_integration_id: &str,
) -> Result<Vec<String>, sqlx::Error> {
    // json_each yields one row per credential_refs element; filtered by
    // source_credential_name prefix matching this MCP's namespace.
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

/// RAII guard clearing the `in_flight` slot even on panic (Drop runs
/// during unwind) — otherwise the watcher stays marked in-flight forever
/// and silently dark. Mutex poisoning recovered via `into_inner` (a stale
/// HashSet write here is harmless).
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

/// Registers a poll's abort handle for `cancel`, skipping already-finished
/// tasks: a fast poll can finish before this runs, leaving its
/// `InFlightGuard` nothing to remove — inserting after would leak a stale
/// handle. Holding the lock across `is_finished` closes that race.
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

/// Public-facing watcher-loop state; cheap to clone (only the in-flight tracker is shared).
#[derive(Clone)]
pub struct WatcherRuntime {
    in_flight: Arc<Mutex<HashSet<String>>>,
    /// `integration_id` → abort handle for its in-flight poll; lets `cancel`
    /// kill a running poll on delete (drops `run_oneshot`'s future, whose
    /// group-kill guard reaps the subprocess tree). `InFlightGuard` clears
    /// entries; `register_poll_abort` skips finished tasks to avoid stale ones.
    cancels: Arc<Mutex<HashMap<String, AbortHandle>>>,
}

impl WatcherRuntime {
    pub fn new() -> Self {
        Self {
            in_flight: Arc::new(Mutex::new(HashSet::new())),
            cancels: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Aborts the in-flight poll for `integration_id` (idempotent no-op if none);
    /// called on watcher delete so its subprocess tree dies now, not after timeout_seconds.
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

    /// Runs one tick: spawns a poll task per due watcher, returns the count
    /// spawned. A bad row is logged and skipped, not fatal to the tick.
    pub async fn tick(
        &self,
        pool: &SqlitePool,
        events: &broadcast::Sender<SystemEvent>,
        config: &Arc<Config>,
        sandbox: &Arc<SandboxPolicy>,
        credential_key: &Arc<CredentialKey>,
        interrupt_map: &crate::InterruptMap,
    ) -> Result<usize, sqlx::Error> {
        let now_secs = chrono::Utc::now().timestamp();
        let due = db::list_due_watchers(pool, now_secs).await?;
        if due.is_empty() {
            return Ok(0);
        }

        let mut spawned = 0usize;
        for watcher in due {
            // Overlap-skip: don't spawn if still in flight (HashSet::insert
            // returns false when the key already exists).
            let inserted = {
                let mut guard = self.in_flight.lock().unwrap();
                guard.insert(watcher.id.clone())
            };
            if !inserted {
                // Overlap-skip is normal for slow polls; trace-level to avoid log floods.
                trace!(
                    integration_id = %watcher.id,
                    "watcher tick: skip — previous poll still in flight"
                );
                continue;
            }

            // InFlightGuard clears the slot on Drop even if run_watcher_poll panics —
            // a leaked slot would silently dark the watcher forever (skipped every tick).
            let pool = pool.clone();
            let events = events.clone();
            let config = config.clone();
            let sandbox = sandbox.clone();
            let credential_key = credential_key.clone();
            let interrupt_map = interrupt_map.clone();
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
                poll::run_watcher_poll(
                    &pool,
                    &events,
                    &config,
                    &sandbox,
                    &credential_key,
                    &interrupt_map,
                    watcher,
                )
                .await;
                // _guard drops here (success or panic), clearing slot + cancel handle.
            });
            // Register the abort handle so cancel can reach this poll on delete.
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

        // Aborted: yields a cancelled JoinError; body never ran, registry entry gone.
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
        // A fast poll can finish before tick's insert runs; its guard then
        // removes nothing, so registering the handle would leak a stale entry.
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
