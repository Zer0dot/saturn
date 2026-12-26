//! Dispatcher loop. Every `poll_interval_ms`: fire due schedules, spawn
//! watcher polls, auto-terminate idle agents, dissolve idle workstreams, ping
//! unfulfilled callbacks. On each wake-up: dispatch ready agents up to
//! max_concurrent (fire-and-forget; user-sent priority messages dispatch past
//! the cap).

mod maintenance;
pub mod ping;
mod wakeup;

use crate::config::{Config, ResolvedTiers};
use crate::context::CompactionError;
#[cfg(test)]
use crate::db::ReadyAgent;
use crate::db::{self, Agent, AgentStatus, SqlitePool};
use crate::events::{self, EventBus, SystemEvent};
use crate::executor::{ExecutorContext, ExecutorError};
use crate::interrupt::InterruptCause;
use crate::tools::protected::ProtectedPaths;
use crate::tools::sandbox::SandboxPolicy;
use crate::InterruptMap;
use genai::Client;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Notify;
use tokio::time::Instant;
use tracing::{debug, info, warn};

/// Poll intervals after which a wake-up that never came is made up for.
const FALLBACK_POLLS: u32 = 10;

/// Rest between scans, so that a storm of wake-ups cannot keep the loop busy.
const MIN_SCAN_GAP: Duration = Duration::from_millis(25);

/// How long a fork whose asker died is left to the cascade that ends it.
const ORPHAN_REST_SECS: i64 = 5;

/// Marks a halt that only history truncation can clear. `/retry` matches on
/// it to decide whether truncating is warranted, so the two must move together.
pub const COMPACTION_HALT_MESSAGE: &str = "history compaction failed and cannot self-recover";

/// Returns `Some(user-visible message)` when the error should halt the agent
/// into `Errored` (provider, attachment, refusal, truncation, or terminal
/// compaction failures); `None` = mark idle.
pub fn halt_message_for_error(err: &ExecutorError) -> Option<String> {
    match err {
        ExecutorError::Ingress(error)
        | ExecutorError::Compaction(CompactionError::Ingress(error)) => Some(format!("Context ingress: {error}. Resolve the reported context or artifact-storage problem, then retry; the queued message and history are retained.")),
        ExecutorError::Llm(llm_err) => Some(crate::executor::llm_retry::error_detail(llm_err)),
        ExecutorError::Database(_) => Some(
            "Turn storage operation failed. Safe reads exhausted automatic retries or a write outcome is uncertain; inspect storage before retrying. Unfinished queued messages are retained.".to_string()
        ),
        ExecutorError::MissingProviderKey { adapter } => Some(format!(
            "no provider key set for '{adapter}' — visit /settings/provider-keys"
        )),
        err @ (ExecutorError::ThinkingRecovery
        | ExecutorError::RetiredProvider
        | ExecutorError::CodexSignedOut
        | ExecutorError::Refusal { .. }
        | ExecutorError::StreamTruncated { .. }
        | ExecutorError::Attachment(_)) => Some(err.to_string()),
        ExecutorError::Compaction(e @ CompactionError::CodexSignedOut) => Some(e.to_string()),
        // Repeats identically; idling would re-run the doomed compaction every poll.
        ExecutorError::Compaction(e @ CompactionError::HistoryRaceExhausted { .. }) => Some(format!(
            "history compaction could not stabilize; retry after concurrent edits settle: {e}"
        )),
        // Not proof that history must go: `/retry` truncates only on the marker.
        ExecutorError::Compaction(
            e @ (CompactionError::Llm(_)
            | CompactionError::Refusal { .. }
            | CompactionError::Database(_)
            | CompactionError::AgentMissing
            | CompactionError::HistoryChanged { .. }),
        ) => Some(format!("History summary could not complete: {e}; the queued message and history are retained. Resolve the reported provider or storage issue, then retry.")),
        ExecutorError::Compaction(e) => Some(format!("{COMPACTION_HALT_MESSAGE}: {e}")),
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
/// > built-in family default > global `[context]`.
pub fn resolve_agent_context_config(
    resolved_model: &str,
    overrides: &crate::config::ModelContextOverrides,
    discovered: &crate::model_discovery::DiscoveredModels,
    global: &crate::config::ContextConfig,
) -> crate::config::ContextConfig {
    context_limits(resolved_model, overrides, discovered, global).0
}

fn context_limits(
    model: &str,
    overrides: &crate::config::ModelContextOverrides,
    discovered: &[crate::model_discovery::DiscoveredModel],
    global: &crate::config::ContextConfig,
) -> (crate::config::ContextConfig, Option<u32>) {
    let settings = crate::config::context_override_for(overrides, model);
    let seeded = crate::model_discovery::seeded_context_window(discovered, model);
    let context = crate::config::effective_context_config(model, global, settings.as_ref(), seeded);
    (context, settings.and_then(|o| o.max_output_tokens))
}

/// A judge's window: an override, a reported window, or the family default
/// for a model Anthropic serves; `None` when unknown.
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
        .or_else(|| crate::model_discovery::reported_context_window(discovered, resolved_model))
        .or_else(|| {
            anthropic()
                .then(|| crate::config::builtin_context_window(resolved_model))
                .flatten()
        })
}

/// [`resolve_agent_binding_reasoning_effort`] without a tier binding.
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

/// A stored override wins (incl. explicit `"off"`), then the bound tier's
/// effort, then [`ResolvedTiers::effort_for_model`]. `""` = unset.
pub fn resolve_agent_binding_reasoning_effort(
    stored: Option<&str>,
    model: Option<&str>,
    model_tier: Option<&str>,
    resolved_model: &str,
    tiers: &ResolvedTiers,
    discovered: &crate::model_discovery::DiscoveredModels,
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

/// Halts an agent into Errored and emits its events; false only when the DB
/// update failed.
pub async fn halt_agent_on_llm_error(
    pool: &SqlitePool,
    events_tx: &EventBus,
    agent_id: &str,
    llm_error_display: &str,
) -> bool {
    let msg = format!("LLM error: {}", llm_error_display);
    warn!(agent_id = %agent_id, error = %msg, "Halting agent into Errored state");
    match db::set_agent_errored(pool, agent_id, &msg).await {
        Ok(true) => {
            events::emit(
                events_tx,
                SystemEvent::status_changed(agent_id, AgentStatus::Errored),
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

fn terminal_notice_detail(err: &ExecutorError) -> Option<String> {
    match err {
        ExecutorError::Llm(err) => Some(crate::executor::llm_retry::error_detail(err)),
        ExecutorError::StreamTruncated { .. } => {
            Some("stream ended without a completion event".to_string())
        }
        // The notice adds the full stop.
        ExecutorError::CodexSignedOut => Some(err.to_string().trim_end_matches('.').to_string()),
        _ => None,
    }
}

/// Serialize terminal notices and status writes against reconnect-time model
/// mutation. `None` means the old outcome became stale; `Some` carries whether
/// the terminal status write succeeded.
#[allow(clippy::too_many_arguments)]
pub async fn finalize_terminal_outcome_with_binding(
    pool: &SqlitePool,
    events_tx: &EventBus,
    workspace: &crate::config::WorkspaceConfig,
    interrupt_map: &crate::InterruptMap,
    agent_id: &str,
    dispatched_model: Option<&str>,
    dispatched_model_tier: Option<&str>,
    is_fork: bool,
    err: &ExecutorError,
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
    events_tx: &EventBus,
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
    pub events: EventBus,
    pub sandbox: Arc<SandboxPolicy>,
    pub protected_paths: Arc<ProtectedPaths>,
    pub client: Client,
    pub interrupt_map: InterruptMap,
    /// DB-overlaid tiers; settings writes propagate live, snapshot per dispatch.
    pub resolved_tiers: Arc<std::sync::RwLock<ResolvedTiers>>,
    pub credential_key: Arc<crate::credentials::CredentialKey>,
    pub mcp: crate::mcp::McpSupervisor,
    pub demos: crate::api::demos::DemoRegistry,
    pub watcher: crate::watcher::WatcherRuntime,
    /// Shared pause flag; when set the loop skips every per-tick step.
    pub dispatcher_control: Arc<std::sync::Mutex<crate::api::DispatcherControl>>,
    /// Live concurrency cap; settings writes (and the boot flag) land here.
    pub dispatcher_cap: Arc<std::sync::atomic::AtomicUsize>,
    pub provider_keys: Arc<std::sync::RwLock<crate::provider_keys::ProviderKeys>>,
    /// Shared with the resolver so the BYOK gate sees custom `api_key_env` models.
    pub models_overrides: Arc<std::sync::RwLock<crate::config::ModelOverridesMap>>,
    /// Per-model context overrides; settings writes propagate live, read per dispatch.
    pub model_context: Arc<std::sync::RwLock<crate::config::ModelContextOverrides>>,
    /// Discovered Anthropic models; refreshes propagate live, read per dispatch.
    pub discovered_models: Arc<std::sync::RwLock<crate::model_discovery::DiscoveredModels>>,
    /// Reloads keys and overrides another canvas wrote; checked every tick.
    pub user_store: crate::user_store_sync::UserStoreSync,
}

/// Dispatch slots this tick. Parked sync-`use_skill` callers are excluded
/// from the executing count — counting them would starve the forks that
/// resolve them (deadlock). Forks still count, preserving backpressure.
pub fn available_dispatch_slots(max_concurrent: usize, executing: usize, parked: usize) -> usize {
    max_concurrent.saturating_sub(executing.saturating_sub(parked))
}

/// This tick's dispatch batch: user-sent priority ignores the cap, the rest
/// fill `available_slots` in ready order (urgent-first from the query).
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

/// Shared handles every per-turn `ExecutorContext` is built from.
struct TurnDeps {
    pool: SqlitePool,
    config: Arc<Config>,
    events: EventBus,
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
    user_store: crate::user_store_sync::UserStoreSync,
    scout_tracker: crate::skills::scout::ScoutTracker,
    /// Resolved once: a prompt states it, so a failed read must not move it.
    uploads_dir: String,
    sync_parked: crate::skills::sync_wait::SyncParked,
    github_token_cache: crate::github_app::GithubTokenCache,
    /// What the dispatcher sleeps on between scans.
    work: Arc<Notify>,
}

/// Reads the live per-model overrides, so a settings write reaches the next turn.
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
        // One catalog lookup keeps effort and both limits on the same revision.
        let matched = crate::model_discovery::find_discovered_for_model(&discovered, &agent_model)
            .cloned()
            .into_iter()
            .collect();
        let effort = resolve_agent_binding_reasoning_effort(
            agent.reasoning_effort.as_deref(),
            agent.model.as_deref(),
            agent.model_tier.as_deref(),
            &agent_model,
            &tiers_snapshot,
            &matched,
        );
        let (context, output_override) =
            context_limits(&agent_model, &overrides, &matched, &turn.config.context);
        let cap = crate::model_discovery::seeded_max_output_tokens(&matched, &agent_model);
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
        uploads_dir: turn.uploads_dir.clone(),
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
        user_store: turn.user_store.clone(),
        scout_tracker: turn.scout_tracker.clone(),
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
        tokio::sync::watch::Receiver<Option<InterruptCause>>,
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

pub async fn run_dispatcher(deps: DispatcherDeps) {
    let (judges, _) = crate::executor::launch_classifiers(
        deps.client.clone(),
        deps.provider_keys.clone(),
        deps.models_overrides.clone(),
        deps.model_context.clone(),
        deps.discovered_models.clone(),
        deps.config.clone(),
        deps.resolved_tiers.clone(),
    );
    crate::approval::set_launch_judges(judges);
    let work = Arc::new(Notify::new());
    let turn_deps = TurnDeps {
        uploads_dir: canonicalize_uploads_dir(&deps.config.uploads.dir),
        pool: deps.pool,
        config: deps.config,
        events: deps.events,
        protected_paths: deps.protected_paths,
        client: deps.client,
        interrupt_map: deps.interrupt_map,
        credential_key: deps.credential_key,
        mcp: deps.mcp,
        demos: deps.demos,
        watcher: deps.watcher,
        provider_keys: deps.provider_keys,
        models_overrides: deps.models_overrides,
        model_context: deps.model_context,
        discovered_models: deps.discovered_models,
        user_store: deps.user_store.clone(),
        scout_tracker: crate::skills::scout::new_tracker(),
        sync_parked: crate::skills::sync_wait::Parked::waking(work.clone()),
        github_token_cache: crate::github_app::GithubTokenCache::new(),
        work: work.clone(),
    };
    let DispatcherDeps {
        sandbox,
        resolved_tiers,
        dispatcher_control,
        dispatcher_cap,
        user_store,
        ..
    } = deps;
    let poll_ms = turn_deps.config.dispatcher.poll_interval_ms;
    let poll_interval = Duration::from_millis(poll_ms);
    info!(
        "Dispatcher starting: poll={}ms, max_concurrent={}, default_model={}",
        poll_ms,
        dispatcher_cap.load(Ordering::Relaxed),
        resolved_tiers
            .read()
            .expect("tiers RwLock poisoned")
            .default_model,
    );

    // Subscribed before the first scan, so no wake-up is lost to startup.
    let wakeups = wakeup::forward(turn_deps.events.subscribe(), &work);
    let scan_gate = dispatcher_control.lock().unwrap().scan_gate.clone();
    let dispatch = async {
        let mut maintenance = maintenance::Maintenance::new();
        let mut maintain_at = Instant::now();
        let (mut scan_at, mut scanned_at) = (maintain_at, maintain_at);
        loop {
            if dispatcher_control.lock().unwrap().paused {
                let _ = tokio::time::timeout(poll_interval, work.notified()).await;
                scan_at = Instant::now();
                continue;
            }
            user_store.refresh().await;
            if Instant::now() >= maintain_at {
                let next = maintenance.tick(&turn_deps, &sandbox).await;
                maintain_at = Instant::now() + next;
            }
            if Instant::now() >= scan_at {
                let cap = dispatcher_cap.load(Ordering::Relaxed);
                let left_over = match scan_gate.try_lock() {
                    Ok(_gate) => dispatch_ready(&turn_deps, &sandbox, &resolved_tiers, cap).await,
                    Err(_) => true,
                };
                let polls = if left_over { 1 } else { FALLBACK_POLLS };
                scanned_at = Instant::now();
                scan_at = scanned_at + poll_interval * polls;
            }
            tokio::select! {
                _ = work.notified() => {
                    tokio::time::sleep_until(scanned_at + MIN_SCAN_GAP).await;
                    scan_at = Instant::now();
                }
                _ = tokio::time::sleep_until(maintain_at.min(scan_at)) => {}
            }
        }
    };
    tokio::join!(wakeups, dispatch);
}

/// Dispatches one batch of ready agents. True when some are left over, for
/// want of a slot, a failed claim or a recent stop, and need a rescan soon.
async fn dispatch_ready(
    turn_deps: &TurnDeps,
    sandbox: &Arc<SandboxPolicy>,
    resolved_tiers: &std::sync::RwLock<ResolvedTiers>,
    max_concurrent: usize,
) -> bool {
    let TurnDeps {
        pool,
        config,
        events,
        interrupt_map,
        sync_parked,
        work,
        ..
    } = turn_deps;
    let mut ready_agents = match db::list_ready_agent_candidates(pool).await {
        Ok(agents) => agents,
        Err(e) => {
            warn!("Error finding ready agents: {}", e);
            return true;
        }
    };
    let mut waiting = ready_agents.len();
    {
        // An idle agent whose turn channel is taken rests after a stop.
        let turns = interrupt_map.lock().unwrap();
        ready_agents.retain(|agent| !turns.contains_key(&agent.id));
    }
    if ready_agents.is_empty() {
        return waiting > 0;
    }

    let currently_executing = match db::count_executing_agents(pool).await {
        Ok(count) => count as usize,
        Err(e) => {
            warn!("Error counting executing agents: {}", e);
            0
        }
    };

    // Exclude parked sync-skill callers (see available_dispatch_slots).
    let parked = sync_parked.count();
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
    let batch = select_dispatch_batch(ready_agents, available_slots, |r| r.user_priority);
    if batch.is_empty() {
        debug!(
            "Max concurrent reached ({}/{}), {} agents waiting",
            currently_executing, max_concurrent, waiting
        );
        return true;
    }

    debug!(
        "Dispatching {} agent(s) (currently executing: {})",
        batch.len(),
        currently_executing
    );

    // Reserve controls before accepting a copied batch.
    for candidate in batch {
        let agent = match db::get_agent(pool, &candidate.id).await {
            Ok(Some(agent)) => agent,
            Ok(None) => continue,
            Err(error) => {
                warn!(agent_id = %candidate.id, %error, "Failed to hydrate selected ready agent");
                continue;
            }
        };
        if is_orphaned(pool, &agent).await {
            continue;
        }
        let (claim, interrupt_rx) = match claim_dispatch_turn(pool, interrupt_map, &agent.id).await
        {
            Ok(Some(turn)) => turn,
            Ok(None) => continue,
            Err(error) => {
                warn!(agent_id = %agent.id, %error, "Failed to claim agent messages");
                continue;
            }
        };
        events::emit(
            events,
            SystemEvent::status_changed(&agent.id, AgentStatus::Executing),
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
                    pool,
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
            turn_deps,
            &agent,
            tiers_snapshot,
            agent_sandbox,
            workspace_dir,
            shared_dir,
        );
        let agent_id = agent.id.clone();
        let handle = tokio::spawn(run_turn(ctx, agent, interrupt_rx, claim, work.clone()));
        tokio::spawn(guard_turn(
            handle,
            pool.clone(),
            events.clone(),
            interrupt_map.clone(),
            agent_id,
        ));
        waiting -= 1;
    }
    waiting > 0
}

/// Whether the cascade of its asker's death is about to terminate `agent`;
/// false after a while, so a fork that outlives a failed cascade is served.
async fn is_orphaned(pool: &SqlitePool, agent: &Agent) -> bool {
    let Some(ask) = agent.spawn_callback_id.as_deref() else {
        return false;
    };
    if !agent.auto_terminate_after_callback {
        return false;
    }
    let ask = db::get_callback(pool, ask).await.ok().flatten();
    ask.is_some_and(|ask| {
        let age = chrono::Utc::now().timestamp() - ask.resolved_at.unwrap_or(0);
        ask.fail_reason.as_deref() == Some("asker_terminated") && age < ORPHAN_REST_SECS
    })
}

/// Runs one claimed turn; true once its terminal or idle status is settled.
async fn run_turn(
    ctx: ExecutorContext,
    agent: Agent,
    interrupt_rx: tokio::sync::watch::Receiver<Option<InterruptCause>>,
    claim: db::DispatchClaim,
    work: Arc<Notify>,
) -> bool {
    let agent_id = agent.id.clone();
    let dispatched_model = agent.model.clone();
    let dispatched_model_tier = agent.model_tier.clone();
    let is_fork = agent.ephemeral_parent_id.is_some();

    let exec_result = ctx.execute_claimed(agent, interrupt_rx, claim).await;

    // Terminal outcomes publish their notice + status only after
    // winning the same boundary as reconnect-time model mutation.
    let terminal = match &exec_result {
        Err(error) => {
            finalize_terminal_outcome_with_binding(
                &ctx.pool,
                &ctx.events,
                &ctx.workspace_config,
                &ctx.interrupt_map,
                &agent_id,
                dispatched_model.as_deref(),
                dispatched_model_tier.as_deref(),
                is_fork,
                error,
            )
            .await
        }
        Ok(_) => None,
    };
    let stopped = crate::interrupt::terminal_signal_pending(&ctx.interrupt_map, &agent_id);
    ctx.interrupt_map.lock().unwrap().remove(&agent_id);
    if stopped {
        // Before the idle write: a scan may follow it at once.
        rest_after_stop(&ctx, &agent_id, work);
    }
    if let Some(halted) = terminal {
        return halted;
    }
    if let Err(e) = exec_result {
        warn!("Agent {} error: {}", agent_id, e);
    }

    // Only a mid-turn status (executing or reconnecting) flips;
    // a mid-turn terminate must not be clobbered.
    match db::transition_turn_end_to_idle(&ctx.pool, &agent_id).await {
        Ok(true) => {
            events::emit(
                &ctx.events,
                SystemEvent::status_changed(agent_id, AgentStatus::Idle),
            );
            true
        }
        Ok(false) => {
            debug!("Agent {} no longer mid-turn after turn", agent_id);
            true
        }
        Err(e) => {
            warn!("Failed to mark agent {} as idle: {}", agent_id, e);
            false
        }
    }
}

/// Takes the agent's turn channel for one poll interval, so that whoever
/// stopped it can clear its inbox before a queued message starts a turn.
fn rest_after_stop(ctx: &ExecutorContext, agent_id: &str, work: Arc<Notify>) {
    let (idle, _) = tokio::sync::watch::channel(None);
    crate::interrupt::install_turn_channel(&ctx.interrupt_map, agent_id, idle.clone());
    let interrupt_map = ctx.interrupt_map.clone();
    let agent_id = agent_id.to_string();
    let rest = Duration::from_millis(ctx.config.dispatcher.poll_interval_ms);
    tokio::spawn(async move {
        tokio::time::sleep(rest).await;
        crate::interrupt::remove_turn_channel(&interrupt_map, &agent_id, &idle);
        work.notify_one();
    });
}

/// Stores the notices that were queued after the turn's last append.
async fn append_late_notices(pool: &SqlitePool, events: &EventBus, agent_id: &str) {
    match db::append_queued_notices_if_idle(pool, agent_id).await {
        Ok(notices) => notices.iter().for_each(|(message, row)| {
            events.emit_history(agent_id, message, "system", row);
        }),
        Err(error) => warn!(agent_id, %error, "Queued notices wait for the next turn"),
    }
}

/// Resets a turn its worker never settled (e.g. a panic) so it can retry.
async fn guard_turn(
    handle: tokio::task::JoinHandle<bool>,
    pool: SqlitePool,
    events: EventBus,
    interrupt_map: InterruptMap,
    agent_id: String,
) {
    let settled = handle.await;
    let panicked = settled.is_err();
    if panicked {
        warn!("Agent {} panicked", agent_id);
        interrupt_map.lock().unwrap().remove(&agent_id);
    }
    if settled.unwrap_or(false) {
        return append_late_notices(&pool, &events, &agent_id).await;
    }
    warn!(
        "Agent {} not marked idle by worker (panicked={}), guard resetting",
        agent_id, panicked
    );
    for (attempt, delay_ms) in [100u64, 500, 2000].iter().enumerate() {
        tokio::time::sleep(Duration::from_millis(*delay_ms)).await;
        match db::transition_turn_end_to_idle(&pool, &agent_id).await {
            Ok(true) => {
                info!(
                    "Guard reset agent {} to idle (attempt {})",
                    agent_id,
                    attempt + 1
                );
                events::emit(
                    &events,
                    SystemEvent::status_changed(&agent_id, AgentStatus::Idle),
                );
                return append_late_notices(&pool, &events, &agent_id).await;
            }
            Ok(false) => {
                debug!(
                    "Agent {} no longer in Executing (already recovered or terminated)",
                    agent_id
                );
                return;
            }
            Err(e) => warn!(
                "Guard retry {} failed for agent {}: {}",
                attempt + 1,
                agent_id,
                e
            ),
        }
    }
    tracing::error!(
        "STUCK AGENT: {} remains in Executing after all recovery attempts",
        agent_id
    );
}

#[cfg(test)]
mod guard_tests {
    use super::*;

    #[tokio::test]
    async fn guard_resets_only_turns_their_worker_never_settled() {
        let pool = crate::test_support::pool().await;
        for (name, handle, reset, channel_left) in [
            (
                "panicked",
                tokio::spawn(async { panic!("turn") }),
                true,
                false,
            ),
            ("unsettled", tokio::spawn(async { false }), true, true),
            ("settled", tokio::spawn(async { true }), false, true),
        ] {
            let id = crate::test_support::agent(&pool, name).await.id;
            sqlx::query("UPDATE agents SET status = 'executing' WHERE id = ?")
                .bind(&id)
                .execute(&pool)
                .await
                .unwrap();
            let interrupts = InterruptMap::default();
            let (sender, _receiver) = tokio::sync::watch::channel(None);
            assert!(crate::interrupt::install_turn_channel(
                &interrupts,
                &id,
                sender
            ));
            let (events, mut seen) = EventBus::channel(4);

            guard_turn(handle, pool.clone(), events, interrupts.clone(), id.clone()).await;

            let status = db::get_agent(&pool, &id).await.unwrap().unwrap().status;
            let emitted: Vec<_> = std::iter::from_fn(|| seen.try_recv().ok())
                .map(|event| serde_json::to_value(event).unwrap())
                .collect();
            let idle = SystemEvent::status_changed(&id, AgentStatus::Idle);
            let (expected, events) = if reset {
                (AgentStatus::Idle, vec![serde_json::to_value(idle).unwrap()])
            } else {
                (AgentStatus::Executing, Vec::new())
            };
            assert_eq!(status, expected, "{name}");
            assert_eq!(emitted, events, "{name}");
            assert_eq!(
                interrupts.lock().unwrap().contains_key(&id),
                channel_left,
                "{name}"
            );
        }
    }

    #[tokio::test]
    async fn no_turn_leaves_a_notice_queued() {
        for panics in [false, true] {
            let pool = crate::test_support::pool().await;
            let id = crate::test_support::agent(&pool, "told").await.id;
            let (idle, busy) = (AgentStatus::Idle, AgentStatus::Executing);
            let started = db::transition_agent_status(&pool, &id, idle, busy).await;
            assert!(started.unwrap());
            let (events, _) = EventBus::channel(4);
            let tap = crate::test_support::tap(&events, &id).await;
            let kind = crate::prefix::NoticeKind::Identity;
            let post = crate::prefix::notice::post(&pool, &events, &id, kind, "a late notice");
            post.await.unwrap();
            let rows = db::get_history_messages(&pool, &id).await.unwrap();
            assert!(rows.is_empty(), "it waits for the turn");

            let (turn, ended) = (pool.clone(), id.clone());
            let handle = tokio::spawn(async move {
                assert!(!panics, "turn");
                let ended = db::transition_turn_end_to_idle(&turn, &ended).await;
                ended.unwrap()
            });
            guard_turn(handle, pool.clone(), events, Default::default(), id.clone()).await;
            let rows = db::get_history_messages(&pool, &id).await.unwrap();
            assert!(format!("{rows:?}").contains("a late notice"));
            let emitted = format!("{:?}", crate::test_support::queued(&tap));
            assert!(emitted.contains("a late notice"), "{emitted}");
        }
    }
}

#[cfg(test)]
mod tests;
