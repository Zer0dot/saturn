//! Watcher runtime: agent owns `poll_command`; Saturn owns scheduling, sandboxing,
//! and the fire-on-non-empty-stdout gate (no LLM cost on empty polls).
//!
//! `tick()` spawns a task per due watcher and returns; the poll registry skips an
//! id already in flight. Flow: `credentials` → `poll` → `outcome`.

pub(crate) mod communication;
mod credentials;
mod diag;
#[cfg(test)]
mod fixtures;
mod outcome;
mod poll;
mod realtime;

use crate::api::integrations::{derive_status, WatcherConfig};
use crate::config::Config;
use crate::credentials::CredentialKey;
use crate::db::{self, SqlitePool};
use crate::events::{self, IntegrationActor, SystemEvent};
use crate::tools::sandbox::SandboxPolicy;
use poll::PollContext;
use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex, MutexGuard};
use tokio::sync::broadcast;
use tokio::task::AbortHandle;
use tracing::{trace, warn};

// A no-fire poll can change the status too; TriggerFired is not sufficient.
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
            SystemEvent::integration_updated(
                row.id,
                &target.id,
                row.kind,
                ["status"],
                IntegrationActor::System,
            ),
        );
    }
}

/// Seeds `next_fire_at = now()` iff every `credential_refs` entry resolves to an
/// existing credential. Ok(false) when incomplete, already seeded, or not a watcher.
pub async fn seed_if_credentials_ready(
    pool: &SqlitePool,
    watcher_integration_id: &str,
) -> Result<bool, sqlx::Error> {
    let Some(integration) = db::get_integration(pool, watcher_integration_id).await? else {
        return Ok(false);
    };
    if integration.kind != "watcher" || integration.next_fire_at.is_some() {
        return Ok(false);
    }
    let Ok(cfg) = serde_json::from_value::<WatcherConfig>(integration.config) else {
        return Ok(false);
    };
    if !cfg.enabled || db::watcher_has_unaccepted_credentials(pool, watcher_integration_id).await? {
        return Ok(false);
    }
    let names: Vec<&str> = cfg
        .credential_refs
        .iter()
        .map(|cref| cref.source_credential_name.as_str())
        .collect();
    let found = db::get_encrypted_credentials_by_names(pool, &names).await?;
    if names.iter().any(|name| !found.contains_key(*name)) {
        return Ok(false);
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
    sqlx::query_scalar::<_, String>(
        "SELECT DISTINCT i.id FROM integrations i, json_each(i.config, '$.credential_refs') je \
         WHERE i.kind = 'watcher' \
           AND i.next_fire_at IS NULL \
           AND json_extract(je.value, '$.source_credential_name') LIKE ?",
    )
    .bind(format!("mcp:{mcp_integration_id}:%"))
    .fetch_all(pool)
    .await
}

/// One slot per in-flight watcher id. A slot's generation keeps a cancelled
/// task's late cleanup from removing a same-id replacement.
#[derive(Default)]
struct PollRegistry {
    next_generation: u64,
    slots: HashMap<String, (u64, AbortHandle)>,
}

type SharedPollRegistry = Arc<Mutex<PollRegistry>>;

fn lock_registry(registry: &SharedPollRegistry) -> MutexGuard<'_, PollRegistry> {
    registry
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// RAII guard releasing only its own generation's slot.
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
            .is_some_and(|(generation, _)| *generation == self.generation)
        {
            registry.slots.remove(&self.id);
        }
    }
}

/// Public-facing watcher-loop state; cheap to clone (all fields are shared).
#[derive(Clone)]
pub struct WatcherRuntime {
    polls: SharedPollRegistry,
    github_token_cache: crate::github_app::GithubTokenCache,
}

impl WatcherRuntime {
    pub fn new() -> Self {
        Self {
            polls: Arc::default(),
            github_token_cache: crate::github_app::GithubTokenCache::new(),
        }
    }

    /// Aborts the in-flight poll for `integration_id` (idempotent no-op if none).
    /// Callers commit their delete or disable first, so a later launch sees it.
    pub fn cancel(&self, integration_id: &str) {
        let slot = lock_registry(&self.polls).slots.remove(integration_id);
        if let Some((_, handle)) = slot {
            handle.abort();
        }
    }

    /// Spawns `task` unless `id` is already in flight. The lock spans spawn and
    /// insert, so `cancel` can never miss a task that has started.
    fn launch(&self, id: &str, task: impl Future<Output = ()> + Send + 'static) -> bool {
        let mut registry = lock_registry(&self.polls);
        if registry.slots.contains_key(id) {
            trace!(integration_id = %id, "watcher tick: skip — previous poll still in flight");
            return false;
        }
        registry.next_generation = registry.next_generation.wrapping_add(1);
        let generation = registry.next_generation;
        let guard_registry = self.polls.clone();
        let guard_id = id.to_owned();
        let handle = tokio::spawn(async move {
            let _guard = InFlightGuard {
                registry: guard_registry,
                id: guard_id,
                generation,
            };
            task.await;
        })
        .abort_handle();
        registry.slots.insert(id.to_owned(), (generation, handle));
        true
    }

    /// Runs one tick: spawns a poll task per due watcher, returns the count spawned.
    pub async fn tick(
        &self,
        pool: &SqlitePool,
        events: &broadcast::Sender<SystemEvent>,
        config: &Arc<Config>,
        sandbox: &Arc<SandboxPolicy>,
        credential_key: &Arc<CredentialKey>,
        interrupt_map: &crate::InterruptMap,
    ) -> Result<usize, sqlx::Error> {
        let due = db::list_due_watchers(pool, chrono::Utc::now().timestamp()).await?;
        if due.is_empty() {
            return Ok(0);
        }
        let ctx = PollContext {
            pool: pool.clone(),
            events: events.clone(),
            config: config.clone(),
            sandbox: sandbox.clone(),
            credential_key: credential_key.clone(),
            github_token_cache: self.github_token_cache.clone(),
            interrupt_map: interrupt_map.clone(),
        };
        let mut spawned = 0;
        for watcher in due {
            if self.launch(&watcher.id, run_due(ctx.clone(), watcher.id.clone())) {
                spawned += 1;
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

/// Polls the current row: a delete, disable or finished poll that committed
/// after the due scan but before registration must not run a stale poll.
async fn run_due(ctx: PollContext, id: String) {
    let watcher = match db::get_integration(&ctx.pool, &id).await {
        Ok(Some(watcher))
            if watcher.config["enabled"] != false
                && watcher
                    .next_fire_at
                    .is_some_and(|at| at <= chrono::Utc::now().timestamp()) =>
        {
            watcher
        }
        Ok(_) => return,
        Err(error) => {
            warn!(integration_id = %id, %error, "watcher: re-read before poll failed");
            return;
        }
    };
    let prior_status = derive_status(&watcher.kind, &watcher.config);
    poll::run_watcher_poll(&ctx, watcher).await;
    emit_watcher_status_change(&ctx.pool, &ctx.events, &id, &prior_status).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::auth::CurrentUser;
    use crate::api::integrations::test_delete_integration;
    use crate::api::AppState;
    use axum::extract::{Path, State};
    use axum::http::StatusCode;
    use std::time::Duration;
    use tokio::sync::oneshot;

    const WAIT: Duration = Duration::from_secs(5);

    fn slots(rt: &WatcherRuntime) -> usize {
        lock_registry(&rt.polls).slots.len()
    }

    async fn drained(rt: &WatcherRuntime) {
        tokio::time::timeout(WAIT, async {
            while slots(rt) != 0 {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("a finished or aborted poll leaked its registry slot");
    }

    async fn aborted(dropped: oneshot::Receiver<()>) {
        let result = tokio::time::timeout(WAIT, dropped).await;
        assert!(
            result
                .expect("cancel left a registered poll running")
                .is_err(),
            "the poll future was dropped"
        );
    }

    fn pending_poll() -> (impl Future<Output = ()> + Send, oneshot::Receiver<()>) {
        let (alive, dropped) = oneshot::channel::<()>();
        let task = async move {
            let _alive = alive;
            std::future::pending::<()>().await;
        };
        (task, dropped)
    }

    #[tokio::test]
    async fn in_flight_id_is_skipped_and_cancel_aborts_it() {
        let rt = WatcherRuntime::new();
        let (task, dropped) = pending_poll();
        assert!(rt.launch("w1", task));
        tokio::task::yield_now().await;
        assert!(
            !rt.launch("w1", async {}),
            "an in-flight id is never double-polled"
        );
        rt.cancel("w1");
        aborted(dropped).await;
        assert_eq!(slots(&rt), 0);
        rt.cancel("does-not-exist");
        assert_eq!(slots(&rt), 0);
    }

    #[tokio::test]
    async fn old_generation_cleanup_keeps_replacement_handle_cancellable() {
        let rt = WatcherRuntime::new();
        assert!(rt.launch("w1", async {}));
        let old_generation = lock_registry(&rt.polls).slots["w1"].0;
        let old_guard = InFlightGuard {
            registry: rt.polls.clone(),
            id: "w1".into(),
            generation: old_generation,
        };
        rt.cancel("w1");
        let (task, dropped) = pending_poll();
        assert!(rt.launch("w1", task));
        drop(old_guard);
        assert_eq!(slots(&rt), 1, "stale cleanup must not drop the replacement");
        rt.cancel("w1");
        aborted(dropped).await;
        assert_eq!(slots(&rt), 0);
    }

    /// Launching from a blocking thread lets a worker run the poll while
    /// `launch` is still inserting its slot.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn poll_finishing_while_launch_inserts_releases_its_slot() {
        let rt = WatcherRuntime::new();
        for _ in 0..100 {
            let launcher = rt.clone();
            let launched = tokio::task::spawn_blocking(move || launcher.launch("w1", async {}));
            assert!(launched.await.unwrap());
            drained(&rt).await;
        }
    }

    /// The poll cancels its own id the moment it runs, usually while `launch`
    /// is still inserting the slot; a missed cancel leaves it pending forever.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancel_never_misses_a_poll_that_has_started() {
        let rt = WatcherRuntime::new();
        for _ in 0..500 {
            let (pending, dropped) = pending_poll();
            let (launcher, canceller) = (rt.clone(), rt.clone());
            let task = async move {
                canceller.cancel("w1");
                pending.await;
            };
            let launched = tokio::task::spawn_blocking(move || launcher.launch("w1", task));
            assert!(launched.await.unwrap());
            aborted(dropped).await;
            assert_eq!(slots(&rt), 0);
        }
    }

    async fn app_state(pool: &SqlitePool, runtime: &WatcherRuntime) -> AppState {
        let mut config = Config::default();
        config.workspace.enabled = false;
        let config = Arc::new(config);
        let tiers = db::get_tier_settings(pool, &config, &Vec::new(), &Default::default())
            .await
            .unwrap();
        let merged_models = config.merged_models();
        AppState {
            pool: pool.clone(),
            events: broadcast::channel(64).0,
            interrupt_map: Default::default(),
            session_key: crate::config::derive_session_key("tick-delete-session-key"),
            credential_key: Arc::new(CredentialKey::from_secret("tick-delete-test-key")),
            mcp: crate::mcp::McpSupervisor::new(pool.clone(), Default::default()),
            demos: Default::default(),
            watcher: runtime.clone(),
            dispatcher_control: Default::default(),
            dispatcher_cap: Arc::new(1.into()),
            provider_keys: Arc::new(crate::provider_keys::ProviderKeys::empty().into()),
            tiers: Arc::new(tiers.into()),
            models_overrides: Arc::new(
                crate::config::build_models_overrides(&merged_models).into(),
            ),
            model_context: Default::default(),
            model_context_write: Default::default(),
            discovered_models: Default::default(),
            github_reconcile: crate::github_reconcile::ReconcileCache::new(),
            github_pat_reconcile: crate::github_reconcile::PatReconcileCache::new(),
            user_store: crate::user_store_sync::UserStoreSync::disabled(),
            codex_login: Default::default(),
            config,
        }
    }

    async fn tick(state: &AppState) -> usize {
        let sandbox = Arc::new(SandboxPolicy {
            enabled: false,
            allowed_roots: Vec::new(),
        });
        state
            .watcher
            .tick(
                &state.pool,
                &state.events,
                &state.config,
                &sandbox,
                &state.credential_key,
                &state.interrupt_map,
            )
            .await
            .unwrap()
    }

    async fn due_watcher(pool: &SqlitePool, agent: &db::Agent, command: &str) -> db::Integration {
        let config = serde_json::json!({
            "poll_command": command,
            "interval_seconds": 30,
            "on_fire_message": "fired {stdout}",
            "timeout_seconds": 5,
            "persistent": true,
        });
        let watcher = fixtures::attached_watcher(pool, &agent.id, &agent.id, &config).await;
        db::set_integration_next_fire_at(pool, &watcher.id, chrono::Utc::now().timestamp())
            .await
            .unwrap();
        watcher
    }

    #[tokio::test]
    async fn tick_polls_the_row_as_it_is_when_the_poll_starts() {
        for (change, statement) in [
            ("unchanged", None),
            (
                "disabled",
                Some(
                    "UPDATE integrations SET config = json_set(config, '$.enabled', json('false'))",
                ),
            ),
            (
                "rescheduled",
                Some("UPDATE integrations SET next_fire_at = next_fire_at + 3600"),
            ),
        ] {
            let pool = crate::test_support::pool().await;
            let agent = crate::test_support::agent(&pool, "tick-target").await;
            let marker_dir = tempfile::tempdir().unwrap();
            let marker = marker_dir.path().join("poll-started");
            let command = format!("printf polled > {}", marker.display());
            due_watcher(&pool, &agent, &command).await;
            let state = app_state(&pool, &WatcherRuntime::new()).await;
            let mut events = state.events.subscribe();

            assert_eq!(tick(&state).await, 1, "{change}");
            // The pool's only connection is held, so the spawned poll's re-read
            // queues behind this change.
            let mut conn = pool.acquire().await.unwrap();
            if let Some(sql) = statement {
                sqlx::query(sql).execute(&mut *conn).await.unwrap();
            }
            drop(conn);
            drained(&state.watcher).await;

            assert_eq!(marker.exists(), statement.is_none(), "{change}");
            let inbox = db::get_agent_inbox(&pool, &agent.id, true).await.unwrap();
            assert!(inbox.is_empty(), "{change}: no trigger");
            if statement.is_some() {
                assert!(events.try_recv().is_err(), "{change}: no event");
            }
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn delete_or_disable_racing_a_tick_stops_the_poll() {
        let (dir, pool) = fixtures::file_pool().await;
        let agent = crate::test_support::agent(&pool, "race-target").await;
        let user = db::create_user(&pool, "race-user").await.unwrap();
        let state = app_state(&pool, &WatcherRuntime::new()).await;
        let disable = serde_json::Map::from_iter([("enabled".into(), serde_json::json!(false))]);
        for round in 0..40 {
            let marker = dir.path().join(format!("fired-{round}"));
            // Outlasts the change, so only a missed abort or a stale row fires.
            let command = format!("sleep 1; printf fired | tee {}", marker.display());
            let watcher = due_watcher(&pool, &agent, &command).await;
            let mut events = state.events.subscribe();
            let ticking = tokio::spawn({
                let state = state.clone();
                async move { tick(&state).await }
            });
            // Later rounds hit a poll that is already running.
            tokio::time::sleep(Duration::from_millis(round / 4)).await;
            let delete = round % 2 == 0;
            if delete {
                let response = test_delete_integration(
                    State(state.clone()),
                    Path((agent.id.clone(), watcher.id.clone())),
                    CurrentUser(user.clone()),
                )
                .await;
                assert_eq!(response.status(), StatusCode::NO_CONTENT);
            } else {
                db::patch_watcher_metadata(&pool, &watcher.id, None, &disable)
                    .await
                    .unwrap()
                    .unwrap();
                state.watcher.cancel(&watcher.id);
            }
            assert!(ticking.await.unwrap() <= 1);
            drained(&state.watcher).await;

            assert!(!marker.exists(), "round {round}: the poll ran on");
            let inbox = db::get_agent_inbox(&pool, &agent.id, true).await.unwrap();
            assert!(inbox.is_empty(), "round {round}: no stale trigger");
            let seen: Vec<_> = std::iter::from_fn(|| events.try_recv().ok()).collect();
            let row = db::get_integration(&pool, &watcher.id).await.unwrap();
            if delete {
                assert!(
                    matches!(seen.as_slice(), [SystemEvent::IntegrationDeleted { .. }]),
                    "round {round}: {seen:?}"
                );
                assert!(row.is_none(), "round {round}: deleted row stays gone");
            } else {
                assert!(seen.is_empty(), "round {round}: {seen:?}");
                assert_eq!(row.unwrap().config["enabled"], false, "round {round}");
            }
        }
    }
}
