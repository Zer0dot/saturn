//! The dispatcher is the heart of the system.
//!
//! It runs in a loop:
//! 0. Fire any due schedule triggers (scheduler tick)
//! 1. Auto-terminate idle agents (no inbox, no callbacks, timeout exceeded)
//! 2. Auto-dissolve idle workstreams
//! 3. Ping idle agents with unfulfilled callbacks (sends reminder message)
//! 4. Find agents ready to execute (idle + has message)
//! 5. Take a batch respecting max_concurrent limit
//! 6. Mark each as 'executing' and dispatch (fire-and-forget)
//! 7. Sleep, repeat

pub mod ping;

use crate::config::{Config, ResolvedTiers};
use crate::db::{self, Agent, AgentStatus, SqlitePool};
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

/// Routing logic: which `ExecutorError` variants should halt the agent into
/// `Errored` (vs. fall back to "agent finished, mark idle")? Pure function so
/// `tests/provider_keys.rs` can lock the BYOK case without driving a full
/// dispatcher loop.
///
/// Returns `Some(message)` (the operator/user-visible error string) when the
/// variant should halt; `None` otherwise. Today's halt-worthy variants:
/// - `Llm(_)` — genai error (rate limit, 5xx, auth failure).
/// - `MissingProviderKey { adapter }` — pre-LLM BYOK gate fired.
pub fn halt_message_for_error(err: &crate::executor::ExecutorError) -> Option<String> {
    match err {
        crate::executor::ExecutorError::Llm(llm_err) => Some(llm_err.to_string()),
        crate::executor::ExecutorError::MissingProviderKey { adapter } => Some(format!(
            "no provider key set for '{}' — visit /settings/provider-keys",
            adapter
        )),
        _ => None,
    }
}

/// Resolve a stored per-agent model alias to a genai-routable string for the
/// next dispatch turn. `None` and `Some("")` fall back to the tier-resolved
/// default; everything else passes through `Config::resolve_model`, which
/// covers built-in aliases (haiku/sonnet/opus/kimi), operator `[models.*]`
/// entries, and namespaced `adapter::model` strings (pass-through).
///
/// Pure function so unit tests can lock the contract without a full
/// dispatcher loop. Mirrors the same shape as `halt_message_for_error`.
pub fn resolve_agent_model(stored: Option<&str>, config: &Config, tier_default: &str) -> String {
    match stored {
        Some(alias) if !alias.is_empty() => config.resolve_model(alias),
        _ => tier_default.to_string(),
    }
}

/// Resolve the reasoning effort for a turn. `None`/`Some("")` (no per-agent
/// override) fall back to the global default; an explicit value (incl. `"off"`)
/// wins. The string is parsed to a genai effort in the executor; `"off"` leaves
/// thinking unset. Pure function so the precedence contract is unit-testable.
pub fn resolve_agent_reasoning_effort(stored: Option<&str>, global_default: &str) -> String {
    match stored {
        Some(e) if !e.is_empty() => e.to_string(),
        _ => global_default.to_string(),
    }
}

/// Canonicalize the configured uploads dir into an absolute path so the
/// system prompt's FILES block names a location the agent can `cd` to or
/// pass to `write_file` without guessing Saturn's working directory. Falls
/// back to the configured value (logging a WARN) if canonicalization fails
/// — the agent can still write there, the prompt is just less precise.
///
/// Saturn's startup `create_dir_all` (`main.rs`) means this should succeed
/// in practice whenever uploads are enabled.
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

/// Halt an agent into the Errored state after a genai error and emit the
/// AgentStatusChanged + AgentErrored SSE events. Returns true if the row
/// transitioned (so the caller can update the idle_set flag); false if the
/// status filter lost (agent was terminated mid-turn) or the UPDATE errored.
/// Extracted from the dispatcher's tokio::spawn body so it can be exercised
/// directly by `tests/genai_error_catch.rs`.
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

/// All process-wide handles the dispatcher needs. Grouped into a struct
/// because the dispatcher's argument list grew with every integration stream
/// (credentials, MCP supervisor, …) — passing 10 positional args invites
/// silent reordering bugs at the single call site in `main.rs`.
pub struct DispatcherDeps {
    pub pool: SqlitePool,
    pub config: Arc<Config>,
    pub events: broadcast::Sender<SystemEvent>,
    pub sandbox: Arc<SandboxPolicy>,
    pub protected_paths: Arc<ProtectedPaths>,
    pub client: Client,
    pub interrupt_map: InterruptMap,
    /// DB-overlaid tier mapping. `Arc<RwLock<…>>` so settings-API writes
    /// propagate without restart; snapshot once per dispatch.
    pub resolved_tiers: Arc<std::sync::RwLock<ResolvedTiers>>,
    pub credential_key: Arc<crate::credentials::CredentialKey>,
    pub mcp: crate::mcp::McpSupervisor,
    /// Watcher runtime — owns the in-memory `in_flight` set and spawns
    /// per-watcher poll tasks. Cheap to clone (Arc-wrapped internals).
    pub watcher: crate::watcher::WatcherRuntime,
    /// Shared pause flag (with `AppState`). When `paused == true`, the
    /// top-of-loop gate skips every per-tick step.
    pub dispatcher_control: Arc<std::sync::Mutex<crate::api::DispatcherControl>>,
    /// Shared BYOK provider keys (with `AppState`). Threaded into per-turn
    /// `ExecutorContext` so the pre-LLM gate + resolver have access without
    /// re-wiring around AppState.
    pub provider_keys: Arc<std::sync::RwLock<crate::provider_keys::ProviderKeys>>,
    /// `[models.X]` override map (genai-name → endpoint/env). Shared with
    /// the resolver so the executor's pre-LLM gate sees the same custom-
    /// model configuration — prevents false-halting agents whose model
    /// resolves to a BYOK-mapped adapter but is actually routed via a
    /// custom `api_key_env` (e.g. Moonshot-via-OpenAI + MOONSHOT_API_KEY).
    pub models_overrides: Arc<std::sync::RwLock<crate::config::ModelOverridesMap>>,
}

/// Dispatch slots available this tick. Parked synchronous-`use_skill` callers
/// are excluded from the executing count: they're sleeping on a fork, not
/// making LLM calls, so counting them would let enough concurrent sync skills
/// consume every slot and starve the very forks that resolve them — a
/// deadlock. Forks themselves still count, preserving backpressure on real
/// compute.
fn available_dispatch_slots(max_concurrent: usize, executing: usize, parked: usize) -> usize {
    max_concurrent.saturating_sub(executing.saturating_sub(parked))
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
        watcher,
        dispatcher_control,
        provider_keys,
        models_overrides,
    } = deps;
    // Skill-scout fire tracker — process-lifetime, in-memory (resets on
    // restart by design). Cloned into each ExecutorContext so the post-turn
    // hook can tick it and dispatch scouts.
    let scout_tracker = crate::skills::scout::new_tracker();
    // Frozen Level-1 SKILLS section, per agent — keeps the cached prompt prefix
    // stable across mid-conversation skill authoring. Same lifetime/sharing as
    // the scout tracker.
    let skills_prompt_cache = crate::skills::prompt_cache::new_cache();
    // Spawn-callback ids parked by blocking (synchronous) `use_skill` callers.
    // Subtracted from the executing count in the slot gate below so a parked
    // caller — sleeping on its fork, not making LLM calls — doesn't occupy a
    // concurrency slot its own fork needs to be dispatched into.
    let sync_parked = crate::skills::sync_wait::new_parked();
    // Canvas GitHub-App installation-token cache — process-lifetime, shared
    // across every agent turn so concurrent agents reuse one minted token.
    let github_token_cache = crate::github_app::GithubTokenCache::new();
    let poll_interval = Duration::from_millis(config.dispatcher.poll_interval_ms);
    info!(
        "Dispatcher starting: poll={}ms, max_concurrent={}, default_model={}",
        config.dispatcher.poll_interval_ms,
        config.dispatcher.max_concurrent,
        resolved_tiers
            .read()
            .expect("tiers RwLock poisoned")
            .default_model,
    );

    loop {
        // Operator pause gate: when set, skip every per-tick step — scheduler,
        // watcher, auto-terminate, pings, list_ready_agents/dispatch. Currently
        // executing agent tasks continue to their natural end; pause only
        // blocks new spawns + the canvas-level fabric. Flag flips via
        // `POST /dispatcher/pause` + `/resume`; in-memory only (no restart
        // persistence).
        if dispatcher_control.lock().unwrap().paused {
            sleep(poll_interval).await;
            continue;
        }

        // Step 0: Fire any due schedule triggers. Cheap query when no
        // schedules are due (partial index on integrations.next_fire_at);
        // when due, enqueues messages into target inboxes which the regular
        // ready-agent scan below picks up.
        if let Err(e) =
            crate::scheduler::tick(&pool, &events, &interrupt_map, &config.workspace).await
        {
            warn!("Scheduler tick failed: {}", e);
        }

        // Step 0.5: Spawn any due watcher polls. Like the scheduler tick
        // this returns fast — the actual `oneshot::run_oneshot` runs in
        // per-watcher tokio tasks so we don't block the dispatcher loop
        // on long-poll HTTP calls (Telegram's 25s `getUpdates`, etc.).
        if let Err(e) = watcher
            .tick(&pool, &events, &config, &sandbox, &credential_key)
            .await
        {
            warn!("Watcher tick failed: {}", e);
        }

        // Step 1: Auto-terminate idle agents
        match db::list_agents_for_termination(&pool, config.dispatcher.idle_timeout_secs).await {
            Ok(agents) if !agents.is_empty() => {
                for agent in agents {
                    info!(
                        "Auto-terminating idle agent: {} ({})",
                        agent.title, agent.id
                    );
                    match crate::lifecycle::terminate(
                        &pool,
                        &events,
                        &config.workspace,
                        &interrupt_map,
                        &agent.id,
                        "expired",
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

        // Step 2: Auto-dissolve idle workstreams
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

        // Step 3: Ping idle agents with unfulfilled callbacks (two-phase timing)
        let ping_interval = config.tools.callback_ping_interval_secs;
        match db::list_agents_needing_callback_ping(&pool, ping_interval).await {
            Ok(agents) if !agents.is_empty() => {
                for agent in agents {
                    debug!(
                        "Pinging agent with pending callbacks: {} ({})",
                        agent.title, agent.id
                    );
                    // Inbound obligations (what this agent owes) + outbound pending
                    // (what this agent is waiting on). The ping text differs based
                    // on whether outbound work is in flight: if it is, we teach the
                    // status-update pattern so the agent doesn't redo delegated work.
                    let inbound = db::get_pending_callback_details(&pool, &agent.id, ping_interval)
                        .await
                        .unwrap_or_default();
                    let outbound = db::list_outbound_pending_callbacks(&pool, &agent.id)
                        .await
                        .unwrap_or_default();
                    let callback_ids: Vec<String> =
                        inbound.iter().map(|(id, _, _)| id.clone()).collect();
                    let payload = ping::build_ping_payload(
                        &inbound,
                        &outbound,
                        chrono::Utc::now().timestamp(),
                    );
                    let sender = db::MessageSender::System;
                    match db::create_message(
                        &pool,
                        &sender,
                        &agent.id,
                        db::MessageType::System,
                        None, // workstream
                        &payload,
                        None, // callback_id
                        None, // attachments
                    )
                    .await
                    {
                        Ok(msg) => {
                            events::emit(
                                &events,
                                SystemEvent::MessageSent {
                                    id: msg.id,
                                    sender: sender.clone(),
                                    to: agent.id.clone(),
                                    msg_type: "system".to_string(),
                                    payload: msg.payload,
                                    created_at: msg.created_at,
                                    workstream: None,
                                    attachments: vec![],
                                },
                            );
                        }
                        Err(e) => {
                            warn!("Failed to ping agent {}: {}", agent.id, e);
                        }
                    }
                    // Mark the pinged callbacks so they won't fire again until the interval elapses
                    if !callback_ids.is_empty() {
                        if let Err(e) = db::mark_callbacks_pinged(&pool, &callback_ids).await {
                            warn!("Failed to mark callbacks as pinged: {}", e);
                        }
                    }
                }
            }
            Err(e) => warn!("Error finding agents needing ping: {}", e),
            _ => {}
        }

        // Step 4: Find agents ready to execute
        let ready_agents = match db::list_ready_agents(&pool).await {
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

        // Step 5: Check how many are currently executing and take a batch
        // respecting max_concurrent
        let currently_executing = match db::count_executing_agents(&pool).await {
            Ok(count) => count as usize,
            Err(e) => {
                warn!("Error counting executing agents: {}", e);
                0
            }
        };

        // Exclude parked sync-skill callers from the effective concurrency:
        // they're awaiting a fork, not computing (see available_dispatch_slots).
        let parked = sync_parked.lock().unwrap().len();
        let available_slots = available_dispatch_slots(
            config.dispatcher.max_concurrent,
            currently_executing,
            parked,
        );
        if parked > 0 {
            debug!(
                raw_executing = currently_executing,
                parked,
                available_slots,
                max_concurrent = config.dispatcher.max_concurrent,
                "Dispatch slots adjusted for parked sync-skill callers"
            );
        }
        if available_slots == 0 {
            debug!(
                "Max concurrent reached ({}/{}), {} agents waiting",
                currently_executing,
                config.dispatcher.max_concurrent,
                ready_agents.len()
            );
            sleep(poll_interval).await;
            continue;
        }

        let batch: Vec<Agent> = ready_agents.into_iter().take(available_slots).collect();

        debug!(
            "Dispatching {} agent(s) (currently executing: {})",
            batch.len(),
            currently_executing
        );

        // Step 6: Atomically mark as executing then dispatch.
        // Use transition_agent_status (idle→executing) to prevent double-dispatch.
        for agent in batch {
            match db::transition_agent_status(
                &pool,
                &agent.id,
                AgentStatus::Idle,
                AgentStatus::Executing,
            )
            .await
            {
                Ok(false) => {
                    debug!("Agent {} already transitioned, skipping", agent.id);
                    continue;
                }
                Err(e) => {
                    warn!("Failed to mark agent {} as executing: {}", agent.id, e);
                    continue;
                }
                Ok(true) => {
                    events::emit(
                        &events,
                        SystemEvent::AgentStatusChanged {
                            id: agent.id.clone(),
                            status: "executing".to_string(),
                        },
                    );
                }
            }
            // Create interrupt channel for this agent
            let (interrupt_tx, interrupt_rx) =
                tokio::sync::watch::channel::<Option<crate::interrupt::InterruptCause>>(None);
            {
                interrupt_map
                    .lock()
                    .unwrap()
                    .insert(agent.id.clone(), interrupt_tx);
            }

            // Snapshot tier resolution under the read lock — settings writes
            // after this point won't affect the current turn, only the next.
            let tiers_snapshot = resolved_tiers
                .read()
                .expect("tiers RwLock poisoned")
                .clone();
            // Per-agent `model` storage is alias-shaped (matches the tier
            // path's verbatim storage). Resolve here so genai sees a fully
            // namespaced `adapter::model` string and the executor's pre-LLM
            // provider-key gate can extract the adapter cleanly. Operator
            // `[models.*]` edits propagate to existing agents on next turn.
            let agent_model = resolve_agent_model(
                agent.model.as_deref(),
                &config,
                &tiers_snapshot.default_model,
            );
            // Per-agent override wins; otherwise the global default. Passed to
            // genai unconditionally — it no-ops for models that can't reason.
            let agent_reasoning_effort = resolve_agent_reasoning_effort(
                agent.reasoning_effort.as_deref(),
                &tiers_snapshot.reasoning_effort,
            );

            // Compute per-agent workspace directory and sandbox
            let (workspace_dir, shared_dir, agent_sandbox) = if config.workspace.enabled {
                let dir = PathBuf::from(&config.workspace.root)
                    .join("agents")
                    .join(&agent.id);
                if !dir.exists() {
                    if let Err(e) = crate::workspace::ensure_agent_owned_dir(
                        &dir,
                        config.tools.bash.user.as_deref(),
                    ) {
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

            let ctx = ExecutorContext {
                pool: pool.clone(),
                model: Arc::new(agent_model),
                reasoning_effort: Arc::new(agent_reasoning_effort),
                tools_config: config.tools.clone(),
                workspace_config: config.workspace.clone(),
                limits_config: config.limits.clone(),
                skills_config: config.skills.clone(),
                mcp_config: config.mcp.clone(),
                api_config: config.api.clone(),
                context_config: config.context.clone(),
                uploads_dir: canonicalize_uploads_dir(&config.uploads.dir),
                events: events.clone(),
                sandbox: agent_sandbox,
                protected_paths: protected_paths.clone(),
                client: client.clone(),
                resolved_tiers: Arc::new(tiers_snapshot.clone()),
                workspace_dir,
                shared_dir,
                credential_key: credential_key.clone(),
                mcp: mcp.clone(),
                interrupt_map: interrupt_map.clone(),
                provider_keys: provider_keys.clone(),
                models_overrides: models_overrides.clone(),
                scout_tracker: scout_tracker.clone(),
                skills_prompt_cache: skills_prompt_cache.clone(),
                sync_parked: sync_parked.clone(),
                watcher_runtime: watcher.clone(),
                github_config: config.github.clone(),
                github_token_cache: github_token_cache.clone(),
            };
            let agent_id_guard = agent.id.clone();
            let pool_guard = pool.clone();
            let interrupt_map_worker = interrupt_map.clone();
            let interrupt_map_guard = interrupt_map.clone();

            let idle_set = Arc::new(AtomicBool::new(false));
            let idle_set_guard = idle_set.clone();

            let handle = tokio::spawn(async move {
                let agent_id = agent.id.clone();

                // Run the agent (calls LLM, executes tools)
                let exec_result = ctx.execute(agent, interrupt_rx).await;

                // Remove interrupt channel before any post-turn DB work so a
                // later signal can't race against a stale receiver.
                interrupt_map_worker.lock().unwrap().remove(&agent_id);

                // genai error OR pre-LLM BYOK gate fired: halt into the
                // Errored state and skip the Executing→Idle flip. Without
                // this branch the dispatcher would silently re-dispatch
                // the same prompt forever, burning tokens on every retry.
                // The `MissingProviderKey` variant routes through the same
                // halt path so UX matches a real auth failure — agent goes
                // Errored, `/agents/:id/retry` clears it after the operator
                // sets the key via /api/v1/provider-keys.
                if let Err(ref e) = exec_result {
                    if let Some(msg) = halt_message_for_error(e) {
                        if halt_agent_on_llm_error(&ctx.pool, &ctx.events, &agent_id, &msg).await {
                            idle_set.store(true, Ordering::Release);
                        }
                        return;
                    }
                }

                if let Err(e) = exec_result {
                    warn!("Agent {} error: {}", agent_id, e);
                }

                // Mark as idle (ready for next message) — only if the
                // agent is still Executing. If it was terminated mid-turn
                // (via POST /agents/:id/terminate), the terminate handler
                // already transitioned it to Terminated and emitted its
                // own event; we must not clobber that back to Idle.
                match db::transition_agent_status(
                    &ctx.pool,
                    &agent_id,
                    AgentStatus::Executing,
                    AgentStatus::Idle,
                )
                .await
                {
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
                        // Agent is no longer Executing — most likely terminated
                        // during the turn. Leave it alone; mark idle_set so the
                        // guard task doesn't try to reset it.
                        idle_set.store(true, Ordering::Release);
                        debug!(
                            "Agent {} no longer Executing after turn (likely terminated mid-turn)",
                            agent_id
                        );
                    }
                    Err(e) => warn!("Failed to mark agent {} as idle: {}", agent_id, e),
                }
            });

            // Guard task: runs after the executor future completes (or panics).
            // If the executor panicked, marks the agent idle so it can be retried.
            // If it completed normally but the post-turn idle transition was already
            // done inside the executor task, `idle_set` is true and the guard is a no-op.
            let guard_events = events.clone();
            tokio::spawn(async move {
                let panicked = handle.await.is_err();
                if panicked {
                    warn!("Agent {} panicked", agent_id_guard);
                    // Cleanup interrupt channel on panic
                    interrupt_map_guard.lock().unwrap().remove(&agent_id_guard);
                }
                if !idle_set_guard.load(Ordering::Acquire) {
                    warn!(
                        "Agent {} not marked idle by worker (panicked={}), guard resetting",
                        agent_id_guard, panicked
                    );
                    for (attempt, delay_ms) in [100u64, 500, 2000].iter().enumerate() {
                        tokio::time::sleep(Duration::from_millis(*delay_ms)).await;
                        match db::transition_agent_status(
                            &pool_guard,
                            &agent_id_guard,
                            AgentStatus::Executing,
                            AgentStatus::Idle,
                        )
                        .await
                        {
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

        // Brief pause before next tick to avoid busy-spinning
        sleep(poll_interval).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_agent_model_with_alias_resolves_via_config() {
        // Locks the visualizer-reported bug: bare alias `kimi` MUST resolve to
        // `openai::kimi-k2.6` before genai sees it. Pre-fix the per-agent path
        // passed `kimi` raw and AdapterKind::from_model defaulted to Ollama.
        let cfg = Config::default();
        let out = resolve_agent_model(Some("kimi"), &cfg, "default-fallback");
        assert_eq!(out, "openai::kimi-k2.6");
    }

    #[test]
    fn parked_sync_callers_do_not_consume_dispatch_slots() {
        // The deadlock fix: a caller blocked on a synchronous skill stays
        // `executing` but must not occupy a slot its own fork needs.
        // No parking → normal accounting.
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
    fn resolve_agent_reasoning_effort_override_wins() {
        assert_eq!(
            resolve_agent_reasoning_effort(Some("high"), "medium"),
            "high"
        );
    }

    #[test]
    fn resolve_agent_reasoning_effort_none_falls_back_to_global() {
        assert_eq!(resolve_agent_reasoning_effort(None, "medium"), "medium");
        assert_eq!(resolve_agent_reasoning_effort(Some(""), "low"), "low");
    }

    #[test]
    fn resolve_agent_reasoning_effort_explicit_off_beats_global() {
        // An explicit "off" override must defeat a non-off global default.
        assert_eq!(resolve_agent_reasoning_effort(Some("off"), "high"), "off");
    }

    #[test]
    fn canonicalize_uploads_dir_resolves_relative_to_absolute() {
        // Existing relative path canonicalizes to absolute. Use the project's
        // own `migrations/` dir as a stable existing path — `data/uploads` may
        // or may not exist depending on whether the dev has run Saturn yet.
        let out = canonicalize_uploads_dir("migrations");
        assert!(
            std::path::Path::new(&out).is_absolute(),
            "relative path should canonicalize to absolute, got {out}"
        );
        assert!(out.ends_with("migrations"), "got {out}");
    }

    #[test]
    fn canonicalize_uploads_dir_falls_back_on_missing_path() {
        // Nonexistent path → fallback to as-configured. The agent will still
        // write to whatever path the prompt names, even if it's relative;
        // this is degraded but not catastrophic. (The companion
        // `*_emits_warn_on_fallback` test below pins the diagnostic log line.)
        let out = canonicalize_uploads_dir("/nonexistent/path/that/does/not/exist");
        assert_eq!(out, "/nonexistent/path/that/does/not/exist");
    }

    /// The WARN log on canonicalize failure is the only operator signal that
    /// their deployment's uploads dir doesn't resolve — without it, agents
    /// just write to the configured (possibly relative) path and operators
    /// have no breadcrumb. Lock the emit so a future refactor that demotes it
    /// to `debug!` or drops it entirely fails here.
    #[test]
    fn canonicalize_uploads_dir_emits_warn_on_fallback() {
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

        let _ = canonicalize_uploads_dir("/nonexistent/canonicalize-warn-test");

        drop(guard);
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
        // Use a tempdir so the path is deterministic and isolated from any
        // host-specific `/tmp` symlink (macOS routes `/tmp` → `/private/tmp`).
        // Canonicalize the expected value too so the comparison is stable
        // platform-to-platform: assert canonical-to-canonical equality.
        let tmp = tempfile::tempdir().expect("create tempdir");
        let expected = std::fs::canonicalize(tmp.path())
            .expect("canonicalize tempdir")
            .display()
            .to_string();
        let out = canonicalize_uploads_dir(tmp.path().to_str().expect("utf-8 path"));
        assert_eq!(out, expected);
    }
}
