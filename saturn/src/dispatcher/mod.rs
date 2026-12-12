//! Dispatcher loop, per tick: fire due schedules, spawn watcher polls,
//! auto-terminate idle agents, dissolve idle workstreams, ping unfulfilled
//! callbacks, then dispatch ready agents up to max_concurrent (fire-and-
//! forget; user-sent priority messages dispatch past the cap).

mod maintenance;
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
    context_limits(resolved_model, overrides, discovered, models, global).0
}

fn context_limits(
    model: &str,
    overrides: &crate::config::ModelContextOverrides,
    discovered: &[crate::model_discovery::DiscoveredModel],
    models: &crate::config::ModelOverridesMap,
    global: &crate::config::ContextConfig,
) -> (crate::config::ContextConfig, Option<u32>) {
    let settings = crate::config::context_override_for(overrides, model);
    let seeded = crate::model_discovery::seeded_context_window(discovered, models, model);
    let context = crate::config::effective_context_config(model, global, settings.as_ref(), seeded);
    (context, settings.and_then(|o| o.max_output_tokens))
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
    resolve_agent_binding_reasoning_effort(
        stored,
        agent_model,
        None,
        resolved_model,
        tiers,
        discovered,
    )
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
    binding_effort(stored, model, model_tier, resolved_model, tiers, discovered)
}

fn binding_effort(
    stored: Option<&str>,
    model: Option<&str>,
    model_tier: Option<&str>,
    resolved_model: &str,
    tiers: &ResolvedTiers,
    discovered: &[crate::model_discovery::DiscoveredModel],
) -> String {
    if let Some(effort) = stored.filter(|value| !value.is_empty()) {
        return effort.to_string();
    }
    if let Some(effort) = model_tier.and_then(|tier| tiers.efforts.get(tier)) {
        return effort.clone().unwrap_or_default();
    }
    tiers.effort_for_model(model, resolved_model, discovered)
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

/// LLM-error halt for an ephemeral fork: forks are never redispatched, so
/// an Errored one would leak. Persists the error, then terminates, failing
/// the spawn callback so the asker unblocks.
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
    let (
        agent_reasoning_effort,
        agent_context_config,
        agent_max_output_tokens,
        agent_output_override,
    ) = {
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
        // One catalog lookup keeps effort and both limits on the same revision.
        let matched = crate::model_discovery::find_discovered_for_model(&discovered, &agent_model)
            .map(std::slice::from_ref)
            .unwrap_or_default();
        let effort = binding_effort(
            agent.reasoning_effort.as_deref(),
            agent.model.as_deref(),
            agent.model_tier.as_deref(),
            &agent_model,
            &tiers_snapshot,
            matched,
        );
        let (context, output_override) = context_limits(
            &agent_model,
            &overrides,
            matched,
            &models,
            &turn.config.context,
        );
        let cap = crate::model_discovery::seeded_max_output_tokens(matched, &models, &agent_model);
        (effort, context, cap, output_override)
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
    let scout_tracker = crate::skills::scout::new_tracker();
    let skills_prompt_cache = crate::skills::prompt_cache::new_cache();
    let sync_parked = crate::skills::sync_wait::new_parked();
    let github_token_cache = crate::github_app::GithubTokenCache::new();
    let turn_deps = TurnDeps {
        pool: pool.clone(),
        config: config.clone(),
        events: events.clone(),
        protected_paths,
        client,
        interrupt_map: interrupt_map.clone(),
        credential_key,
        mcp,
        demos,
        watcher,
        provider_keys,
        models_overrides,
        model_context,
        discovered_models,
        scout_tracker,
        skills_prompt_cache,
        sync_parked: sync_parked.clone(),
        github_token_cache,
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

    let mut maintenance = maintenance::Maintenance::new();
    loop {
        // Pause gate: skip every per-tick step; executing turns finish
        // naturally. In-memory only (no restart persistence).
        if dispatcher_control.lock().unwrap().paused {
            sleep(poll_interval).await;
            continue;
        }

        user_store.refresh().await;

        maintenance.tick(&turn_deps, &sandbox).await;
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
mod tests;
