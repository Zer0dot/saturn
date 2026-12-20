//! Watcher runtime: agent owns `poll_command`; Saturn owns scheduling, sandboxing,
//! and the fire-on-non-empty-stdout gate (no LLM cost on empty polls).
//!
//! `tick()` spawns a task per due watcher, returning immediately; in-memory `in_flight`
//! gives crash-safe overlap-skip. Flow: `credentials` → `poll` → `outcome` → `state_write`
//! (chokepoint); `diag` holds shared scrub/truncation helpers.

pub(crate) mod communication;
mod credentials;
mod diag;
mod outcome;
mod poll;
mod realtime;
mod state_write;

use crate::api::integrations::{derive_status, WatcherConfig};
use crate::config::Config;
use crate::credentials::CredentialKey;
use crate::db::{self, SqlitePool};
use crate::events::{self, IntegrationActor, SystemEvent};
use crate::tools::sandbox::SandboxPolicy;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tokio::sync::broadcast;
use tokio::task::AbortHandle;

#[cfg(test)]
use tokio::sync::oneshot;
use tracing::trace;

// A no-fire poll can change the status too; TriggerFired is not sufficient.
// Look at persisted state after every outcome, including termination-on-error.
async fn emit_watcher_status_change(
    pool: &SqlitePool,
    events: &broadcast::Sender<SystemEvent>,
    id: &str,
    before: &str,
) {
    if events.receiver_count() == 0 {
        return;
    }
    let Ok(Some(row)) = db::get_integration(pool, id).await else {
        return;
    };
    if derive_status(&row.kind, &row.config) == before {
        return;
    }
    let Ok(targets) = db::get_agents_for_integration(pool, id).await else {
        return;
    };
    if let Some(target) = targets.first() {
        events::emit(
            events,
            SystemEvent::IntegrationUpdated {
                id: row.id,
                agent_id: target.id.clone(),
                kind: row.kind,
                fields_changed: vec!["status".into()],
                by: IntegrationActor::System,
            },
        );
    }
}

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
    if !cfg.enabled || db::watcher_has_unaccepted_credentials(pool, watcher_integration_id).await? {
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

/// A generation is reserved before spawning and only released by its matching task.
/// This lets cancellation close the spawn-to-registration window without allowing
/// an old cleanup to erase a replacement task's abort handle.
struct PollSlot {
    generation: u64,
    handle: Option<AbortHandle>,
}

#[derive(Default)]
struct PollRegistry {
    next_generation: u64,
    slots: HashMap<String, PollSlot>,
}

type SharedPollRegistry = Arc<Mutex<PollRegistry>>;

#[cfg(test)]
struct TickRegistrationBarrier {
    spawned: Mutex<Option<oneshot::Sender<()>>>,
    release: tokio::sync::Mutex<Option<oneshot::Receiver<()>>>,
}

#[cfg(test)]
impl TickRegistrationBarrier {
    fn new() -> (Arc<Self>, oneshot::Receiver<()>, oneshot::Sender<()>) {
        let (spawned_tx, spawned_rx) = oneshot::channel();
        let (release_tx, release_rx) = oneshot::channel();
        (
            Arc::new(Self {
                spawned: Mutex::new(Some(spawned_tx)),
                release: tokio::sync::Mutex::new(Some(release_rx)),
            }),
            spawned_rx,
            release_tx,
        )
    }

    async fn wait_after_spawn(&self) {
        if let Some(spawned) = lock_registry_sender(&self.spawned).take() {
            let _ = spawned.send(());
        }
        if let Some(release) = self.release.lock().await.take() {
            let _ = release.await;
        }
    }
}

#[cfg(test)]
fn lock_registry_sender(
    sender: &Mutex<Option<oneshot::Sender<()>>>,
) -> std::sync::MutexGuard<'_, Option<oneshot::Sender<()>>> {
    match sender.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

fn lock_registry(registry: &SharedPollRegistry) -> std::sync::MutexGuard<'_, PollRegistry> {
    match registry.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

/// RAII guard releasing only its generation's slot. A cancelled run may be
/// replaced before its task unwinds, so unconditional id-based cleanup is unsafe.
struct InFlightGuard {
    registry: SharedPollRegistry,
    id: String,
    generation: u64,
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        let mut registry = lock_registry(&self.registry);
        if registry
            .slots
            .get(&self.id)
            .is_some_and(|slot| slot.generation == self.generation)
        {
            registry.slots.remove(&self.id);
        }
    }
}

/// Registers a poll's abort handle and returns whether its start gate may open.
/// A cancellation that arrived after `spawn` but before this registration leaves
/// a cancelled slot, so the task is aborted without ever entering `run_watcher_poll`.
fn register_poll_abort(
    registry: &SharedPollRegistry,
    id: &str,
    generation: u64,
    handle: AbortHandle,
) -> bool {
    let mut registry = lock_registry(registry);
    let Some(slot) = registry.slots.get_mut(id) else {
        return false;
    };
    if slot.generation != generation || handle.is_finished() {
        return false;
    }
    slot.handle = Some(handle);
    true
}

/// Public-facing watcher-loop state; cheap to clone (only the poll registry is shared).
#[derive(Clone)]
pub struct WatcherRuntime {
    /// One slot per integration id. Each slot has a generation so cancellation,
    /// registration, and cleanup cannot affect a later same-id run.
    polls: SharedPollRegistry,
    github_token_cache: crate::github_app::GithubTokenCache,
    #[cfg(test)]
    registration_barrier: Option<Arc<TickRegistrationBarrier>>,
}

impl WatcherRuntime {
    pub fn new() -> Self {
        Self {
            polls: Arc::new(Mutex::new(PollRegistry::default())),
            github_token_cache: crate::github_app::GithubTokenCache::new(),
            #[cfg(test)]
            registration_barrier: None,
        }
    }

    #[cfg(test)]
    fn with_registration_barrier(barrier: Arc<TickRegistrationBarrier>) -> Self {
        let mut runtime = Self::new();
        runtime.registration_barrier = Some(barrier);
        runtime
    }

    /// Reserves a generation before the task exists. Cancellation removes its
    /// generation, so a legitimate later run may replace it while an active slot
    /// preserves overlap-skip semantics.
    fn reserve_poll(&self, integration_id: &str) -> Option<u64> {
        let mut registry = lock_registry(&self.polls);
        if registry.slots.contains_key(integration_id) {
            return None;
        }
        registry.next_generation = registry.next_generation.wrapping_add(1);
        let generation = registry.next_generation;
        registry.slots.insert(
            integration_id.to_string(),
            PollSlot {
                generation,
                handle: None,
            },
        );
        Some(generation)
    }

    /// Aborts the in-flight poll for `integration_id` (idempotent no-op if none).
    /// Removing the generation before aborting blocks a concurrently spawned task
    /// from registering or crossing its start gate after deletion.
    pub fn cancel(&self, integration_id: &str) {
        let handle = lock_registry(&self.polls)
            .slots
            .remove(integration_id)
            .and_then(|slot| slot.handle);
        if let Some(handle) = handle {
            handle.abort();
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
            let Some(generation) = self.reserve_poll(&watcher.id) else {
                trace!(
                    integration_id = %watcher.id,
                    "watcher tick: skip — previous poll still in flight"
                );
                continue;
            };

            let pool = pool.clone();
            let events = events.clone();
            let config = config.clone();
            let sandbox = sandbox.clone();
            let credential_key = credential_key.clone();
            let interrupt_map = interrupt_map.clone();
            let github_token_cache = self.github_token_cache.clone();
            let registry = self.polls.clone();
            let watcher_id = watcher.id.clone();
            let guard_id = watcher_id.clone();
            let (start_tx, start_rx) = tokio::sync::oneshot::channel();
            let join = tokio::spawn(async move {
                let _guard = InFlightGuard {
                    registry,
                    id: guard_id.clone(),
                    generation,
                };
                // Registration precedes this gate; a delete in the spawn/register
                // gap drops the sender and this task exits before poll side effects.
                if start_rx.await.is_err() {
                    return;
                }
                let prior_status = derive_status(&watcher.kind, &watcher.config);
                poll::run_watcher_poll(
                    poll::PollContext {
                        pool: &pool,
                        events: &events,
                        config: &config,
                        sandbox: &sandbox,
                        credential_key: &credential_key,
                        github_token_cache: &github_token_cache,
                        interrupt_map: &interrupt_map,
                    },
                    watcher,
                )
                .await;
                emit_watcher_status_change(&pool, &events, &guard_id, &prior_status).await;
            });
            #[cfg(test)]
            if let Some(barrier) = &self.registration_barrier {
                barrier.wait_after_spawn().await;
            }
            let registered =
                register_poll_abort(&self.polls, &watcher_id, generation, join.abort_handle());
            if registered {
                // The task cannot run before its abort handle is visible to cancel.
                let _ = start_tx.send(());
                spawned += 1;
            } else {
                join.abort();
            }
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
    use std::future::pending;
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio::sync::oneshot;

    fn guard(rt: &WatcherRuntime, id: &str, generation: u64) -> InFlightGuard {
        InFlightGuard {
            registry: rt.polls.clone(),
            id: id.to_string(),
            generation,
        }
    }

    #[tokio::test]
    async fn cancel_between_spawn_and_registration_never_launches_stale_poll() {
        let rt = WatcherRuntime::new();
        let generation = rt.reserve_poll("w1").expect("reserve poll");
        let (start_tx, start_rx) = oneshot::channel::<()>();
        let launched = Arc::new(AtomicBool::new(false));
        let task_launched = launched.clone();
        let task = tokio::spawn({
            let task_rt = rt.clone();
            async move {
                let _guard = guard(&task_rt, "w1", generation);
                if start_rx.await.is_ok() {
                    task_launched.store(true, Ordering::SeqCst);
                }
            }
        });

        // This is the deletion-in-the-spawn/register-gap barrier: cancellation
        // removes the reservation before the task can receive its start gate.
        rt.cancel("w1");
        assert!(
            !register_poll_abort(&rt.polls, "w1", generation, task.abort_handle()),
            "cancelled generation must reject late handle registration"
        );
        drop(start_tx);
        task.await.unwrap();

        assert!(!launched.load(Ordering::SeqCst));
        assert!(lock_registry(&rt.polls).slots.is_empty());
    }

    #[tokio::test]
    async fn old_generation_cleanup_keeps_replacement_handle_cancellable() {
        let rt = WatcherRuntime::new();
        let old_generation = rt.reserve_poll("w1").expect("reserve old");
        let old_guard = guard(&rt, "w1", old_generation);
        rt.cancel("w1");

        // Pause old cleanup by retaining its guard while a new legitimate run
        // takes the same id. Its generation must protect the new handle.
        let new_generation = rt.reserve_poll("w1").expect("reserve replacement");
        let (start_tx, start_rx) = oneshot::channel::<()>();
        let task = tokio::spawn({
            let registry = rt.polls.clone();
            async move {
                let _guard = InFlightGuard {
                    registry,
                    id: "w1".to_string(),
                    generation: new_generation,
                };
                start_rx.await.expect("start replacement");
                pending::<()>().await;
            }
        });
        assert!(register_poll_abort(
            &rt.polls,
            "w1",
            new_generation,
            task.abort_handle()
        ));
        start_tx.send(()).unwrap();
        drop(old_guard);
        assert!(lock_registry(&rt.polls)
            .slots
            .get("w1")
            .and_then(|slot| slot.handle.as_ref())
            .is_some());

        rt.cancel("w1");
        assert!(task.await.unwrap_err().is_cancelled());
        assert!(lock_registry(&rt.polls).slots.is_empty());
    }

    #[tokio::test]
    async fn finish_before_registration_leaves_no_handle() {
        let rt = WatcherRuntime::new();
        let generation = rt.reserve_poll("w1").expect("reserve poll");
        let task = tokio::spawn({
            let registry = rt.polls.clone();
            async move {
                let _guard = InFlightGuard {
                    registry,
                    id: "w1".to_string(),
                    generation,
                };
            }
        });
        let handle = task.abort_handle();
        task.await.unwrap();
        assert!(!register_poll_abort(&rt.polls, "w1", generation, handle));
        assert!(lock_registry(&rt.polls).slots.is_empty());
    }

    #[tokio::test]
    async fn ordinary_cancellation_aborts_registered_poll() {
        let rt = WatcherRuntime::new();
        let generation = rt.reserve_poll("w1").expect("reserve poll");
        let (start_tx, start_rx) = oneshot::channel::<()>();
        let task = tokio::spawn({
            let registry = rt.polls.clone();
            async move {
                let _guard = InFlightGuard {
                    registry,
                    id: "w1".to_string(),
                    generation,
                };
                start_rx.await.expect("start poll");
                pending::<()>().await;
            }
        });
        assert!(register_poll_abort(
            &rt.polls,
            "w1",
            generation,
            task.abort_handle()
        ));
        start_tx.send(()).unwrap();
        rt.cancel("w1");
        assert!(task.await.unwrap_err().is_cancelled());
        assert!(lock_registry(&rt.polls).slots.is_empty());
    }

    #[tokio::test]
    async fn rest_delete_between_tick_spawn_and_registration_never_starts_poll() {
        use crate::api::auth::CurrentUser;
        use crate::api::integrations::{test_delete_integration, WatcherConfig};
        use crate::api::AppState;
        use crate::config::Config;
        use crate::credentials::CredentialKey;
        use crate::db;
        use crate::events::SystemEvent;
        use crate::mcp::McpSupervisor;
        use crate::tools::sandbox::SandboxPolicy;
        use axum::extract::{Path, State};
        use axum::http::StatusCode;
        use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};

        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(
                SqliteConnectOptions::new()
                    .filename(":memory:")
                    .create_if_missing(true)
                    .foreign_keys(true),
            )
            .await
            .expect("open test database");
        db::run_migrations(&pool)
            .await
            .expect("migrate test database");
        db::ensure_system_user(&pool)
            .await
            .expect("seed system user");

        let agent = db::create_agent(
            &pool,
            "tick-delete-target",
            None,
            None,
            None,
            None,
            None,
            None,
            false,
        )
        .await
        .expect("create target agent");
        let user = db::create_user(&pool, "tick-delete-user")
            .await
            .expect("create REST user");
        let marker_dir = tempfile::tempdir().expect("marker directory");
        let marker = marker_dir.path().join("poll-started");
        let watcher_config = WatcherConfig {
            poll_command: format!("printf stale > {}", marker.display()),
            interval_seconds: 30,
            on_fire_message: "must not fire".into(),
            timeout_seconds: 5,
            description: None,
            persistent: true,
            priority: false,
            enabled: true,
            last_polled_at: None,
            consecutive_errors: 0,
            last_errors: vec![],
            last_errors_version: 1,
            credential_refs: vec![],
            last_poll_outcome: None,
            last_poll_output: None,
            last_poll_duration_ms: None,
            http_poll: None,
        };
        let integration = db::create_integration(
            &pool,
            "watcher",
            "watcher",
            "tick-delete-watcher",
            &serde_json::to_string(&watcher_config).expect("serialize watcher"),
            true,
            "self_only",
            "agent",
            &agent.id,
        )
        .await
        .expect("create due watcher");
        db::create_agent_integration(&pool, &agent.id, &integration.id)
            .await
            .expect("attach watcher");
        db::set_integration_next_fire_at(&pool, &integration.id, chrono::Utc::now().timestamp())
            .await
            .expect("make watcher due");

        let (barrier, spawned_rx, release_tx) = TickRegistrationBarrier::new();
        let runtime = WatcherRuntime::with_registration_barrier(barrier);
        let (events, mut events_rx) = broadcast::channel::<SystemEvent>(8);
        let mut config = Config::default();
        config.workspace.enabled = false;
        let config = Arc::new(config);
        let credential_key = Arc::new(CredentialKey::from_secret("tick-delete-test-key"));
        let sandbox = Arc::new(SandboxPolicy {
            enabled: false,
            allowed_roots: Vec::new(),
        });
        let interrupt_map = Arc::new(Mutex::new(HashMap::new()));
        let tiers = db::get_tier_settings(&pool, &config, &Vec::new(), &Default::default())
            .await
            .expect("load tiers");
        let merged_models = config.merged_models();
        let state = AppState {
            pool: pool.clone(),
            config: config.clone(),
            events: events.clone(),
            interrupt_map: interrupt_map.clone(),
            session_key: crate::config::derive_session_key("tick-delete-session-key"),
            credential_key: credential_key.clone(),
            mcp: McpSupervisor::new(pool.clone(), Default::default()),
            demos: Default::default(),
            watcher: runtime.clone(),
            dispatcher_control: Arc::new(Mutex::new(Default::default())),
            dispatcher_cap: Arc::new(std::sync::atomic::AtomicUsize::new(1)),
            provider_keys: Arc::new(std::sync::RwLock::new(
                crate::provider_keys::ProviderKeys::empty(),
            )),
            tiers: Arc::new(std::sync::RwLock::new(tiers)),
            models_overrides: Arc::new(std::sync::RwLock::new(
                crate::config::build_models_overrides(&merged_models),
            )),
            model_context: Arc::new(std::sync::RwLock::new(
                crate::config::ModelContextOverrides::new(),
            )),
            model_context_write: Arc::new(tokio::sync::Mutex::new(())),
            discovered_models: Arc::new(std::sync::RwLock::new(Vec::new())),
            github_reconcile: crate::github_reconcile::ReconcileCache::new(),
            github_pat_reconcile: crate::github_reconcile::PatReconcileCache::new(),
            user_store: crate::user_store_sync::UserStoreSync::disabled(),
            codex_login: crate::api::auth_codex::CodexLoginState::default(),
        };

        let tick = tokio::spawn({
            let runtime = runtime.clone();
            let pool = pool.clone();
            let events = events.clone();
            let config = config.clone();
            let sandbox = sandbox.clone();
            let credential_key = credential_key.clone();
            let interrupt_map = interrupt_map.clone();
            async move {
                runtime
                    .tick(
                        &pool,
                        &events,
                        &config,
                        &sandbox,
                        &credential_key,
                        &interrupt_map,
                    )
                    .await
            }
        });

        spawned_rx
            .await
            .expect("tick spawned task before registration");
        let response = test_delete_integration(
            State(state),
            Path((agent.id.clone(), integration.id.clone())),
            CurrentUser(user),
        )
        .await;
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        release_tx.send(()).expect("release registration barrier");

        assert_eq!(
            tick.await.expect("tick task join").expect("tick result"),
            0,
            "cancelled reservation must not count as a launched poll"
        );
        assert!(
            !marker.exists(),
            "deleted watcher must not start the poll command before cancellation"
        );
        assert!(
            db::get_integration(&pool, &integration.id)
                .await
                .expect("read deleted watcher")
                .is_none(),
            "REST cleanup must delete the due watcher row"
        );
        assert!(
            db::get_agent_inbox(&pool, &agent.id, true)
                .await
                .expect("read target inbox")
                .is_empty(),
            "deleted watcher must not leave a stale trigger"
        );
        assert!(
            lock_registry(&runtime.polls).slots.is_empty(),
            "cancelled tick must not leak a poll slot or abort handle"
        );
        assert!(
            matches!(
                events_rx.try_recv(),
                Ok(SystemEvent::IntegrationDeleted { .. })
            ),
            "REST deletion event must be the only observable event before the blocked poll can run"
        );
        assert!(
            events_rx.try_recv().is_err(),
            "blocked poll must not emit a fire event"
        );
    }

    #[test]
    fn cancel_unknown_id_is_noop() {
        let rt = WatcherRuntime::new();
        rt.cancel("does-not-exist");
        assert!(lock_registry(&rt.polls).slots.is_empty());
    }
}
