//! Dispatcher loop, per tick: fire due schedules, spawn watcher polls,
//! auto-terminate idle agents, dissolve idle workstreams, ping unfulfilled
//! callbacks, then dispatch ready agents up to max_concurrent (fire-and-
//! forget; user-sent priority messages dispatch past the cap).

pub mod ping;

use crate::config::{Config, ResolvedTiers};
#[cfg(test)]
use crate::db::AgentStatus;
#[cfg(test)]
use crate::db::ReadyAgent;
use crate::db::{self, Agent, SqlitePool};
use crate::events::{self, SystemEvent};
use crate::executor::ExecutorContext;
use crate::tools::protected::ProtectedPaths;
use crate::tools::sandbox::SandboxPolicy;
use crate::InterruptMap;
use genai::Client;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::broadcast;
use tokio::time::sleep;
use tracing::{debug, info, warn};

/// Marks a halt that only history truncation can clear. `/retry` matches on
/// it to decide whether truncating is warranted, so the two must move together.
pub const COMPACTION_HALT_MESSAGE: &str = "history compaction failed and cannot self-recover";

/// Returns `Some(user-visible message)` when the error should halt the agent
/// into `Errored` (provider, attachment, refusal, truncation, or terminal
/// compaction failures); `None` = mark idle.
pub fn halt_message_for_error(err: &crate::executor::ExecutorError) -> Option<String> {
    match err {
        crate::executor::ExecutorError::Ingress(error)
        | crate::executor::ExecutorError::Compaction(crate::context::CompactionError::Ingress(error)) => Some(format!("Context ingress: {error}. Resolve the reported context or artifact-storage problem, then retry; the queued message and history are retained.")),
        crate::executor::ExecutorError::Llm(llm_err) => Some(crate::executor::llm_retry::error_detail(llm_err)),
        crate::executor::ExecutorError::Database(_) => Some(
            "Turn storage operation failed. Safe reads exhausted automatic retries or a write outcome is uncertain; inspect storage before retrying. Unfinished queued messages are retained.".to_string()
        ),
        crate::executor::ExecutorError::MissingProviderKey { adapter } => Some(format!(
            "no provider key set for '{}' — visit /settings/provider-keys",
            adapter
        )),
        err @ crate::executor::ExecutorError::ClaudeSubscriptionUnavailable
        | err @ crate::executor::ExecutorError::Refusal { .. }
        | err @ crate::executor::ExecutorError::StreamTruncated { .. }
        | err @ crate::executor::ExecutorError::Attachment(_) => Some(err.to_string()),
        // Raised only for failures that repeat identically; idling would
        // re-list the agent and re-run the doomed compaction every poll.
        crate::executor::ExecutorError::Compaction(
            e @ crate::context::CompactionError::HistoryRaceExhausted { .. },
        ) => Some(format!(
            "history compaction could not stabilize; retry after concurrent edits settle: {e}"
        )),
        // Provider/auth/refusal and source/storage failures do not establish
        // that history must be discarded. The retry API keys destructive repair on the
        // compaction marker, so preserve the queue/source and retry normally.
        crate::executor::ExecutorError::Compaction(
            e @ (crate::context::CompactionError::Llm(_)
            | crate::context::CompactionError::Refusal { .. }
            | crate::context::CompactionError::Database(_)
            | crate::context::CompactionError::AgentMissing
            | crate::context::CompactionError::HistoryChanged { .. }),
        ) => Some(format!("History summary could not complete: {e}; the queued message and history are retained. Resolve the reported provider or storage issue, then retry.")),
        crate::executor::ExecutorError::Compaction(e) => {
            Some(format!("{COMPACTION_HALT_MESSAGE}: {e}"))
        }
        _ => None,
    }
}

/// Resolve a stored per-agent model alias to a genai-routable string;
/// `None`/`""` fall back to the tier default, else `Config::resolve_model`.
pub fn resolve_agent_model(stored: Option<&str>, config: &Config, tier_default: &str) -> String {
    match stored {
        Some(alias) if !alias.is_empty() => config.resolve_model(alias),
        _ => tier_default.to_string(),
    }
}

/// Resolve an agent's persisted binding against the live tier snapshot.
/// Tier identity is explicit; legacy model strings remain concrete/operator pins.
pub fn resolve_agent_model_binding(
    stored: Option<&str>,
    model_tier: Option<&str>,
    config: &Config,
    tiers: &ResolvedTiers,
) -> String {
    match model_tier {
        Some("cheap") => tiers.cheap.clone(),
        Some("normal") => tiers.normal.clone(),
        Some("powerful") => tiers.powerful.clone(),
        _ => resolve_agent_model(stored, config, &tiers.default_model),
    }
}

/// Effective per-turn context config for the agent's *resolved* model, per
/// field: override (exact key, else the other spelling) > API-key discovery
/// > managed catalog > built-in family default > global `[context]`.
pub fn resolve_agent_context_config(
    resolved_model: &str,
    overrides: &crate::config::ModelContextOverrides,
    discovered: &crate::model_discovery::DiscoveredModels,
    models: &crate::config::ModelOverridesMap,
    global: &crate::config::ContextConfig,
) -> crate::config::ContextConfig {
    let seeded = crate::model_discovery::seeded_context_window(discovered, models, resolved_model);
    crate::config::effective_context_config(
        resolved_model,
        global,
        crate::config::context_override_for(overrides, resolved_model).as_ref(),
        seeded,
    )
}

/// A judge's window: an override, a reported window, or the family default
/// for a model Anthropic or a Claude login serves; `None` when unknown.
pub fn known_context_window(
    resolved_model: &str,
    overrides: &crate::config::ModelContextOverrides,
    discovered: &crate::model_discovery::DiscoveredModels,
    models: &crate::config::ModelOverridesMap,
) -> Option<usize> {
    let anthropic = || {
        let entry = crate::config::both_spellings(models, resolved_model).0;
        let custom = entry.is_some_and(|e| e.endpoint.is_some());
        let routed = matches!(
            genai::adapter::AdapterKind::from_model(resolved_model),
            Ok(genai::adapter::AdapterKind::Anthropic)
        );
        routed && !custom
    };
    crate::config::context_override_for(overrides, resolved_model)
        .and_then(|o| o.max_tokens)
        .or_else(|| {
            crate::model_discovery::reported_context_window(discovered, models, resolved_model)
        })
        .or_else(|| {
            anthropic()
                .then(|| crate::config::builtin_context_window(resolved_model))
                .flatten()
        })
}

/// Per-agent reasoning-effort override wins (incl. explicit `"off"`);
/// otherwise [`ResolvedTiers::effort_for_model`]: default tier's effort for an
/// unpinned agent, the tier's effort for a tier model, else the model's
/// middle level. `""` = unset.
pub fn resolve_agent_reasoning_effort(
    stored: Option<&str>,
    agent_model: Option<&str>,
    resolved_model: &str,
    tiers: &ResolvedTiers,
    discovered: &crate::model_discovery::DiscoveredModels,
) -> String {
    match stored {
        Some(e) if !e.is_empty() => e.to_string(),
        _ => tiers.effort_for_model(agent_model, resolved_model, discovered),
    }
}

/// Explicit tier effort is independent of direct-model aliases and model equality.
pub fn resolve_agent_binding_reasoning_effort(
    stored: Option<&str>,
    model: Option<&str>,
    model_tier: Option<&str>,
    resolved_model: &str,
    tiers: &ResolvedTiers,
    discovered: &crate::model_discovery::DiscoveredModels,
) -> String {
    if stored.is_none_or(str::is_empty) {
        if let Some(effort) = model_tier.and_then(|tier| tiers.efforts.get(tier)) {
            return effort.clone().unwrap_or_default();
        }
    }
    resolve_agent_reasoning_effort(stored, model, resolved_model, tiers, discovered)
}

/// Absolute uploads dir for the system prompt's FILES block; falls back to
/// the configured value (with a WARN) if canonicalization fails.
pub fn canonicalize_uploads_dir(configured: &str) -> String {
    match std::fs::canonicalize(configured) {
        Ok(p) => p.display().to_string(),
        Err(e) => {
            warn!(
                dir = %configured,
                error = %e,
                "uploads dir not canonicalizable; system prompt will reference path as configured"
            );
            configured.to_string()
        }
    }
}

/// Halt an agent into Errored and emit the status-changed + errored SSE
/// events. Returns false only when the DB update itself failed.
pub async fn halt_agent_on_llm_error(
    pool: &SqlitePool,
    events_tx: &broadcast::Sender<SystemEvent>,
    agent_id: &str,
    llm_error_display: &str,
) -> bool {
    let msg = format!("LLM error: {}", llm_error_display);
    warn!(agent_id = %agent_id, error = %msg, "Halting agent into Errored state");
    match db::set_agent_errored(pool, agent_id, &msg).await {
        Ok(true) => {
            events::emit(
                events_tx,
                SystemEvent::AgentStatusChanged {
                    id: agent_id.to_string(),
                    status: "errored".to_string(),
                },
            );
            events::emit(
                events_tx,
                SystemEvent::AgentErrored {
                    id: agent_id.to_string(),
                    error_message: msg,
                },
            );
            true
        }
        Ok(false) => true,
        Err(db_err) => {
            warn!(agent_id = %agent_id, error = %db_err, "Failed to persist errored state");
            false
        }
    }
}

fn terminal_notice_detail(err: &crate::executor::ExecutorError) -> Option<String> {
    match err {
        crate::executor::ExecutorError::Llm(err) => {
            Some(crate::executor::llm_retry::error_detail(err))
        }
        crate::executor::ExecutorError::StreamTruncated { .. } => {
            Some("stream ended without a completion event".to_string())
        }
        _ => None,
    }
}

/// Serialize terminal notices and status writes against reconnect-time model
/// mutation. `None` means the old outcome became stale; `Some` carries whether
/// the terminal status write succeeded.
#[allow(clippy::too_many_arguments)]
pub async fn finalize_terminal_outcome_with_binding(
    pool: &SqlitePool,
    events_tx: &broadcast::Sender<SystemEvent>,
    workspace: &crate::config::WorkspaceConfig,
    interrupt_map: &crate::InterruptMap,
    agent_id: &str,
    dispatched_model: Option<&str>,
    dispatched_model_tier: Option<&str>,
    is_fork: bool,
    err: &crate::executor::ExecutorError,
) -> Option<bool> {
    let message = halt_message_for_error(err)?;
    let _finalization = crate::interrupt::lock_finalization(interrupt_map, agent_id).await;
    let model_changed = db::get_agent(pool, agent_id)
        .await
        .ok()
        .flatten()
        .is_some_and(|current| {
            current.model.as_deref() != dispatched_model
                || current.model_tier.as_deref() != dispatched_model_tier
        });
    if model_changed {
        info!(
            agent_id,
            "Ignoring stale terminal outcome after model change"
        );
        return None;
    }
    if let Some(detail) = terminal_notice_detail(err) {
        crate::executor::llm_retry::note_api_error(pool, events_tx, agent_id, &detail, false).await;
    }
    let halted = if is_fork {
        halt_fork_on_llm_error(
            pool,
            events_tx,
            workspace,
            interrupt_map,
            agent_id,
            &message,
        )
        .await
    } else {
        halt_agent_on_llm_error(pool, events_tx, agent_id, &message).await
    };
    Some(halted)
}

/// LLM-error halt for an ephemeral fork. Forks are never redispatched or
/// retried, so parking one in Errored leaks it as an unreapable ghost:
/// persist the error, then terminate — failing the spawn callback so the
/// asker unblocks instead of waiting forever.
pub async fn halt_fork_on_llm_error(
    pool: &SqlitePool,
    events_tx: &broadcast::Sender<SystemEvent>,
    workspace: &crate::config::WorkspaceConfig,
    interrupt_map: &crate::InterruptMap,
    agent_id: &str,
    llm_error_display: &str,
) -> bool {
    // Errored halt first: error_message survives on the soft-deleted row.
    let halted = halt_agent_on_llm_error(pool, events_tx, agent_id, llm_error_display).await;
    match crate::lifecycle::terminate(
        pool,
        events_tx,
        workspace,
        interrupt_map,
        agent_id,
        "ephemeral_llm_error",
    )
    .await
    {
        Ok(_) => true,
        Err(e) => {
            warn!(agent_id = %agent_id, error = %e, "Failed to terminate errored fork");
            halted
        }
    }
}

/// All process-wide handles the dispatcher needs.
pub struct DispatcherDeps {
    pub pool: SqlitePool,
    pub config: Arc<Config>,
    pub events: broadcast::Sender<SystemEvent>,
    pub sandbox: Arc<SandboxPolicy>,
    pub protected_paths: Arc<ProtectedPaths>,
    pub client: Client,
    pub interrupt_map: InterruptMap,
    /// DB-overlaid tiers; settings writes propagate live, snapshot per dispatch.
    pub resolved_tiers: Arc<std::sync::RwLock<ResolvedTiers>>,
    pub credential_key: Arc<crate::credentials::CredentialKey>,
    pub mcp: crate::mcp::McpSupervisor,
    pub demos: crate::api::demos::DemoRegistry,
    /// Watcher runtime — owns the in-flight set, spawns per-watcher poll tasks.
    pub watcher: crate::watcher::WatcherRuntime,
    /// Shared pause flag; when set the loop skips every per-tick step.
    pub dispatcher_control: Arc<std::sync::Mutex<crate::api::DispatcherControl>>,
    /// Live concurrency cap; settings writes (and the boot flag) land here.
    pub dispatcher_cap: Arc<std::sync::atomic::AtomicUsize>,
    /// Shared BYOK provider keys, threaded into each turn's `ExecutorContext`.
    pub provider_keys: Arc<std::sync::RwLock<crate::provider_keys::ProviderKeys>>,
    /// `[models.X]` override map, shared with the resolver so the pre-LLM
    /// BYOK gate sees custom `api_key_env` models and doesn't false-halt them.
    pub models_overrides: Arc<std::sync::RwLock<crate::config::ModelOverridesMap>>,
    /// Per-model context overrides; settings writes propagate live, read per dispatch.
    pub model_context: Arc<std::sync::RwLock<crate::config::ModelContextOverrides>>,
    /// Discovered Anthropic models; refreshes propagate live, read per dispatch.
    pub discovered_models: Arc<std::sync::RwLock<crate::model_discovery::DiscoveredModels>>,
    /// Reloads `provider_keys`/`models_overrides` when another canvas runtime
    /// wrote the shared user store; checked every tick, before any dispatch.
    pub user_store: crate::user_store_sync::UserStoreSync,
}

/// Dispatch slots this tick. Parked sync-`use_skill` callers are excluded
/// from the executing count — counting them would starve the forks that
/// resolve them (deadlock). Forks still count, preserving backpressure.
pub fn available_dispatch_slots(max_concurrent: usize, executing: usize, parked: usize) -> usize {
    max_concurrent.saturating_sub(executing.saturating_sub(parked))
}

/// This tick's dispatch batch. User-sent priority dispatches unconditionally
/// (a human is waiting; a saturated cap must not read as a dead send); the
/// rest fill `available_slots` in ready order (urgent-first from the query).
/// Over-cap dispatches self-heal: slot math saturates to zero on later ticks.
pub fn select_dispatch_batch<T>(
    ready: Vec<T>,
    available_slots: usize,
    user_priority: impl Fn(&T) -> bool,
) -> Vec<T> {
    // User-priority bypasses the cap; machine-urgent only pre-sorts, awaits a slot.
    let (bypass, capped): (Vec<_>, Vec<_>) = ready.into_iter().partition(user_priority);
    bypass
        .into_iter()
        .chain(capped.into_iter().take(available_slots))
        .collect()
}

/// Shared handles snapshotted once per `run_dispatcher`; the single source
/// for every per-turn `ExecutorContext`.
struct TurnDeps {
    pool: SqlitePool,
    config: Arc<Config>,
    events: broadcast::Sender<SystemEvent>,
    protected_paths: Arc<ProtectedPaths>,
    client: Client,
    interrupt_map: InterruptMap,
    credential_key: Arc<crate::credentials::CredentialKey>,
    mcp: crate::mcp::McpSupervisor,
    demos: crate::api::demos::DemoRegistry,
    watcher: crate::watcher::WatcherRuntime,
    provider_keys: Arc<std::sync::RwLock<crate::provider_keys::ProviderKeys>>,
    models_overrides: Arc<std::sync::RwLock<crate::config::ModelOverridesMap>>,
    model_context: Arc<std::sync::RwLock<crate::config::ModelContextOverrides>>,
    discovered_models: Arc<std::sync::RwLock<crate::model_discovery::DiscoveredModels>>,
    scout_tracker: crate::skills::scout::ScoutTracker,
    skills_prompt_cache: crate::skills::prompt_cache::SkillsPromptCache,
    sync_parked: crate::skills::sync_wait::SyncParked,
    github_token_cache: crate::github_app::GithubTokenCache,
}

/// Builds the per-turn `ExecutorContext`. `context_config` is read from the
/// live per-model overrides against the agent's *resolved* model, so a
/// settings write is honored on the very next dispatched turn.
fn build_turn_context(
    turn: &TurnDeps,
    agent: &Agent,
    tiers_snapshot: ResolvedTiers,
    agent_sandbox: Arc<SandboxPolicy>,
    workspace_dir: Option<PathBuf>,
    shared_dir: Option<PathBuf>,
) -> ExecutorContext {
    // Stored model is alias-shaped; resolve so genai gets a namespaced
    // adapter::model and the pre-LLM key gate can extract the adapter.
    let agent_model = resolve_agent_model_binding(
        agent.model.as_deref(),
        agent.model_tier.as_deref(),
        &turn.config,
        &tiers_snapshot,
    );
    // Per-agent override wins; genai no-ops for models that can't reason.
    let agent_reasoning_effort = {
        let discovered = turn
            .discovered_models
            .read()
            .unwrap_or_else(|p| p.into_inner());
        resolve_agent_binding_reasoning_effort(
            agent.reasoning_effort.as_deref(),
            agent.model.as_deref(),
            agent.model_tier.as_deref(),
            &agent_model,
            &tiers_snapshot,
            &discovered,
        )
    };
    let (agent_context_config, agent_max_output_tokens, agent_output_override) = {
        let overrides = turn
            .model_context
            .read()
            .expect("model_context RwLock poisoned");
        let discovered = turn
            .discovered_models
            .read()
            .unwrap_or_else(|p| p.into_inner());
        let models = turn
            .models_overrides
            .read()
            .unwrap_or_else(|p| p.into_inner());
        // Reported limits first (authoritative, may know a newer model), then
        // the registry so the reservation doesn't depend on a network fetch.
        let cap =
            crate::model_discovery::seeded_max_output_tokens(&discovered, &models, &agent_model);
        (
            resolve_agent_context_config(
                &agent_model,
                &overrides,
                &discovered,
                &models,
                &turn.config.context,
            ),
            cap,
            crate::config::context_override_for(&overrides, &agent_model)
                .and_then(|o| o.max_output_tokens),
        )
    };
    let token_ratio = crate::context::calibration::TokenRatio::for_agent(
        crate::context::calibration::reading_agent(agent),
        &agent_model,
    );
    ExecutorContext {
        pool: turn.pool.clone(),
        model: Arc::new(agent_model),
        reasoning_effort: Arc::new(agent_reasoning_effort),
        tools_config: turn.config.tools.clone(),
        workspace_config: turn.config.workspace.clone(),
        limits_config: turn.config.limits.clone(),
        skills_config: turn.config.skills.clone(),
        mcp_config: turn.config.mcp.clone(),
        api_config: turn.config.api.clone(),
        context_config: agent_context_config,
        max_output_tokens: agent_max_output_tokens,
        max_output_override: agent_output_override,
        uploads_dir: canonicalize_uploads_dir(&turn.config.uploads.dir),
        events: turn.events.clone(),
        sandbox: agent_sandbox,
        protected_paths: turn.protected_paths.clone(),
        client: turn.client.clone(),
        resolved_tiers: Arc::new(tiers_snapshot),
        workspace_dir,
        shared_dir,
        credential_key: turn.credential_key.clone(),
        mcp: turn.mcp.clone(),
        demos: turn.demos.clone(),
        interrupt_map: turn.interrupt_map.clone(),
        provider_keys: turn.provider_keys.clone(),
        models_overrides: turn.models_overrides.clone(),
        model_context: turn.model_context.clone(),
        discovered_models: turn.discovered_models.clone(),
        scout_tracker: turn.scout_tracker.clone(),
        skills_prompt_cache: turn.skills_prompt_cache.clone(),
        sync_parked: turn.sync_parked.clone(),
        watcher_runtime: turn.watcher.clone(),
        github_config: turn.config.github.clone(),
        github_token_cache: turn.github_token_cache.clone(),
        token_ratio,
        selfhost_native: turn.config.selfhost.native,
        config: turn.config.clone(),
    }
}

/// Reserve controls before the idle/batch acceptance transaction.
pub async fn claim_dispatch_turn(
    pool: &SqlitePool,
    interrupt_map: &crate::InterruptMap,
    agent_id: &str,
) -> Result<
    Option<(
        db::DispatchClaim,
        tokio::sync::watch::Receiver<Option<crate::interrupt::InterruptCause>>,
    )>,
    sqlx::Error,
> {
    let (sender, receiver) = tokio::sync::watch::channel(None);
    if !crate::interrupt::install_turn_channel(interrupt_map, agent_id, sender.clone()) {
        return Ok(None);
    }
    match db::claim_idle_agent_messages(pool, agent_id, ping::build_ping_payload).await {
        Ok(Some(claim)) => Ok(Some((claim, receiver))),
        result => {
            crate::interrupt::remove_turn_channel(interrupt_map, agent_id, &sender);
            result.map(|_| None)
        }
    }
}

const PROCESS_SWEEP_INTERVAL: Duration = Duration::from_secs(30);

fn spawn_idle_expiry_worker(
    pool: SqlitePool,
    events: broadcast::Sender<SystemEvent>,
    workspace: crate::config::WorkspaceConfig,
    interrupt_map: InterruptMap,
    idle_timeout_secs: u64,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        match db::list_agents_for_termination(&pool, idle_timeout_secs).await {
            Ok(agents) if !agents.is_empty() => {
                for agent in agents {
                    info!(
                        "Auto-terminating idle agent: {} ({})",
                        agent.title, agent.id
                    );
                    match crate::lifecycle::terminate_if_expired(
                        &pool,
                        &events,
                        &workspace,
                        &interrupt_map,
                        &agent.id,
                        idle_timeout_secs,
                    )
                    .await
                    {
                        Ok(outcome) if outcome.transitioned => {}
                        Ok(_) => debug!(
                            "Agent {} no longer idle at auto-termination time, skipping",
                            agent.id
                        ),
                        Err(e) => warn!("Failed to terminate {}: {}", agent.id, e),
                    }
                }
            }
            Err(e) => warn!("Error finding agents for termination: {}", e),
            _ => {}
        }
    })
}

/// Main dispatcher loop. Runs forever until the process is killed.
pub async fn run_dispatcher(deps: DispatcherDeps) {
    let DispatcherDeps {
        pool,
        config,
        events,
        sandbox,
        protected_paths,
        client,
        interrupt_map,
        resolved_tiers,
        credential_key,
        mcp,
        demos,
        watcher,
        dispatcher_control,
        dispatcher_cap,
        provider_keys,
        models_overrides,
        model_context,
        discovered_models,
        user_store,
    } = deps;
    crate::approval::set_launch_judges(crate::executor::launch_judges(
        client.clone(),
        provider_keys.clone(),
        models_overrides.clone(),
        model_context.clone(),
        discovered_models.clone(),
        config.clone(),
        resolved_tiers.clone(),
    ));
    // Skill-scout fire tracker — process-lifetime, in-memory (resets on restart).
    let scout_tracker = crate::skills::scout::new_tracker();
    // Frozen per-agent SKILLS section — keeps the cached prompt prefix stable
    // across mid-conversation skill authoring.
    let skills_prompt_cache = crate::skills::prompt_cache::new_cache();
    // Callback ids parked by blocking `use_skill` callers; subtracted from the
    // executing count in the slot gate (see available_dispatch_slots).
    let sync_parked = crate::skills::sync_wait::new_parked();
    // Process-lifetime GitHub-App token cache shared across agent turns.
    let github_token_cache = crate::github_app::GithubTokenCache::new();
    let turn_deps = TurnDeps {
        pool: pool.clone(),
        config: config.clone(),
        events: events.clone(),
        protected_paths: protected_paths.clone(),
        client: client.clone(),
        interrupt_map: interrupt_map.clone(),
        credential_key: credential_key.clone(),
        mcp: mcp.clone(),
        demos: demos.clone(),
        watcher: watcher.clone(),
        provider_keys: provider_keys.clone(),
        models_overrides: models_overrides.clone(),
        model_context: model_context.clone(),
        discovered_models: discovered_models.clone(),
        scout_tracker: scout_tracker.clone(),
        skills_prompt_cache: skills_prompt_cache.clone(),
        sync_parked: sync_parked.clone(),
        github_token_cache: github_token_cache.clone(),
    };
    let poll_interval = Duration::from_millis(config.dispatcher.poll_interval_ms);
    info!(
        "Dispatcher starting: poll={}ms, max_concurrent={}, default_model={}",
        config.dispatcher.poll_interval_ms,
        dispatcher_cap.load(Ordering::Relaxed),
        resolved_tiers
            .read()
            .expect("tiers RwLock poisoned")
            .default_model,
    );

    let mut next_workspace_retry = std::time::Instant::now();
    let mut workspace_retry_task: Option<tokio::task::JoinHandle<()>> = None;
    // Exactly one owned expiry worker may wait on filesystem teardown. The
    // dispatcher continues schedules, watchers and readiness while it runs.
    let mut idle_expiry_task: Option<tokio::task::JoinHandle<()>> = None;
    let mut process_sweep_task: Option<tokio::task::JoinHandle<()>> = None;
    let mut next_process_sweep = std::time::Instant::now();
    let runtime_started_at = chrono::Utc::now().timestamp();
    loop {
        // Pause gate: skip every per-tick step; executing turns finish
        // naturally. In-memory only (no restart persistence).
        if dispatcher_control.lock().unwrap().paused {
            sleep(poll_interval).await;
            continue;
        }

        user_store.refresh().await;

        if workspace_retry_task
            .as_ref()
            .is_some_and(|task| task.is_finished())
        {
            if let Some(task) = workspace_retry_task.take() {
                if let Err(e) = task.await {
                    warn!(error = %e, "workspace cleanup retry task failed");
                }
            }
        }
        if std::time::Instant::now() >= next_workspace_retry && workspace_retry_task.is_none() {
            next_workspace_retry = std::time::Instant::now() + Duration::from_secs(60);
            let pool = pool.clone();
            let workspace = config.workspace.clone();
            let canvas = config.paths.canvas_id.clone();
            let catalog_events = events.clone();
            workspace_retry_task = Some(tokio::spawn(async move {
                crate::tools::tool_package::deliver_notices(&pool, &canvas, &catalog_events).await;
                if let Err(e) = crate::tool_catalog::detach_inactive(&pool, &canvas).await {
                    warn!(error = %e, "stale catalog pin cleanup failed");
                }
                if let Err(e) = crate::tool_catalog::reclaim(&pool).await {
                    warn!(error = %e, "expired catalog reclamation failed");
                }
                if let Err(e) =
                    crate::lifecycle::retry_terminated_workspaces(&pool, &workspace).await
                {
                    warn!(error = %e, "workspace cleanup retry scan failed");
                }
            }));
        }

        // Fire schedules before the ready scan that picks up their messages.
        if let Err(e) =
            crate::scheduler::tick(&pool, &events, &interrupt_map, &config.workspace).await
        {
            warn!("Scheduler tick failed: {}", e);
        }

        // Spawn watcher polls per task so long HTTP calls do not block this loop.
        if let Err(e) = watcher
            .tick(
                &pool,
                &events,
                &config,
                &sandbox,
                &credential_key,
                &interrupt_map,
            )
            .await
        {
            warn!("Watcher tick failed: {}", e);
        }

        if idle_expiry_task
            .as_ref()
            .is_some_and(|task| task.is_finished())
        {
            if let Some(task) = idle_expiry_task.take() {
                if let Err(error) = task.await {
                    warn!(%error, "idle expiry worker failed");
                }
            }
        }
        if idle_expiry_task.is_none() {
            let pool = pool.clone();
            let events = events.clone();
            let workspace = config.workspace.clone();
            let interrupt_map = interrupt_map.clone();
            let idle_timeout_secs = config.dispatcher.idle_timeout_secs;
            idle_expiry_task = Some(spawn_idle_expiry_worker(
                pool,
                events,
                workspace,
                interrupt_map,
                idle_timeout_secs,
            ));
        }

        if process_sweep_task
            .as_ref()
            .is_none_or(|task| task.is_finished())
            && std::time::Instant::now() >= next_process_sweep
        {
            next_process_sweep = std::time::Instant::now() + PROCESS_SWEEP_INTERVAL;
            let pool = pool.clone();
            let idle_secs = config.tools.bash.idle_process_reap_secs;
            process_sweep_task = Some(tokio::spawn(async move {
                let now = chrono::Utc::now().timestamp();
                crate::agent_processes::sweep(&pool, now, runtime_started_at, idle_secs).await;
            }));
        }

        match db::list_idle_workstreams(&pool).await {
            Ok(workstreams) if !workstreams.is_empty() => {
                for ws_id in workstreams {
                    match db::dissolve_workstream(&pool, &ws_id).await {
                        Ok(agents) => {
                            info!(
                                "Dissolved idle workstream '{}' ({} agents freed)",
                                ws_id,
                                agents.len()
                            );
                            for (agent_id, _) in &agents {
                                events::emit(
                                    &events,
                                    SystemEvent::AgentWorkstreamExited {
                                        id: agent_id.clone(),
                                        workstream: ws_id.clone(),
                                    },
                                );
                            }
                            events::emit(
                                &events,
                                SystemEvent::WorkstreamDissolved { workstream: ws_id },
                            );
                        }
                        Err(e) => warn!("Failed to dissolve workstream '{}': {}", ws_id, e),
                    }
                }
            }
            Err(e) => warn!("Error finding idle workstreams: {}", e),
            _ => {}
        }

        let ping_interval = config.tools.callback_ping_interval_secs;
        match db::list_agents_needing_callback_ping(&pool, ping_interval).await {
            Ok(agents) if !agents.is_empty() => {
                for agent in agents {
                    debug!(
                        "Pinging agent with pending callbacks: {} ({})",
                        agent.title, agent.id
                    );
                    // The candidate list is only a prefilter. This rechecks callback,
                    // idle, and inbox state before committing the reminder.
                    match db::enqueue_callback_ping(
                        &pool,
                        &agent.id,
                        ping_interval,
                        ping::build_ping_payload,
                    )
                    .await
                    {
                        Ok(Some(msg)) => {
                            events::emit_message_sent(&events, &msg);
                        }
                        Ok(None) => {}
                        Err(e) => warn!("Failed to ping agent {}: {}", agent.id, e),
                    }
                }
            }
            Err(e) => warn!("Error finding agents needing ping: {}", e),
            _ => {}
        }

        let ready_agents = match db::list_ready_agent_candidates(&pool).await {
            Ok(agents) => agents,
            Err(e) => {
                warn!("Error finding ready agents: {}", e);
                sleep(poll_interval).await;
                continue;
            }
        };

        if ready_agents.is_empty() {
            sleep(poll_interval).await;
            continue;
        }

        let currently_executing = match db::count_executing_agents(&pool).await {
            Ok(count) => count as usize,
            Err(e) => {
                warn!("Error counting executing agents: {}", e);
                0
            }
        };

        // Exclude parked sync-skill callers (see available_dispatch_slots).
        let parked = sync_parked.lock().unwrap().len();
        let max_concurrent = dispatcher_cap.load(Ordering::Relaxed);
        let available_slots = available_dispatch_slots(max_concurrent, currently_executing, parked);
        if parked > 0 {
            debug!(
                raw_executing = currently_executing,
                parked,
                available_slots,
                max_concurrent,
                "Dispatch slots adjusted for parked sync-skill callers"
            );
        }
        let waiting = ready_agents.len();
        let batch = select_dispatch_batch(ready_agents, available_slots, |r| r.user_priority);
        if batch.is_empty() {
            debug!(
                "Max concurrent reached ({}/{}), {} agents waiting",
                currently_executing, max_concurrent, waiting
            );
            sleep(poll_interval).await;
            continue;
        }

        debug!(
            "Dispatching {} agent(s) (currently executing: {})",
            batch.len(),
            currently_executing
        );

        // Reserve controls before accepting a copied batch.
        for candidate in batch {
            let agent = match db::get_agent(&pool, &candidate.id).await {
                Ok(Some(agent)) => agent,
                Ok(None) => continue,
                Err(error) => {
                    warn!(agent_id = %candidate.id, %error, "Failed to hydrate selected ready agent");
                    continue;
                }
            };
            let (claim, interrupt_rx) =
                match claim_dispatch_turn(&pool, &interrupt_map, &agent.id).await {
                    Ok(Some(turn)) => turn,
                    Ok(None) => continue,
                    Err(error) => {
                        warn!(agent_id = %agent.id, %error, "Failed to claim agent messages");
                        continue;
                    }
                };
            events::emit(
                &events,
                SystemEvent::AgentStatusChanged {
                    id: agent.id.clone(),
                    status: "executing".to_string(),
                },
            );

            // Snapshot tiers; settings writes after this affect only the next turn.
            let tiers_snapshot = resolved_tiers
                .read()
                .expect("tiers RwLock poisoned")
                .clone();

            // Compute per-agent workspace directory and sandbox
            let (workspace_dir, shared_dir, agent_sandbox) = if config.workspace.enabled {
                let dir = PathBuf::from(&config.workspace.root)
                    .join("agents")
                    .join(&agent.id);
                if !dir.exists() {
                    if let Err(e) = crate::workspace::ensure_live_agent_dir(
                        &pool,
                        &dir,
                        &agent.id,
                        config.tools.bash.user.as_deref(),
                    )
                    .await
                    {
                        warn!("Failed to create workspace for {}: {}", agent.id, e);
                    }
                }
                let shared = PathBuf::from(&config.workspace.root).join("shared");
                // Build per-agent sandbox with agent-specific allowed roots
                let per_agent_sandbox = Arc::new(SandboxPolicy {
                    enabled: sandbox.enabled,
                    allowed_roots: [&dir, &shared, &PathBuf::from(&config.uploads.dir)]
                        .iter()
                        .filter_map(|r| std::fs::canonicalize(r).ok())
                        .collect(),
                });
                (Some(dir), Some(shared), per_agent_sandbox)
            } else {
                (None, None, sandbox.clone())
            };

            let ctx = build_turn_context(
                &turn_deps,
                &agent,
                tiers_snapshot,
                agent_sandbox,
                workspace_dir,
                shared_dir,
            );
            let agent_id_guard = agent.id.clone();
            let pool_guard = pool.clone();
            let interrupt_map_worker = interrupt_map.clone();
            let interrupt_map_guard = interrupt_map.clone();

            let idle_set = Arc::new(AtomicBool::new(false));
            let idle_set_guard = idle_set.clone();

            let handle = tokio::spawn(async move {
                let agent_id = agent.id.clone();
                let dispatched_model = agent.model.clone();
                let dispatched_model_tier = agent.model_tier.clone();
                let is_fork = agent.ephemeral_parent_id.is_some();

                let exec_result = ctx.execute_claimed(agent, interrupt_rx, claim).await;

                // Terminal outcomes publish their notice + status only after
                // winning the same boundary as reconnect-time model mutation.
                if let Err(ref error) = exec_result {
                    if let Some(halted) = finalize_terminal_outcome_with_binding(
                        &ctx.pool,
                        &ctx.events,
                        &ctx.workspace_config,
                        &interrupt_map_worker,
                        &agent_id,
                        dispatched_model.as_deref(),
                        dispatched_model_tier.as_deref(),
                        is_fork,
                        error,
                    )
                    .await
                    {
                        interrupt_map_worker.lock().unwrap().remove(&agent_id);
                        if halted {
                            idle_set.store(true, Ordering::Release);
                        }
                        return;
                    }
                }

                interrupt_map_worker.lock().unwrap().remove(&agent_id);

                if let Err(e) = exec_result {
                    warn!("Agent {} error: {}", agent_id, e);
                }

                // Flip to Idle only from a mid-turn status (Executing OR
                // Reconnecting — a turn can end mid-backoff); a mid-turn
                // terminate already moved it to Terminated; don't clobber that.
                match db::transition_turn_end_to_idle(&ctx.pool, &agent_id).await {
                    Ok(true) => {
                        idle_set.store(true, Ordering::Release);
                        events::emit(
                            &ctx.events,
                            SystemEvent::AgentStatusChanged {
                                id: agent_id.clone(),
                                status: "idle".to_string(),
                            },
                        );
                    }
                    Ok(false) => {
                        // Likely terminated mid-turn; set idle_set so guard skips it.
                        idle_set.store(true, Ordering::Release);
                        debug!(
                            "Agent {} no longer mid-turn after turn (likely terminated mid-turn)",
                            agent_id
                        );
                    }
                    Err(e) => warn!("Failed to mark agent {} as idle: {}", agent_id, e),
                }
            });

            // Guard task: if the worker panicked or never flipped idle, reset
            // mid-turn status→Idle so the agent can be retried; no-op when idle_set.
            let guard_events = events.clone();
            tokio::spawn(async move {
                let panicked = handle.await.is_err();
                if panicked {
                    warn!("Agent {} panicked", agent_id_guard);
                    interrupt_map_guard.lock().unwrap().remove(&agent_id_guard);
                }
                if !idle_set_guard.load(Ordering::Acquire) {
                    warn!(
                        "Agent {} not marked idle by worker (panicked={}), guard resetting",
                        agent_id_guard, panicked
                    );
                    for (attempt, delay_ms) in [100u64, 500, 2000].iter().enumerate() {
                        tokio::time::sleep(Duration::from_millis(*delay_ms)).await;
                        match db::transition_turn_end_to_idle(&pool_guard, &agent_id_guard).await {
                            Ok(true) => {
                                info!(
                                    "Guard reset agent {} to idle (attempt {})",
                                    agent_id_guard,
                                    attempt + 1
                                );
                                events::emit(
                                    &guard_events,
                                    SystemEvent::AgentStatusChanged {
                                        id: agent_id_guard.clone(),
                                        status: "idle".to_string(),
                                    },
                                );
                                return;
                            }
                            Ok(false) => {
                                debug!("Agent {} no longer in Executing (already recovered or terminated)", agent_id_guard);
                                return;
                            }
                            Err(e) => warn!(
                                "Guard retry {} failed for agent {}: {}",
                                attempt + 1,
                                agent_id_guard,
                                e
                            ),
                        }
                    }
                    tracing::error!(
                        "STUCK AGENT: {} remains in Executing after all recovery attempts",
                        agent_id_guard
                    );
                }
            });
        }

        sleep(poll_interval).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attachment_errors_halt_with_the_actionable_local_message() {
        let detail = "Anthropic cannot read attachment 'archive.tar.gz'; convert it to PDF";
        let error = crate::executor::ExecutorError::Attachment(detail.to_string());
        assert_eq!(halt_message_for_error(&error).as_deref(), Some(detail));
    }

    #[test]
    fn resolve_agent_model_with_builtin_id_resolves_via_config() {
        // `kimi-k3` must resolve to `openai::kimi-k3` before genai sees it, or
        // AdapterKind::from_model defaults to Ollama.
        let cfg = Config::default();
        let out = resolve_agent_model(Some("kimi-k3"), &cfg, "default-fallback");
        assert_eq!(out, "openai::kimi-k3");
    }

    #[test]
    fn parked_sync_callers_do_not_consume_dispatch_slots() {
        // A caller parked on a sync skill stays `executing` but mustn't occupy a
        // slot its own fork needs (else deadlock); no parking → normal accounting.
        assert_eq!(available_dispatch_slots(5, 0, 0), 5);
        assert_eq!(available_dispatch_slots(5, 3, 0), 2);
        // All slots full of parked callers → all freed for their forks (else
        // the forks never dispatch and every caller times out).
        assert_eq!(available_dispatch_slots(5, 5, 5), 5);
        // Mixed: 5 executing = 1 computing fork + 4 parked callers → 4 freed.
        assert_eq!(available_dispatch_slots(5, 5, 4), 4);
        // Saturating: more parked than executing (transient races) → no underflow.
        assert_eq!(available_dispatch_slots(5, 2, 9), 5);
        // Saturating: more executing than the cap (forks counted) → zero, not panic.
        assert_eq!(available_dispatch_slots(5, 8, 0), 0);
    }

    fn ready(id: &str, user_priority: bool) -> ReadyAgent {
        ReadyAgent {
            agent: Agent {
                id: id.to_string(),
                title: id.to_string(),
                role: None,
                workstream: None,
                status: AgentStatus::Idle,
                last_activity: 0,
                parent_id: None,
                idle_timeout_secs: None,
                system_prompt: None,
                model: None,
                model_tier: None,
                reasoning_effort: None,
                created_at: 0,
                auto_terminate_after_callback: false,
                spawn_callback_id: None,
                ephemeral_parent_id: None,
                ephemeral_history_snapshot_rowid: None,
                error_message: None,
                is_skill_scout: false,
                skill_scout_model: None,
                skill_scout_reasoning_effort: None,
                avatar_path: None,
                avatar_source_path: None,
                avatar_transform: None,
            },
            user_priority,
        }
    }

    fn batch_ids(ready_list: Vec<ReadyAgent>, slots: usize) -> Vec<String> {
        select_dispatch_batch(ready_list, slots, |r| r.user_priority)
            .into_iter()
            .map(|r| r.agent.id)
            .collect()
    }

    /// Pins the cap bypass: a user priority message must dispatch even when
    /// every slot is taken — the saturated-canvas "sent but nothing happens" bug.
    #[test]
    fn user_priority_dispatches_with_zero_slots() {
        assert_eq!(batch_ids(vec![ready("u", true)], 0), ["u"]);
    }

    /// Machine-generated urgent (agent sends, schedule fires) must NOT bypass
    /// the cap — unbounded trigger fan-out would swamp the host.
    #[test]
    fn non_user_urgent_respects_zero_slots() {
        assert!(batch_ids(vec![ready("a", false)], 0).is_empty());
        assert!(batch_ids(vec![ready("n", false)], 0).is_empty());
    }

    #[test]
    fn capped_agents_fill_slots_in_ready_order() {
        let list = vec![ready("a", false), ready("b", false), ready("c", false)];
        assert_eq!(batch_ids(list, 2), ["a", "b"]);
    }

    #[test]
    fn bypass_and_capped_combine_without_double_spending_slots() {
        // "u" rides the bypass; both capped agents still fit in the 2 slots.
        let list = vec![ready("a", false), ready("u", true), ready("b", false)];
        assert_eq!(batch_ids(list, 2), ["u", "a", "b"]);
    }

    async fn memory_pool() -> SqlitePool {
        let options = sqlx::sqlite::SqliteConnectOptions::new()
            .filename(":memory:")
            .create_if_missing(true)
            .foreign_keys(true);
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await
            .expect("in-memory pool");
        crate::db::run_migrations(&pool).await.expect("migrations");
        pool
    }

    #[tokio::test]
    async fn held_expiry_cleanup_does_not_block_unrelated_ready_admission() {
        let pool = memory_pool().await;
        crate::db::ensure_system_user(&pool).await.unwrap();
        let victim = db::create_agent(
            &pool,
            "expired",
            None,
            None,
            Some(1),
            None,
            None,
            None,
            false,
        )
        .await
        .unwrap();
        sqlx::query("UPDATE agents SET last_activity = 0 WHERE id = ?")
            .bind(&victim.id)
            .execute(&pool)
            .await
            .unwrap();
        let root = tempfile::tempdir().unwrap();
        let workspace = crate::config::WorkspaceConfig {
            enabled: true,
            root: root.path().to_string_lossy().into_owned(),
            ..Default::default()
        };
        let interrupts = Arc::new(std::sync::Mutex::new(std::collections::HashMap::new()));
        let (events, _) = broadcast::channel(16);
        let held_cleanup = crate::workspace::lock_agent_workspace(&victim.id).await;
        let worker =
            spawn_idle_expiry_worker(pool.clone(), events, workspace, interrupts.clone(), 1);
        // The held workspace fence deliberately stops expiry before its CAS;
        // unrelated dispatch must still progress while the owned worker waits.
        tokio::task::yield_now().await;
        assert!(
            !worker.is_finished(),
            "the workspace gate must still hold cleanup"
        );
        let live = db::create_agent(&pool, "ready", None, None, Some(0), None, None, None, false)
            .await
            .unwrap();
        db::create_message(
            &pool,
            &db::MessageSender::System,
            &live.id,
            db::MessageType::Standard,
            db::Urgency::Normal,
            None,
            "work",
            None,
            None,
        )
        .await
        .unwrap();
        let candidates = tokio::time::timeout(
            Duration::from_secs(5),
            db::list_ready_agent_candidates(&pool),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(candidates.len(), 1);
        let selected = select_dispatch_batch(candidates, 1, |r| r.user_priority);
        let turn = tokio::time::timeout(
            Duration::from_secs(5),
            claim_dispatch_turn(&pool, &interrupts, &selected[0].id),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(
            turn.is_some(),
            "ready admission must progress before cleanup is released"
        );
        assert!(!worker.is_finished());
        drop(held_cleanup);
        tokio::time::timeout(Duration::from_secs(5), worker)
            .await
            .unwrap()
            .unwrap();
    }

    #[test]
    fn thin_candidates_keep_human_priority_bypass_at_zero_slots() {
        let candidates = vec![
            db::ReadyAgentCandidate {
                id: "machine".into(),
                user_priority: false,
            },
            db::ReadyAgentCandidate {
                id: "human".into(),
                user_priority: true,
            },
        ];
        let batch = select_dispatch_batch(candidates, 0, |r| r.user_priority);
        assert_eq!(batch.len(), 1);
        assert_eq!(batch[0].id, "human");
    }

    fn test_turn_deps(
        pool: SqlitePool,
        config: Arc<Config>,
        model_context: Arc<std::sync::RwLock<crate::config::ModelContextOverrides>>,
    ) -> TurnDeps {
        let provider_keys = Arc::new(std::sync::RwLock::new(
            crate::provider_keys::ProviderKeys::empty(),
        ));
        let models_overrides = Arc::new(std::sync::RwLock::new(
            crate::config::ModelOverridesMap::new(),
        ));
        let (events, _) = broadcast::channel::<SystemEvent>(16);
        TurnDeps {
            pool: pool.clone(),
            config,
            events,
            protected_paths: Arc::new(ProtectedPaths::from_config(&[])),
            client: crate::config::build_client(models_overrides.clone(), provider_keys.clone()),
            interrupt_map: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
            credential_key: Arc::new(crate::credentials::CredentialKey::from_secret(
                "test_cred_key_test_cred_key_test_cred_key_00000000",
            )),
            mcp: crate::mcp::McpSupervisor::new(pool, Default::default()),
            demos: Default::default(),
            watcher: crate::watcher::WatcherRuntime::new(),
            provider_keys,
            models_overrides,
            model_context,
            discovered_models: Arc::new(std::sync::RwLock::new(Vec::new())),
            scout_tracker: crate::skills::scout::new_tracker(),
            skills_prompt_cache: crate::skills::prompt_cache::new_cache(),
            sync_parked: crate::skills::sync_wait::new_parked(),
            github_token_cache: crate::github_app::GithubTokenCache::new(),
        }
    }

    /// A settings write through the shared `model_context` Arc must land in
    /// the very next turn's `ExecutorContext.context_config` — reverting the
    /// wiring to the global `config.context` fails here.
    #[tokio::test]
    async fn model_context_write_reaches_next_turn_executor_context() {
        let pool = memory_pool().await;
        let agent = crate::db::create_agent(
            &pool,
            "Turn",
            None,
            None,
            None,
            None,
            Some("kimi-k2.6"),
            None,
            false,
        )
        .await
        .expect("create agent");

        let config = Arc::new(Config::default());
        let tiers = crate::db::get_tier_settings(&pool, &config, &Vec::new(), &Default::default())
            .await
            .expect("tiers");
        let model_context = Arc::new(std::sync::RwLock::new(
            crate::config::ModelContextOverrides::new(),
        ));
        let deps = test_turn_deps(pool, config.clone(), model_context.clone());
        let sandbox = Arc::new(SandboxPolicy {
            enabled: false,
            allowed_roots: vec![],
        });

        let ctx = build_turn_context(&deps, &agent, tiers.clone(), sandbox.clone(), None, None);
        assert_eq!(*ctx.model, "openai::kimi-k2.6");
        assert_eq!(ctx.context_config, config.context);
        assert_eq!(ctx.max_output_override, None);

        // Settings-API-style write via a clone of the same Arc (AppState's view).
        model_context.write().unwrap().insert(
            "openai::kimi-k2.6".to_string(),
            crate::config::ModelContextOverride {
                max_tokens: Some(131_072),
                compact_threshold: Some(100_000),
                retain_percent: Some(20),
                max_output_tokens: Some(16_000),
            },
        );

        let ctx = build_turn_context(&deps, &agent, tiers, sandbox, None, None);
        assert_eq!(ctx.context_config.max_tokens, 131_072);
        assert_eq!(ctx.max_output_override, Some(16_000));
        assert_eq!(ctx.context_config.compact_threshold, 100_000);
        assert_eq!(ctx.context_config.compact_tail_tokens, 20_000);
    }

    /// The output reservation is only ever as good as this wiring: hardcode
    /// `max_output_tokens: None` here and every turn silently reverts to the
    /// adapter's 64K/128K default, with no other test noticing.
    #[tokio::test]
    async fn turn_context_carries_the_discovered_output_cap() {
        let pool = memory_pool().await;
        let agent = crate::db::create_agent(
            &pool,
            "capped",
            None,
            None,
            None,
            None,
            Some("claude-opus-4-8"),
            None,
            false,
        )
        .await
        .expect("create agent");

        let config = Arc::new(Config::default());
        let tiers = crate::db::get_tier_settings(&pool, &config, &Vec::new(), &Default::default())
            .await
            .expect("tiers");
        let model_context = Arc::new(std::sync::RwLock::new(
            crate::config::ModelContextOverrides::new(),
        ));
        let deps = test_turn_deps(pool, config.clone(), model_context);
        let sandbox = Arc::new(SandboxPolicy {
            enabled: false,
            allowed_roots: vec![],
        });

        // Undiscovered: the static registry cap still has to reach the turn.
        let ctx = build_turn_context(&deps, &agent, tiers.clone(), sandbox.clone(), None, None);
        assert_eq!(ctx.max_output_tokens, Some(128_000));

        deps.discovered_models
            .write()
            .unwrap()
            .push(crate::model_discovery::DiscoveredModel {
                id: "claude-opus-4-8".to_string(),
                display_name: "Claude Opus".to_string(),
                provider: crate::provider_keys::ProviderName::Anthropic,
                max_input_tokens: Some(1_000_000),
                max_output_tokens: Some(64_000),
                supports_thinking: None,
            });

        // Discovery wins: it can correct a registry row the provider moved.
        let ctx = build_turn_context(&deps, &agent, tiers, sandbox, None, None);
        assert_eq!(ctx.max_output_tokens, Some(64_000));
    }

    #[tokio::test]
    async fn turn_context_has_no_cap_for_a_model_outside_the_registry() {
        let pool = memory_pool().await;
        let agent = crate::db::create_agent(
            &pool,
            "uncapped",
            None,
            None,
            None,
            None,
            Some("ollama::llama-9"),
            None,
            false,
        )
        .await
        .expect("create agent");

        let config = Arc::new(Config::default());
        let tiers = crate::db::get_tier_settings(&pool, &config, &Vec::new(), &Default::default())
            .await
            .expect("tiers");
        let model_context = Arc::new(std::sync::RwLock::new(
            crate::config::ModelContextOverrides::new(),
        ));
        let deps = test_turn_deps(pool, config, model_context);
        let sandbox = Arc::new(SandboxPolicy {
            enabled: false,
            allowed_roots: vec![],
        });

        let ctx = build_turn_context(&deps, &agent, tiers, sandbox, None, None);
        assert_eq!(ctx.max_output_tokens, None);
    }

    #[test]
    fn agent_gets_context_override_stored_under_namespaced_model() {
        // Override stored under the resolved namespaced key must reach an
        // agent whose stored model is the bare built-in id — same pipeline.
        let cfg = Config::default();
        let mut overrides = crate::config::ModelContextOverrides::new();
        overrides.insert(
            cfg.resolve_model("kimi-k2.6"),
            crate::config::ModelContextOverride {
                max_tokens: Some(131_072),
                compact_threshold: Some(100_000),
                retain_percent: Some(20),
                max_output_tokens: None,
            },
        );

        let agent_model = resolve_agent_model(Some("kimi-k2.6"), &cfg, "default-fallback");
        let eff = resolve_agent_context_config(
            &agent_model,
            &overrides,
            &Vec::new(),
            &Default::default(),
            &cfg.context,
        );
        assert_eq!(eff.max_tokens, 131_072);
        assert_eq!(eff.compact_threshold, 100_000);
        assert_eq!(eff.compact_tail_tokens, 20_000);
    }

    #[test]
    fn unoverridden_model_outside_a_known_family_gets_global_context_config() {
        let cfg = Config::default();
        let overrides = crate::config::ModelContextOverrides::new();
        let agent_model = resolve_agent_model(Some("claude-sonnet-4-6"), &cfg, "default-fallback");
        let eff = resolve_agent_context_config(
            &agent_model,
            &overrides,
            &Vec::new(),
            &Default::default(),
            &cfg.context,
        );
        assert_eq!(eff, cfg.context);
    }

    fn reported(id: &str, window: usize, output: usize) -> crate::model_discovery::DiscoveredModel {
        crate::model_discovery::DiscoveredModel {
            id: id.to_string(),
            display_name: id.to_string(),
            provider: crate::provider_keys::ProviderName::Anthropic,
            max_input_tokens: Some(window),
            max_output_tokens: Some(output),
            supports_thinking: None,
        }
    }

    #[test]
    fn context_window_precedence_runs_override_key_discovery_login_family_global() {
        let cfg = Config::default();
        let model = "anthropic::claude-opus-5-5";
        let none = crate::config::ModelContextOverrides::new();
        let resolve = |overrides: &crate::config::ModelContextOverrides,
                       discovered: &crate::model_discovery::DiscoveredModels,
                       login: &crate::config::ModelOverridesMap| {
            resolve_agent_context_config(model, overrides, discovered, login, &cfg.context)
        };

        // Nothing reported: the claude-opus-* family default, compacting at
        // the 400k Claude cap.
        let eff = resolve(&none, &Vec::new(), &Default::default());
        assert_eq!(eff.max_tokens, 1_000_000);
        assert_eq!(eff.compact_threshold, 400_000);

        // A managed 1M window seeds the same 400k.
        let eff = resolve(
            &none,
            &Vec::new(),
        );
        assert_eq!(eff.compact_threshold, 400_000);

        // A managed window beats the family default, even when smaller;
        // 200k windows keep the standard seeding (136k).
        let eff = resolve(&none, &Vec::new(), &login);
        assert_eq!(eff.max_tokens, 200_000);
        assert_eq!(eff.compact_threshold, 136_000);

        // A login entry that reported no window keeps the family default.
        assert_eq!(eff.max_tokens, 1_000_000);

        // API-key discovery beats the login window.
        let discovered = vec![reported("claude-opus-5-5", 300_000, 64_000)];
        let eff = resolve(&none, &discovered, &login);
        assert_eq!(eff.max_tokens, 300_000);

        // An override beats every reported window.
        let overrides = crate::config::ModelContextOverrides::from([(
            model.to_string(),
            crate::config::ModelContextOverride {
                max_tokens: Some(150_000),
                ..Default::default()
            },
        )]);
        let eff = resolve(&overrides, &discovered, &login);
        assert_eq!(eff.max_tokens, 150_000);
        assert_eq!(
            eff.compact_threshold,
            crate::config::discovered_threshold(150_000)
        );
    }

    #[test]
    fn context_override_matches_either_spelling_and_exact_key_wins() {
        let cfg = Config::default();
        let window = |max| crate::config::ModelContextOverride {
            max_tokens: Some(max),
            ..Default::default()
        };
        let resolve = |overrides: &crate::config::ModelContextOverrides, model: &str| {
            resolve_agent_context_config(
                model,
                overrides,
                &Vec::new(),
                &Default::default(),
                &cfg.context,
            )
            .max_tokens
        };
        let bare = crate::config::ModelContextOverrides::from([(
            "claude-opus-5-5".to_string(),
            window(300_000),
        )]);
        assert_eq!(resolve(&bare, "anthropic::claude-opus-5-5"), 300_000);
        let namespaced = crate::config::ModelContextOverrides::from([(
            "anthropic::claude-sonnet-4-6".to_string(),
            window(400_000),
        )]);
        assert_eq!(resolve(&namespaced, "claude-sonnet-4-6"), 400_000);
        let both = crate::config::ModelContextOverrides::from([
            ("claude-opus-5-5".to_string(), window(300_000)),
            ("anthropic::claude-opus-5-5".to_string(), window(500_000)),
        ]);
        assert_eq!(resolve(&both, "anthropic::claude-opus-5-5"), 500_000);
        assert_eq!(resolve(&both, "claude-opus-5-5"), 300_000);
        // Only the same adapter's spelling: genai routes the bare id to
        // Anthropic, so `openai::claude-…` is a different model.
        assert_eq!(resolve(&bare, "openai::claude-opus-5-5"), 1_000_000);
        assert_eq!(resolve(&bare, "x::claude-opus-4-8"), 1_000_000);
    }

    #[test]
    fn context_override_resolves_per_field_across_spellings() {
        let cfg = Config::default();
        // Bare max 300k, then a retain-only override on the managed key: the
        // blank max inherits the bare 300k, not the 1M family default.
        let overrides = crate::config::ModelContextOverrides::from([
            (
                "claude-opus-5-5".to_string(),
                crate::config::ModelContextOverride {
                    max_tokens: Some(300_000),
                    compact_threshold: Some(250_000),
                    ..Default::default()
                },
            ),
            (
                "anthropic::claude-opus-5-5".to_string(),
                crate::config::ModelContextOverride {
                    compact_threshold: Some(200_000),
                    retain_percent: Some(20),
                    ..Default::default()
                },
            ),
        ]);
        let eff = resolve_agent_context_config(
            "anthropic::claude-opus-5-5",
            &overrides,
            &Vec::new(),
            &Default::default(),
            &cfg.context,
        );
        assert_eq!(eff.max_tokens, 300_000);
        assert_eq!(eff.compact_threshold, 200_000, "exact field wins");
        assert_eq!(eff.compact_tail_tokens, 40_000);
        let eff = resolve_agent_context_config(
            "claude-opus-5-5",
            &overrides,
            &Vec::new(),
            &Default::default(),
            &cfg.context,
        );
        assert_eq!(
            (
                eff.max_tokens,
                eff.compact_threshold,
                eff.compact_tail_tokens
            ),
            (300_000, 250_000, 50_000)
        );
    }

    #[test]
    fn agent_gets_discovered_context_seed_for_its_model() {
        // Model ids resolve before context resolution, so an agent picks up
        // metadata discovered under the id it dispatches as.
        let cfg = Config::default();
        let overrides = crate::config::ModelContextOverrides::new();
        let discovered = vec![crate::model_discovery::DiscoveredModel {
            id: cfg.resolve_model("claude-opus-4-8"),
            display_name: "Claude Opus".to_string(),
            provider: crate::provider_keys::ProviderName::Anthropic,
            max_input_tokens: Some(500_000),
            max_output_tokens: Some(64_000),
            supports_thinking: None,
        }];
        let agent_model = resolve_agent_model(Some("claude-opus-4-8"), &cfg, "default-fallback");
        let eff = resolve_agent_context_config(
            &agent_model,
            &overrides,
            &discovered,
            &Default::default(),
            &cfg.context,
        );
        assert_eq!(eff.max_tokens, 500_000);
        assert_eq!(eff.compact_threshold, 400_000);
        assert_eq!(eff.compact_tail_tokens, cfg.context.compact_tail_tokens);
    }

    #[test]
    fn tier_bindings_follow_live_slots_and_keep_tier_specific_effort() {
        let config = Config::default();
        let mut tiers = config.resolve_tiers().unwrap();
        tiers.cheap = "openai::shared-model".into();
        tiers.normal = tiers.cheap.clone();
        tiers.powerful = tiers.cheap.clone();
        tiers.default_model = tiers.normal.clone();
        tiers.default_tier = "normal".into();
        tiers.efforts.cheap = Some("low".into());
        tiers.efforts.normal = Some("medium".into());
        tiers.efforts.powerful = Some("high".into());
        for (binding, effort) in [("cheap", "low"), ("normal", "medium"), ("powerful", "high")] {
            let resolved = resolve_agent_model_binding(None, Some(binding), &config, &tiers);
            assert_eq!(resolved, "openai::shared-model");
            assert_eq!(
                resolve_agent_binding_reasoning_effort(
                    None,
                    None,
                    Some(binding),
                    &resolved,
                    &tiers,
                    &vec![]
                ),
                effort
            );
            assert_eq!(
                resolve_agent_binding_reasoning_effort(
                    Some("off"),
                    None,
                    Some(binding),
                    &resolved,
                    &tiers,
                    &vec![]
                ),
                "off"
            );
        }
        tiers.cheap = "openai::changed-model".into();
        assert_eq!(
            resolve_agent_model_binding(None, Some("cheap"), &config, &tiers),
            "openai::changed-model"
        );
        assert_eq!(
            resolve_agent_model_binding(Some("openai::pinned"), None, &config, &tiers),
            "openai::pinned"
        );
        assert_eq!(
            resolve_agent_model_binding(None, None, &config, &tiers),
            tiers.default_model
        );
    }

    #[test]
    fn legacy_operator_tier_names_keep_adapter_and_account_routing() {
        let mut config = Config::default();
        config.models.insert(
            "cheap".into(),
            crate::config::ModelConfig {
                adapter: "openai".into(),
                model_name: "legacy-account-model".into(),
                endpoint: Some("https://operator.invalid/v1".into()),
                api_key_env: Some("LEGACY_ACCOUNT_KEY".into()),
                byok_provider: None,
            },
        );
        let tiers = config.resolve_tiers().unwrap();
        assert_eq!(
            resolve_agent_model_binding(Some("cheap"), None, &config, &tiers),
            "openai::legacy-account-model"
        );
        assert_eq!(
            resolve_agent_model_binding(None, Some("cheap"), &config, &tiers),
            tiers.cheap
        );
        let entry = config.merged_models().remove("cheap").unwrap();
        assert_eq!(entry.api_key_env.as_deref(), Some("LEGACY_ACCOUNT_KEY"));
        assert_eq!(
            entry.endpoint.as_deref(),
            Some("https://operator.invalid/v1")
        );
    }

    #[test]
    fn resolve_agent_model_none_returns_tier_default() {
        let cfg = Config::default();
        let out = resolve_agent_model(None, &cfg, "claude-sonnet-4-6");
        assert_eq!(out, "claude-sonnet-4-6");
    }

    #[test]
    fn resolve_agent_model_empty_string_returns_tier_default() {
        // Empty string is treated as "no override" — defensive against any
        // future caller that fails to coerce empty to NULL at the column level.
        let cfg = Config::default();
        let out = resolve_agent_model(Some(""), &cfg, "claude-haiku-4-5");
        assert_eq!(out, "claude-haiku-4-5");
    }

    #[test]
    fn resolve_agent_model_namespaced_passes_through() {
        let cfg = Config::default();
        let out = resolve_agent_model(Some("openai::gpt-4o"), &cfg, "default");
        assert_eq!(out, "openai::gpt-4o");
    }

    #[test]
    fn resolve_agent_reasoning_effort_rules() {
        let mut tiers = Config::default().resolve_tiers().unwrap();
        tiers.efforts.cheap = Some("low".into());
        tiers.efforts.powerful = Some("max".into());
        tiers.reasoning_effort = "high".into();
        let none = Vec::new();
        let resolve = |stored, model: Option<&str>| {
            let resolved = model.unwrap_or(&tiers.default_model).to_string();
            resolve_agent_reasoning_effort(stored, model, &resolved, &tiers, &none)
        };
        // Agent effort always wins, including an explicit off.
        assert_eq!(resolve(Some("off"), Some("claude-opus-4-8")), "off");
        // Unpinned agent: default tier's effort.
        assert_eq!(resolve(None, None), "high");
        assert_eq!(resolve(Some(""), Some("")), "high");
        // Tier model: that tier's effort.
        assert_eq!(resolve(None, Some(&tiers.cheap.clone())), "low");
        assert_eq!(resolve(None, Some(&tiers.powerful.clone())), "max");
        // Any other model: its middle level; non-adjustable → unset.
        assert_eq!(resolve(None, Some("claude-sonnet-5")), "medium");
        assert_eq!(resolve(None, Some("openai::gpt-4o")), "medium");
    }

    #[test]
    fn canonicalize_uploads_dir_resolves_relative_to_absolute() {
        // Canonicalizes relative → absolute. Uses `migrations/` (always present) as
        // a stable existing path since `data/uploads` may not exist yet.
        let out = canonicalize_uploads_dir("migrations");
        assert!(
            std::path::Path::new(&out).is_absolute(),
            "relative path should canonicalize to absolute, got {out}"
        );
        assert!(out.ends_with("migrations"), "got {out}");
    }

    /// The WARN log is the only operator signal that the uploads dir didn't
    /// resolve; lock the emit so a future refactor can't demote it to `debug!`
    /// or drop it silently. This must stay the ONLY unit test reaching the
    /// fallback `warn!` — add new Err-arm cases HERE, not as siblings: a
    /// parallel subscriber-less hit poisons tracing's callsite-interest
    /// cache and swallows the emit (CI flake).
    #[test]
    fn canonicalize_uploads_dir_falls_back_on_missing_path_and_warns() {
        use std::io::Write;
        use std::sync::{Arc, Mutex};

        #[derive(Clone)]
        struct SharedBuf(Arc<Mutex<Vec<u8>>>);

        impl Write for SharedBuf {
            fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(b);
                Ok(b.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for SharedBuf {
            type Writer = SharedBuf;
            fn make_writer(&'a self) -> Self::Writer {
                self.clone()
            }
        }

        let buf: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
        let subscriber = tracing_subscriber::fmt()
            .with_writer(SharedBuf(buf.clone()))
            .with_max_level(tracing::Level::WARN)
            .with_ansi(false)
            .finish();
        let guard = tracing::subscriber::set_default(subscriber);

        // Nonexistent path falls back to as-configured (degraded, not catastrophic).
        let out = canonicalize_uploads_dir("/nonexistent/path/that/does/not/exist");

        drop(guard);
        assert_eq!(out, "/nonexistent/path/that/does/not/exist");
        let captured = String::from_utf8(buf.lock().unwrap().clone()).unwrap();
        assert!(
            captured.contains("WARN"),
            "WARN level should be emitted, got: {captured}"
        );
        assert!(
            captured.contains("uploads dir not canonicalizable"),
            "WARN message should name the canonicalize failure, got: {captured}"
        );
    }

    #[test]
    fn canonicalize_uploads_dir_preserves_absolute_existing_path() {
        // Tempdir avoids host-specific symlinks (macOS routes /tmp → /private/tmp);
        // canonicalize the expected value too for a stable canonical-to-canonical compare.
        let tmp = tempfile::tempdir().expect("create tempdir");
        let expected = std::fs::canonicalize(tmp.path())
            .expect("canonicalize tempdir")
            .display()
            .to_string();
        let out = canonicalize_uploads_dir(tmp.path().to_str().expect("utf-8 path"));
        assert_eq!(out, expected);
    }

    async fn attach_http_tool(pool: &SqlitePool, agent_id: &str, name: &str, tool: &str) {
        let config = serde_json::json!({
            "url": "https://example.test/send",
            "method": "POST",
            "headers": {},
            "body_schema": {"type": "object"},
            "auth_kind": "none",
            "credential_status": "none",
            "tool_name": tool,
            "tool_description": "send",
        })
        .to_string();
        let integration = crate::db::create_integration(
            pool,
            "http",
            "http",
            name,
            &config,
            true,
            "self_only",
            "agent",
            agent_id,
        )
        .await
        .unwrap();
        crate::db::create_agent_integration(pool, agent_id, &integration.id)
            .await
            .unwrap();
    }

    async fn turn_tool_names(pool: SqlitePool, agent: &Agent) -> Vec<String> {
        let config = Arc::new(Config::default());
        let tiers = crate::db::get_tier_settings(&pool, &config, &Vec::new(), &Default::default())
            .await
            .expect("tiers");
        let model_context = Arc::new(std::sync::RwLock::new(
            crate::config::ModelContextOverrides::new(),
        ));
        let deps = test_turn_deps(pool, config, model_context);
        let sandbox = Arc::new(SandboxPolicy {
            enabled: false,
            allowed_roots: vec![],
        });
        let ctx = build_turn_context(&deps, agent, tiers, sandbox, None, None);
        let (tools, _, _, _) = ctx.build_tool_artifacts(agent).await;
        tools.iter().map(|t| t.name.to_string()).collect()
    }

    /// Forks own no `agent_integrations` rows; without the parent lookup a
    /// scheduled fork would run with an empty integration tool surface.
    #[tokio::test]
    async fn ephemeral_fork_turn_offers_parent_integration_tools() {
        let pool = memory_pool().await;
        let parent =
            crate::db::create_agent(&pool, "parent", None, None, None, None, None, None, false)
                .await
                .unwrap();
        attach_http_tool(&pool, &parent.id, "telegram", "telegram_send_message").await;
        let fork = crate::db::create_ephemeral_agent(
            &pool,
            &parent.title,
            None,
            None,
            None,
            None,
            None,
            None,
            &parent.id,
            Some(0),
        )
        .await
        .unwrap();

        let names = turn_tool_names(pool, &fork).await;
        assert!(
            names.iter().any(|n| n == "telegram_send_message"),
            "{names:?}"
        );
    }

    /// Duplicate tool names 400 the whole LLM call; the second is dropped.
    #[tokio::test]
    async fn turn_tool_catalog_drops_duplicate_integration_tool_names() {
        let pool = memory_pool().await;
        let agent =
            crate::db::create_agent(&pool, "dup", None, None, None, None, None, None, false)
                .await
                .unwrap();
        attach_http_tool(&pool, &agent.id, "first", "post_thing").await;
        attach_http_tool(&pool, &agent.id, "second", "post_thing").await;
        attach_http_tool(&pool, &agent.id, "shadow", "send_message").await;

        let names = turn_tool_names(pool, &agent).await;
        for tool in ["post_thing", "send_message"] {
            assert_eq!(
                names.iter().filter(|n| *n == tool).count(),
                1,
                "{tool}: {names:?}"
            );
        }
    }
}
