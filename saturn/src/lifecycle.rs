//! Shared agent-termination path.
//!
//! Used by the HTTP terminate endpoint and ephemeral auto-termination on
//! spawn-callback fulfillment. Fails pending obligations (cascading
//! CallbackFailed to waiting children), user-facing callbacks, and outgoing
//! asks (no consumer left for the answers), atomically transitions status to
//! Terminated, cleans the workspace, emits AgentTerminated.

use crate::config::WorkspaceConfig;
use crate::db::{self, AgentStatus};
use crate::events::{self, SystemEvent};
use crate::interrupt::InterruptCause;
use crate::InterruptMap;
use sqlx::SqlitePool;
use tokio::sync::broadcast;
use tracing::warn;

#[derive(Default)]
pub struct TerminateOutcome {
    /// True if this call transitioned the agent to Terminated. False if the
    /// agent was already terminated (in which case no events are emitted).
    pub transitioned: bool,
    /// True if the isolated workspace is absent (or isolation is disabled).
    /// False means cleanup failed and can be retried.
    pub workspace_cleaned: bool,
    /// True when this call actually removed a residual private directory.
    pub workspace_removed: bool,
    /// Callbacks this agent was obliged to fulfill; each was marked failed
    /// with reason `responder_terminated`.
    pub obligations_failed: usize,
    /// User-facing callbacks the agent was awaiting; each was marked failed
    /// with reason `asker_terminated`.
    pub user_callbacks_failed: usize,
    /// Agent-targeted callbacks this dying agent was awaiting; each was
    /// failed with reason `asker_terminated`, cascading auto-termination to
    /// ephemeral responders so fork subtrees unwind without orphans.
    pub outgoing_asks_failed: usize,
}

/// Emits `CallbackFailed`, then cascades `auto_terminate_after_callback` when
/// `cascade` has a target; cascade errors only warn so one bad fork can't
/// abort the teardown. `Box::pin` breaks the async-fn type cycle terminate →
/// fail_*_and_emit → maybe_auto_terminate_after_callback → terminate.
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
    // Agent askers' interrupt channels are signaled inside
    // fail_pending_obligations, pre-commit (signal-before-create).
    let obligations = db::fail_pending_obligations(pool, agent_id, reason, interrupt_map).await?;
    for cb in &obligations {
        // Without the cascade an ephemeral asker fork with nothing left to do
        // lingers Idle until idle_timeout; a no-op unless this is its spawn
        // callback and it auto-terminates.
        let cascade = match &cb.asker {
            db::MessageSender::Agent(asker_agent) => {
                Some((workspace, interrupt_map, asker_agent.as_str()))
            }
            _ => None,
        };
        emit_callback_failed_and_cascade(pool, events_tx, &cb.id, reason.as_str(), cascade).await;

        // User-asker callbacks need a `UserCallbackFailed` SSE too — users have
        // no inbox, so `fail_pending_obligations` skips the insert and SSE is
        // the only delivery channel. Agent/system askers don't need a second event.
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

/// Fails callbacks where the dying agent was the asker (the response would
/// have no consumer) and cascades `auto_terminate_after_callback` to unwind
/// ephemeral responder forks. Recurses via `terminate`; `Box::pin`-wrapped
/// to bound the future size.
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

async fn cleanup_workspace(
    pool: &SqlitePool,
    workspace: &WorkspaceConfig,
    agent_id: &str,
) -> (bool, bool) {
    if !workspace.enabled {
        return (true, false);
    }
    let _guard = crate::workspace::lock_agent_workspace(agent_id).await;
    cleanup_workspace_locked(pool, workspace, agent_id).await
}

async fn cleanup_workspace_locked(
    pool: &SqlitePool,
    workspace: &WorkspaceConfig,
    agent_id: &str,
) -> (bool, bool) {
    if !workspace.enabled {
        return (true, false);
    }
    match db::get_agent(pool, agent_id).await {
        Ok(Some(agent)) if agent.status == AgentStatus::Terminated => {}
        Ok(_) => return (false, false), // A concurrent restore now owns this workspace.
        Err(e) => {
            warn!(agent_id, error = %e, "workspace cleanup: status query failed; retry required");
            return (false, false);
        }
    }
    let dir = std::path::PathBuf::from(&workspace.root)
        .join("agents")
        .join(agent_id);
    let id = agent_id.to_owned();
    match tokio::task::spawn_blocking(move || {
        match std::fs::symlink_metadata(&dir) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return (true, false),
            Err(e) => {
                warn!(agent_id = %id, error = %e, "workspace cleanup: metadata failed; retry required");
                return (false, false);
            }
            Ok(_) => {}
        }
        let removed = crate::workspace::remove_agent_dir(&dir, &id);
        if !removed {
            warn!(agent_id = %id, "workspace cleanup incomplete; retry required");
        }
        (removed, removed)
    })
    .await
    {
        Ok(cleaned) => cleaned,
        Err(e) => {
            warn!(agent_id, error = %e, "workspace cleanup: task failed; retry required");
            (false, false)
        }
    }
}

fn emit_terminated(events_tx: &broadcast::Sender<SystemEvent>, agent_id: &str, reason: &str) {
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
}

/// Terminate an agent. Always signals `InterruptCause::Terminated` on the
/// agent's interrupt channel so the executor halts any in-flight LLM round
/// without writing a misleading "[Turn ..." entry into the now-final history.
/// `reason` is the granular wire string on the `AgentTerminated` SSE event
/// (e.g. "forced", "expired", "ephemeral_completed", "ephemeral_orphaned").
pub async fn terminate(
    pool: &SqlitePool,
    events_tx: &broadcast::Sender<SystemEvent>,
    workspace: &WorkspaceConfig,
    interrupt_map: &InterruptMap,
    agent_id: &str,
    reason: &str,
) -> Result<TerminateOutcome, sqlx::Error> {
    terminate_inner(
        pool,
        events_tx,
        workspace,
        interrupt_map,
        agent_id,
        reason,
        None,
    )
    .await
}

/// Dispatcher-only conditional admission. Reuses the owned teardown and its
/// restore fence; callers must not turn a stale timeout scan into forced death.
pub async fn terminate_if_expired(
    pool: &SqlitePool,
    events_tx: &broadcast::Sender<SystemEvent>,
    workspace: &WorkspaceConfig,
    interrupt_map: &InterruptMap,
    agent_id: &str,
    idle_timeout_secs: u64,
) -> Result<TerminateOutcome, sqlx::Error> {
    terminate_inner(
        pool,
        events_tx,
        workspace,
        interrupt_map,
        agent_id,
        "expired",
        Some(idle_timeout_secs),
    )
    .await
}

fn terminate_inner<'a>(
    pool: &'a SqlitePool,
    events_tx: &'a broadcast::Sender<SystemEvent>,
    workspace: &'a WorkspaceConfig,
    interrupt_map: &'a InterruptMap,
    agent_id: &'a str,
    reason: &'a str,
    idle_timeout_secs: Option<u64>,
) -> futures::future::BoxFuture<'a, Result<TerminateOutcome, sqlx::Error>> {
    Box::pin(async move {
        // Restore and terminal admission share this ownership fence. Claim before
        // any sweep: a rejected stale expiry must have absolutely no side effects.
        let workspace_guard = crate::workspace::lock_agent_workspace(agent_id).await;
        let transitioned = match idle_timeout_secs {
            Some(timeout) => db::claim_idle_agent_expiry(pool, agent_id, timeout).await?,
            None => db::force_terminate_agent(pool, agent_id).await?,
        };
        if !transitioned && idle_timeout_secs.is_some() {
            return Ok(TerminateOutcome::default());
        }
        let owned_pool = pool.clone();
        let owned_events = events_tx.clone();
        let owned_interrupts = interrupt_map.clone();
        let owned_workspace = workspace.clone();
        let id = agent_id.to_owned();
        let (signal_done, signal_gate) = tokio::sync::oneshot::channel::<()>();
        // The entire post-transition sweep is owned, not just disk deletion. A
        // self-signal may drop the caller immediately, but cannot strand callbacks.
        // Holding the workspace fence also prevents a restore from admitting fresh
        // obligations into an unfinished old terminal sweep.
        let teardown = tokio::spawn(async move {
            let _guard = workspace_guard;
            let _ = signal_gate.await;
            let signaling = async {
                if !transitioned {
                    return Ok(());
                }
                let mut tx = owned_pool.begin_with("BEGIN IMMEDIATE").await?;
                crate::authorization::store::interrupt_turns(
                    &mut tx,
                    &owned_interrupts,
                    None,
                    Some(&id),
                )
                .await?;
                tx.commit().await
            }
            .await;
            owned_workspace.shells.manager().terminate(&id).await;
            let obligations_failed = fail_obligations_and_emit(
                &owned_pool,
                &owned_events,
                &owned_workspace,
                &owned_interrupts,
                &id,
                db::ObligationFailReason::Terminated,
            )
            .await?;
            let user_callbacks_failed =
                fail_user_callbacks_and_emit(&owned_pool, &owned_events, &id).await;
            let outgoing_asks_failed = fail_outgoing_asks_and_emit(
                &owned_pool,
                &owned_events,
                &owned_workspace,
                &owned_interrupts,
                &id,
            )
            .await
            .unwrap_or(0);
            // After waiters are released; before the workspace they may hold.
            crate::agent_processes::reap_terminated(&owned_pool, &id).await;
            let (workspace_cleaned, workspace_removed) =
                cleanup_workspace_locked(&owned_pool, &owned_workspace, &id).await;
            signaling?;
            Ok::<_, sqlx::Error>(TerminateOutcome {
                transitioned,
                workspace_cleaned,
                workspace_removed,
                obligations_failed,
                user_callbacks_failed,
                outgoing_asks_failed,
            })
        });
        if transitioned {
            crate::interrupt::signal(interrupt_map, agent_id, InterruptCause::Terminated);
            emit_terminated(events_tx, agent_id, reason);
        }
        let _ = signal_done.send(());
        teardown.await.map_err(|error| {
            sqlx::Error::Io(std::io::Error::other(format!(
                "owned termination task failed: {error}"
            )))
        })?
    })
}

/// Retries cleanup for terminated rows without touching unknown or live ids.
/// The boot-only orphan sweep handles directories absent from the database.
pub async fn retry_terminated_workspaces(
    pool: &SqlitePool,
    workspace: &WorkspaceConfig,
) -> Result<usize, sqlx::Error> {
    if !workspace.enabled {
        return Ok(0);
    }
    let ids: Vec<String> = sqlx::query_scalar("SELECT id FROM agents WHERE status = 'terminated'")
        .fetch_all(pool)
        .await?;
    let mut retried = 0;
    for id in ids {
        let dir = std::path::PathBuf::from(&workspace.root)
            .join("agents")
            .join(&id);
        match std::fs::symlink_metadata(&dir) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                warn!(agent_id = %id, error = %e, "workspace cleanup retry: metadata failed");
                continue;
            }
            Ok(_) => {}
        }
        if cleanup_workspace(pool, workspace, &id).await.1 {
            retried += 1;
        }
    }
    Ok(retried)
}

/// Boot-time reap of ephemeral forks whose spawn-callback auto-termination
/// can no longer fire (see `db::list_orphaned_forks`); without it they stay
/// in the graph as unreapable ghost nodes. Returns the count terminated.
pub async fn reap_orphaned_forks(
    pool: &SqlitePool,
    events_tx: &broadcast::Sender<SystemEvent>,
    workspace: &WorkspaceConfig,
    interrupt_map: &InterruptMap,
) -> Result<usize, sqlx::Error> {
    let orphans = db::list_orphaned_forks(pool).await?;
    let mut reaped = 0;
    for fork in orphans {
        match terminate(
            pool,
            events_tx,
            workspace,
            interrupt_map,
            &fork.id,
            "ephemeral_orphaned",
        )
        .await
        {
            Ok(outcome) if outcome.transitioned => reaped += 1,
            Ok(_) => {}
            Err(e) => warn!(fork_id = %fork.id, error = %e, "failed to reap orphaned fork"),
        }
    }
    Ok(reaped)
}

/// Outcome of `stop_agent`. Mirrors `TerminateOutcome` but the agent stays
/// alive — only obligations are failed (with reason `responder_stopped`) and
/// the interrupt channel is signaled so any mid-turn LLM round yields.
#[derive(Debug)]
pub struct StopOutcome {
    /// Whether the agent was mid-turn (`Executing`/`Reconnecting`) when stop
    /// fired — visualizer uses this to expect a follow-on `agent.interrupted`.
    pub was_executing: bool,
    /// Callbacks this agent was obliged to fulfill; each was marked failed
    /// with reason `responder_stopped`.
    pub obligations_failed: usize,
}

pub(crate) async fn finish_stopped_requests(
    pool: &SqlitePool,
    events_tx: &broadcast::Sender<SystemEvent>,
    workspace: &WorkspaceConfig,
    interrupt_map: &InterruptMap,
    stopped: db::StoppedRequests,
) {
    for (id, target) in stopped {
        emit_callback_failed_and_cascade(
            pool,
            events_tx,
            &id,
            db::ObligationFailReason::Stopped.as_str(),
            Some((workspace, interrupt_map, &target)),
        )
        .await;
    }
}

/// Halt without terminating: fail inbound obligations, interrupt the turn,
/// emit `AgentStopped`. Preserve workspace and unrelated asks; linked
/// delegations fail without sending the stopped asker new inbox traffic.
/// `AlreadyTerminated` maps to 409, `NotFound` to 404.
pub async fn stop_agent(
    pool: &SqlitePool,
    events_tx: &broadcast::Sender<SystemEvent>,
    workspace: &WorkspaceConfig,
    interrupt_map: &InterruptMap,
    agent_id: &str,
) -> Result<StopOutcome, StopError> {
    let finalization = crate::interrupt::lock_finalization(interrupt_map, agent_id).await;
    stop_agent_with_finalization(
        pool,
        events_tx,
        workspace,
        interrupt_map,
        agent_id,
        finalization,
    )
    .await
}

/// Stop after the caller has linearized any pre-stop validation.
pub(crate) async fn stop_agent_with_finalization(
    pool: &SqlitePool,
    events_tx: &broadcast::Sender<SystemEvent>,
    workspace: &WorkspaceConfig,
    interrupt_map: &InterruptMap,
    agent_id: &str,
    finalization: Option<tokio::sync::OwnedMutexGuard<()>>,
) -> Result<StopOutcome, StopError> {
    let agent = match db::get_agent(pool, agent_id).await? {
        Some(a) => a,
        None => return Err(StopError::NotFound),
    };
    if agent.status == AgentStatus::Terminated {
        return Err(StopError::AlreadyTerminated);
    }

    let retired =
        crate::authorization::store::retire_conversation(pool, agent_id, interrupt_map).await;
    let was_executing = matches!(
        agent.status,
        AgentStatus::Executing | AgentStatus::Reconnecting
    );
    if was_executing {
        crate::interrupt::signal(
            interrupt_map,
            agent_id,
            crate::interrupt::InterruptCause::OperatorStop,
        );
    }
    drop(finalization);

    let obligations_failed = fail_obligations_and_emit(
        pool,
        events_tx,
        workspace,
        interrupt_map,
        agent_id,
        db::ObligationFailReason::Stopped,
    )
    .await?;

    events::emit(
        events_tx,
        SystemEvent::AgentStopped {
            id: agent_id.to_string(),
            was_executing,
        },
    );

    finish_stopped_requests(pool, events_tx, workspace, interrupt_map, retired?).await;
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

/// Called after an agent fulfills a callback. If it was spawned with
/// `auto_terminate_after_callback=true` and this is its spawn callback,
/// terminate it (no-op otherwise). Returns true if termination triggered.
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
    // A terminal ancestor may already own its workspace while cascading into
    // this fork. Re-entering its teardown would wait on that same fence.
    if agent.status == AgentStatus::Terminated || !agent.auto_terminate_after_callback {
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
