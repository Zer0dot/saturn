//! Dispatcher loop, per tick: fire due schedules, spawn watcher polls,
//! auto-terminate idle agents, dissolve idle workstreams, ping unfulfilled
//! callbacks, then dispatch ready agents up to max_concurrent (fire-and-forget).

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

/// Returns `Some(user-visible message)` when the error should halt the agent
/// into `Errored` (Llm and MissingProviderKey variants); `None` = mark idle.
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

/// Resolve a stored per-agent model alias to a genai-routable string;
/// `None`/`""` fall back to the tier default, else `Config::resolve_model`.
pub fn resolve_agent_model(stored: Option<&str>, config: &Config, tier_default: &str) -> String {
    match stored {
        Some(alias) if !alias.is_empty() => config.resolve_model(alias),
        _ => tier_default.to_string(),
    }
}

/// Per-agent reasoning-effort override wins (incl. explicit `"off"`);
/// `None`/`""` fall back to the global default.
pub fn resolve_agent_reasoning_effort(stored: Option<&str>, global_default: &str) -> String {
    match stored {
        Some(e) if !e.is_empty() => e.to_string(),
        _ => global_default.to_string(),
    }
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
    /// Watcher runtime — owns the in-flight set, spawns per-watcher poll tasks.
    pub watcher: crate::watcher::WatcherRuntime,
    /// Shared pause flag; when set the loop skips every per-tick step.
    pub dispatcher_control: Arc<std::sync::Mutex<crate::api::DispatcherControl>>,
    /// Shared BYOK provider keys, threaded into each turn's `ExecutorContext`.
    pub provider_keys: Arc<std::sync::RwLock<crate::provider_keys::ProviderKeys>>,
    /// `[models.X]` override map, shared with the resolver so the pre-LLM
    /// BYOK gate sees custom `api_key_env` models and doesn't false-halt them.
    pub models_overrides: Arc<std::sync::RwLock<crate::config::ModelOverridesMap>>,
}

/// Dispatch slots this tick. Parked sync-`use_skill` callers are excluded
/// from the executing count — counting them would starve the forks that
/// resolve them (deadlock). Forks still count, preserving backpressure.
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
        // Pause gate: skip every per-tick step; executing turns finish
        // naturally. In-memory only (no restart persistence).
        if dispatcher_control.lock().unwrap().paused {
            sleep(poll_interval).await;
            continue;
        }

        // Step 0: fire due schedules; ready-agent scan picks up the messages.
        if let Err(e) =
            crate::scheduler::tick(&pool, &events, &interrupt_map, &config.workspace).await
        {
            warn!("Scheduler tick failed: {}", e);
        }

        // Step 0.5: spawn watcher polls per-task; long HTTP calls won't block us.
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

        // Step 3: ping idle agents with unfulfilled callbacks
        let ping_interval = config.tools.callback_ping_interval_secs;
        match db::list_agents_needing_callback_ping(&pool, ping_interval).await {
            Ok(agents) if !agents.is_empty() => {
                for agent in agents {
                    debug!(
                        "Pinging agent with pending callbacks: {} ({})",
                        agent.title, agent.id
                    );
                    // Outbound context stops ping wording from urging a redo.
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
                    // Mark pinged so they don't refire until the interval elapses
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

        // Step 5: take a batch respecting max_concurrent
        let currently_executing = match db::count_executing_agents(&pool).await {
            Ok(count) => count as usize,
            Err(e) => {
                warn!("Error counting executing agents: {}", e);
                0
            }
        };

        // Exclude parked sync-skill callers (see available_dispatch_slots).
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

        // Step 6: atomic idle→executing transition prevents double-dispatch.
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
            let (interrupt_tx, interrupt_rx) =
                tokio::sync::watch::channel::<Option<crate::interrupt::InterruptCause>>(None);
            {
                interrupt_map
                    .lock()
                    .unwrap()
                    .insert(agent.id.clone(), interrupt_tx);
            }

            // Snapshot tiers; settings writes after this affect only the next turn.
            let tiers_snapshot = resolved_tiers
                .read()
                .expect("tiers RwLock poisoned")
                .clone();
            // Stored model is alias-shaped; resolve so genai gets a namespaced
            // adapter::model and the pre-LLM key gate can extract the adapter.
            let agent_model = resolve_agent_model(
                agent.model.as_deref(),
                &config,
                &tiers_snapshot.default_model,
            );
            // Per-agent override wins; genai no-ops for models that can't reason.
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

                let exec_result = ctx.execute(agent, interrupt_rx).await;

                // Remove interrupt channel before post-turn DB work so a late
                // signal can't hit a stale receiver.
                interrupt_map_worker.lock().unwrap().remove(&agent_id);

                // LLM error or BYOK gate: halt into Errored, skipping the idle flip — else
                // the dispatcher re-dispatches the same prompt forever, burning tokens.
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

                // Flip Executing→Idle only if still Executing — a mid-turn
                // terminate already moved it to Terminated; don't clobber that.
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
                        // Likely terminated mid-turn; set idle_set so guard skips it.
                        idle_set.store(true, Ordering::Release);
                        debug!(
                            "Agent {} no longer Executing after turn (likely terminated mid-turn)",
                            agent_id
                        );
                    }
                    Err(e) => warn!("Failed to mark agent {} as idle: {}", agent_id, e),
                }
            });

            // Guard task: if the worker panicked or never flipped idle, reset
            // Executing→Idle so the agent can be retried; no-op when idle_set.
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

        sleep(poll_interval).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_agent_model_with_alias_resolves_via_config() {
        // `kimi` must resolve to `openai::kimi-k2.6` before genai sees it, or
        // AdapterKind::from_model defaults to Ollama.
        let cfg = Config::default();
        let out = resolve_agent_model(Some("kimi"), &cfg, "default-fallback");
        assert_eq!(out, "openai::kimi-k2.6");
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
        // Canonicalizes relative → absolute. Uses `migrations/` (always present) as
        // a stable existing path since `data/uploads` may not exist yet.
        let out = canonicalize_uploads_dir("migrations");
        assert!(
            std::path::Path::new(&out).is_absolute(),
            "relative path should canonicalize to absolute, got {out}"
        );
        assert!(out.ends_with("migrations"), "got {out}");
    }

    #[test]
    fn canonicalize_uploads_dir_falls_back_on_missing_path() {
        // Nonexistent path falls back to as-configured (degraded, not catastrophic).
        let out = canonicalize_uploads_dir("/nonexistent/path/that/does/not/exist");
        assert_eq!(out, "/nonexistent/path/that/does/not/exist");
    }

    /// The WARN log is the only operator signal that the uploads dir didn't
    /// resolve; lock the emit so a future refactor can't demote it to `debug!`
    /// or drop it silently.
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
}
