//! The one agent termination and stop path: status transition, interrupt,
//! failed obligations and asks (cascading to ephemeral forks), process reap,
//! workspace removal and the terminal SSE events.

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
    /// False when the agent was already terminated; no events were emitted.
    pub transitioned: bool,
    /// False when workspace removal failed and must be retried.
    pub workspace_cleaned: bool,
    pub workspace_removed: bool,
    pub obligations_failed: usize,
    pub outgoing_asks_failed: usize,
}

/// Emits `CallbackFailed`, then auto-terminates the `cascade` target if this
/// was its spawn callback. `Box::pin` breaks the recursive future type.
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
        let cascade = match &cb.asker {
            db::MessageSender::Agent(asker_agent) => {
                Some((workspace, interrupt_map, asker_agent.as_str()))
            }
            _ => None,
        };
        emit_callback_failed_and_cascade(pool, events_tx, &cb.id, reason.as_str(), cascade).await;

        // Users have no inbox: this event is their only delivery.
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

/// Fails the dying agent's own asks and unwinds their ephemeral responders.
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
        // A concurrent restore now owns this workspace.
        Ok(_) => return (false, false),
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
        SystemEvent::status_changed(agent_id, AgentStatus::Terminated),
    );
    events::emit(
        events_tx,
        SystemEvent::AgentTerminated {
            id: agent_id.to_string(),
            reason: reason.to_string(),
        },
    );
}

/// Terminate an agent; `reason` is the `AgentTerminated` wire string.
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
        // Restore and terminal admission share this fence. Claim before any
        // sweep: a rejected stale expiry must have no side effects.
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
        // The task owns the whole sweep: a self-signal may drop the caller, and
        // the held fence keeps a restore out until the sweep finishes.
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
        let _guard = crate::workspace::lock_agent_workspace(&id).await;
        if cleanup_workspace_locked(pool, workspace, &id).await.1 {
            retried += 1;
        }
    }
    Ok(retried)
}

/// Boot-time reap of ephemeral forks whose auto-termination can no longer
/// fire; returns the count terminated.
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

#[derive(Debug)]
pub struct StopOutcome {
    /// Mid-turn when stopped, so an `agent.interrupted` follows.
    pub was_executing: bool,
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
/// emit `AgentStopped`. Linked delegations fail without new inbox traffic.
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
        crate::interrupt::signal(interrupt_map, agent_id, InterruptCause::OperatorStop);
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

#[derive(Debug, thiserror::Error)]
pub enum StopError {
    #[error("agent not found")]
    NotFound,
    #[error("agent already terminated")]
    AlreadyTerminated,
    #[error("db error: {0}")]
    Db(#[from] sqlx::Error),
}

/// Terminates an auto-terminating agent whose spawn callback this was;
/// returns whether it transitioned.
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
    // A cascading terminal ancestor may hold this fence; re-entry would wait.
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
