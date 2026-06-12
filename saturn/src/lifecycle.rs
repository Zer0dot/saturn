//! Shared agent-termination path.
//!
//! Used by both the HTTP `POST /agents/:id/terminate` endpoint and the
//! auto-termination triggered when an ephemeral agent fulfills its spawn
//! callback. Fails pending obligations (cascades CallbackFailed to children
//! that were awaiting this agent), fails any user-facing callbacks this agent
//! was waiting on, atomically transitions status to Terminated, cleans up the
//! per-agent workspace, and emits AgentTerminated.

use crate::config::WorkspaceConfig;
use crate::db::{self, AgentStatus};
use crate::events::{self, SystemEvent};
use crate::interrupt::InterruptCause;
use crate::InterruptMap;
use sqlx::SqlitePool;
use tokio::sync::broadcast;
use tracing::warn;

pub struct TerminateOutcome {
    /// True if this call transitioned the agent to Terminated. False if the
    /// agent was already terminated (in which case no events are emitted).
    pub transitioned: bool,
    /// Callbacks this agent was obliged to fulfill; each was marked failed
    /// with reason `responder_terminated`.
    pub obligations_failed: usize,
    /// User-facing callbacks the agent was awaiting; each was marked failed
    /// with reason `asker_terminated`.
    pub user_callbacks_failed: usize,
    /// Agent-targeted callbacks this agent was awaiting (from=self, to=other agent).
    /// Only populated when the dying agent is ephemeral — this is the downward
    /// cascade trigger for nested ephemeral forks. Each callback's `to_agent`
    /// is fed to `maybe_auto_terminate_after_callback` so downstream forks
    /// unwind without orphans. Always 0 for persistent agents.
    pub outgoing_asks_failed: usize,
}

/// Shared per-callback core of the `fail_*_and_emit` paths: emits
/// `CallbackFailed`, then — when `cascade` carries a target — fires the
/// `auto_terminate_after_callback` hook for it, warning (not failing) on
/// cascade errors so one bad fork can't abort the rest of the teardown.
/// `cascade` bundles the workspace + interrupt-map context with the target
/// agent id because the user-callback path has neither a cascade nor access
/// to that context.
///
/// Box::pin breaks the cycle in the async-fn type graph (terminate →
/// fail_*_and_emit → maybe_auto_terminate_after_callback → terminate).
async fn emit_callback_failed_and_cascade(
    pool: &SqlitePool,
    events_tx: &broadcast::Sender<SystemEvent>,
    callback_id: &str,
    reason: &str,
    cascade: Option<(&WorkspaceConfig, &InterruptMap, &str)>,
) {
    events::emit(
        events_tx,
        SystemEvent::CallbackFailed {
            id: callback_id.to_string(),
            reason: reason.to_string(),
        },
    );
    if let Some((workspace, interrupt_map, target)) = cascade {
        if let Err(e) = Box::pin(maybe_auto_terminate_after_callback(
            pool,
            events_tx,
            workspace,
            interrupt_map,
            target,
            callback_id,
        ))
        .await
        {
            warn!(
                "Cascade auto-terminate failed for {} on callback {}: {}",
                target, callback_id, e
            );
        }
    }
}

async fn fail_obligations_and_emit(
    pool: &SqlitePool,
    events_tx: &broadcast::Sender<SystemEvent>,
    workspace: &WorkspaceConfig,
    interrupt_map: &InterruptMap,
    agent_id: &str,
    reason: db::ObligationFailReason,
) -> Result<usize, sqlx::Error> {
    let obligations = db::fail_pending_obligations(pool, agent_id, reason).await?;
    for cb in &obligations {
        // Cascade auto-termination to agent-askers whose spawn_callback is
        // this just-failed callback. Without this hook, an ephemeral fork
        // waiting for the responder's answer lingers Idle until its
        // idle_timeout — fine for persistent agents (they survive the
        // failure and process the `callback_failed` inbox message normally),
        // but ephemeral forks have nothing else to do. The hook is a
        // no-op for agents without `auto_terminate_after_callback` set or
        // whose spawn_callback doesn't match this id, so it's safe to fire
        // unconditionally for every agent-asker.
        let cascade = match &cb.asker {
            db::MessageSender::Agent(asker_agent) => {
                Some((workspace, interrupt_map, asker_agent.as_str()))
            }
            _ => None,
        };
        emit_callback_failed_and_cascade(pool, events_tx, &cb.id, reason.as_str(), cascade).await;

        // User-asker callbacks also need a `UserCallbackFailed` SSE so the
        // asking user's UI can clear the pending question. `fail_pending_obligations`
        // skips the inbox-message-insert for these (users have no inbox); SSE
        // is the only delivery channel. Agent/system askers don't need a
        // second event (the agent's inbox already got a `callback_failed`
        // message; system askers have nothing listening).
        if let db::MessageSender::User(asker_user) = &cb.asker {
            events::emit(
                events_tx,
                SystemEvent::UserCallbackFailed {
                    callback_id: cb.id.clone(),
                    user_id: asker_user.clone(),
                    reason: reason.as_str().to_string(),
                },
            );
        }
    }
    Ok(obligations.len())
}

pub(crate) async fn fail_user_callbacks_and_emit(
    pool: &SqlitePool,
    events_tx: &broadcast::Sender<SystemEvent>,
    agent_id: &str,
) -> usize {
    match db::fail_awaiting_user_callbacks(pool, agent_id).await {
        Ok(failed_ids) => {
            for cb_id in &failed_ids {
                emit_callback_failed_and_cascade(pool, events_tx, cb_id, "asker_terminated", None)
                    .await;
            }
            failed_ids.len()
        }
        Err(e) => {
            warn!(
                "Failed to cancel user-facing callbacks for {}: {}",
                agent_id, e
            );
            0
        }
    }
}

/// Downward-cascade step for ephemeral agents. Fails callbacks where the dying
/// agent was the asker (agent-asker rows matching the dying agent's id), emits
/// `CallbackFailed` events, and fires the `auto_terminate_after_callback` hook
/// for each callback's `to_agent` — which is how a chain of nested ephemeral
/// forks unwinds.
///
/// Only called from `terminate` when the dying agent is ephemeral
/// (`ephemeral_parent_id IS NOT NULL`). For persistent agents, outgoing asks
/// are left pending — the responder can still answer (the response message
/// just lands in the now-terminated asker's inbox).
///
/// **Async recursion**: this function calls `maybe_auto_terminate_after_callback`
/// which calls `terminate` which calls this function for the next-deeper fork.
/// The recursive call is `Box::pin`-wrapped to bound the future size; depth is
/// bounded by the actual ephemeral chain depth (in practice 2-3 hops).
pub(crate) async fn fail_outgoing_asks_and_emit(
    pool: &SqlitePool,
    events_tx: &broadcast::Sender<SystemEvent>,
    workspace: &WorkspaceConfig,
    interrupt_map: &InterruptMap,
    agent_id: &str,
) -> Result<usize, sqlx::Error> {
    let failed = db::fail_outgoing_asks(pool, agent_id).await?;
    for cb in &failed {
        let cascade = cb
            .to_agent
            .as_deref()
            .map(|to| (workspace, interrupt_map, to));
        emit_callback_failed_and_cascade(pool, events_tx, &cb.id, "asker_terminated", cascade)
            .await;
    }
    Ok(failed.len())
}

async fn cleanup_workspace_and_emit_terminated(
    events_tx: &broadcast::Sender<SystemEvent>,
    workspace: &WorkspaceConfig,
    agent_id: &str,
    reason: &str,
) {
    // Emit BEFORE the workspace cleanup awaits. `terminate` signaled the
    // interrupt watch immediately before calling this function; when the
    // caller is the executor's tool loop (auto-terminate-after-callback path
    // via `send_message`), the `tokio::select!` racing `interrupt_rx.changed()`
    // will drop this future at the first `.await` below. The two
    // `events::emit` calls are synchronous (`broadcast::Sender::send`), so
    // putting them above the workspace cleanup guarantees they land in the
    // broadcast channel before any yield point — otherwise the SSE clients
    // never learn the agent terminated and render it as "executing" forever.
    // Orphaned workspace dirs on cancellation are an acceptable lesser harm.
    //
    // Also: `transition_agent_status` writes the DB row but doesn't broadcast,
    // and the dispatcher's post-turn Executing→Idle attempt fails silently
    // once the row is already Terminated — so without these events,
    // persistent-agent UIs render forever-stuck in their last-seen
    // pre-terminate status.
    events::emit(
        events_tx,
        SystemEvent::AgentStatusChanged {
            id: agent_id.to_string(),
            status: AgentStatus::Terminated.as_str().to_string(),
        },
    );

    events::emit(
        events_tx,
        SystemEvent::AgentTerminated {
            id: agent_id.to_string(),
            reason: reason.to_string(),
        },
    );

    if workspace.enabled {
        let agent_dir = std::path::PathBuf::from(&workspace.root)
            .join("agents")
            .join(agent_id);
        if agent_dir.exists() {
            let _ = tokio::process::Command::new("git")
                .args(["worktree", "remove", "--force"])
                .arg(&agent_dir)
                .output()
                .await;
            if let Err(e) = tokio::fs::remove_dir_all(&agent_dir).await {
                warn!("Failed to clean up workspace for {}: {}", agent_id, e);
            }
        }
    }
}

/// Terminate an agent. The `cause` is propagated to the executor's interrupt
/// channel so the history framing for any mid-turn LLM round matches *why*
/// the agent is being torn down. Always signals `InterruptCause::Terminated`
/// on the agent's interrupt channel — the executor uses that to halt any
/// in-flight LLM round without writing a misleading "[Turn ..." entry into
/// the (now-final) history. The `reason` is the granular wire string carried
/// on the `AgentTerminated` SSE event ("forced", "expired",
/// "ephemeral_completed", "ephemeral_setup_failed").
pub async fn terminate(
    pool: &SqlitePool,
    events_tx: &broadcast::Sender<SystemEvent>,
    workspace: &WorkspaceConfig,
    interrupt_map: &InterruptMap,
    agent_id: &str,
    reason: &str,
) -> Result<TerminateOutcome, sqlx::Error> {
    let is_ephemeral = db::get_agent(pool, agent_id)
        .await?
        .is_some_and(|a| a.ephemeral_parent_id.is_some());

    let obligations_failed = fail_obligations_and_emit(
        pool,
        events_tx,
        workspace,
        interrupt_map,
        agent_id,
        db::ObligationFailReason::Terminated,
    )
    .await?;
    let user_callbacks_failed = fail_user_callbacks_and_emit(pool, events_tx, agent_id).await;
    let outgoing_asks_failed = if is_ephemeral {
        fail_outgoing_asks_and_emit(pool, events_tx, workspace, interrupt_map, agent_id)
            .await
            .unwrap_or(0)
    } else {
        0
    };

    // A forced terminate must succeed from any non-terminated status (idle,
    // executing, or errored), so it isn't pinned to a specific `from`.
    let transitioned = db::force_terminate_agent(pool, agent_id).await?;

    if !transitioned {
        return Ok(TerminateOutcome {
            transitioned: false,
            obligations_failed,
            user_callbacks_failed,
            outgoing_asks_failed,
        });
    }

    crate::interrupt::signal(interrupt_map, agent_id, InterruptCause::Terminated);
    cleanup_workspace_and_emit_terminated(events_tx, workspace, agent_id, reason).await;

    Ok(TerminateOutcome {
        transitioned: true,
        obligations_failed,
        user_callbacks_failed,
        outgoing_asks_failed,
    })
}

/// Outcome of `stop_agent`. Mirrors `TerminateOutcome` but the agent stays
/// alive — only obligations are failed (with reason `responder_stopped`) and
/// the interrupt channel is signaled so any mid-turn LLM round yields.
#[derive(Debug)]
pub struct StopOutcome {
    /// Whether the agent was in `Executing` status when stop fired. Visualizer
    /// uses this to decide whether to expect a follow-on `agent.interrupted`
    /// event.
    pub was_executing: bool,
    /// Callbacks this agent was obliged to fulfill; each was marked failed
    /// with reason `responder_stopped`.
    pub obligations_failed: usize,
}

/// Halt a single agent's current activity without terminating it. Fails this
/// agent's pending inbound obligations (so askers — agents/users/ephemeral
/// forks — get unblocked instead of waiting on a halted responder), signals
/// the interrupt channel so any mid-turn LLM round yields with a
/// `[Turn stopped by operator...]` history entry, and emits `AgentStopped`.
///
/// Does NOT transition status — `post_turn_cleanup` flips Executing→Idle
/// naturally when the interrupted turn returns. Does NOT clean up the
/// workspace. Does NOT fail this agent's outgoing asks (other agents'
/// obligations to this one stay valid; their response just lands in this
/// agent's inbox for later).
///
/// Returns `Err(StopError::AlreadyTerminated)` when the target is terminated;
/// the API handler maps that to a 409. A missing agent returns
/// `Err(StopError::NotFound)` → 404.
pub async fn stop_agent(
    pool: &SqlitePool,
    events_tx: &broadcast::Sender<SystemEvent>,
    workspace: &WorkspaceConfig,
    interrupt_map: &InterruptMap,
    agent_id: &str,
) -> Result<StopOutcome, StopError> {
    let agent = match db::get_agent(pool, agent_id).await? {
        Some(a) => a,
        None => return Err(StopError::NotFound),
    };
    if agent.status == AgentStatus::Terminated {
        return Err(StopError::AlreadyTerminated);
    }

    let was_executing = agent.status == AgentStatus::Executing;

    let obligations_failed = fail_obligations_and_emit(
        pool,
        events_tx,
        workspace,
        interrupt_map,
        agent_id,
        db::ObligationFailReason::Stopped,
    )
    .await?;

    crate::interrupt::signal(
        interrupt_map,
        agent_id,
        crate::interrupt::InterruptCause::OperatorStop,
    );

    events::emit(
        events_tx,
        SystemEvent::AgentStopped {
            id: agent_id.to_string(),
            was_executing,
        },
    );

    Ok(StopOutcome {
        was_executing,
        obligations_failed,
    })
}

/// Errors returned by [`stop_agent`]. The HTTP layer maps these to status codes.
#[derive(Debug)]
pub enum StopError {
    NotFound,
    AlreadyTerminated,
    Db(sqlx::Error),
}

impl From<sqlx::Error> for StopError {
    fn from(e: sqlx::Error) -> Self {
        Self::Db(e)
    }
}

impl std::fmt::Display for StopError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound => write!(f, "agent not found"),
            Self::AlreadyTerminated => write!(f, "agent already terminated"),
            Self::Db(e) => write!(f, "db error: {}", e),
        }
    }
}

impl std::error::Error for StopError {}

/// Called after an agent fulfills a callback. If that agent was spawned with
/// `auto_terminate_after_callback=true` and the callback being fulfilled is
/// the one created at its spawn, terminate the agent. No-op otherwise.
/// Returns true if termination was triggered.
pub async fn maybe_auto_terminate_after_callback(
    pool: &SqlitePool,
    events_tx: &broadcast::Sender<SystemEvent>,
    workspace: &WorkspaceConfig,
    interrupt_map: &InterruptMap,
    agent_id: &str,
    fulfilled_callback_id: &str,
) -> Result<bool, sqlx::Error> {
    let Some(agent) = db::get_agent(pool, agent_id).await? else {
        return Ok(false);
    };
    if !agent.auto_terminate_after_callback {
        return Ok(false);
    }
    if agent.spawn_callback_id.as_deref() != Some(fulfilled_callback_id) {
        return Ok(false);
    }
    let outcome = terminate(
        pool,
        events_tx,
        workspace,
        interrupt_map,
        agent_id,
        "ephemeral_completed",
    )
    .await?;
    Ok(outcome.transitioned)
}
