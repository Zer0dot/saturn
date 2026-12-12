use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;
use tokio::sync::broadcast;
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};

use super::{ping, SandboxPolicy, TurnDeps};
use crate::db::{self, SqlitePool};
use crate::events::{self, SystemEvent};
use crate::InterruptMap;

struct Worker {
    interval: Duration,
    next: Instant,
    task: Option<JoinHandle<()>>,
}

impl Worker {
    fn new(interval: Duration) -> Self {
        Self {
            interval,
            next: Instant::now(),
            task: None,
        }
    }

    // Never wait for filesystem cleanup on the admission path.
    async fn tick(&mut self, name: &str, spawn: impl FnOnce() -> JoinHandle<()>) {
        if self.task.as_ref().is_some_and(|task| !task.is_finished()) {
            return;
        }
        if let Some(task) = self.task.take() {
            if let Err(error) = task.await {
                warn!(worker = name, %error, "dispatcher worker failed");
            }
        }
        let now = Instant::now();
        if now >= self.next {
            self.next = now + self.interval;
            self.task = Some(spawn());
        }
    }
}

pub(super) struct Maintenance {
    workspace: Worker,
    expiry: Worker,
    processes: Worker,
    started_at: i64,
}

impl Maintenance {
    pub(super) fn new() -> Self {
        Self {
            workspace: Worker::new(Duration::from_secs(60)),
            expiry: Worker::new(Duration::ZERO),
            processes: Worker::new(Duration::from_secs(30)),
            started_at: chrono::Utc::now().timestamp(),
        }
    }

    pub(super) async fn tick(&mut self, deps: &TurnDeps, sandbox: &Arc<SandboxPolicy>) {
        let (pool, config, events) = (&deps.pool, &deps.config, &deps.events);
        self.workspace
            .tick("workspace cleanup", || spawn_workspace_cleanup(deps))
            .await;
        if let Err(e) =
            crate::scheduler::tick(pool, events, &deps.interrupt_map, &config.workspace).await
        {
            warn!("Scheduler tick failed: {}", e);
        }
        if let Err(e) = deps
            .watcher
            .tick(
                pool,
                events,
                config,
                sandbox,
                &deps.credential_key,
                &deps.interrupt_map,
            )
            .await
        {
            warn!("Watcher tick failed: {}", e);
        }
        self.expiry
            .tick("idle expiry", || {
                spawn_idle_expiry_worker(
                    pool.clone(),
                    events.clone(),
                    config.workspace.clone(),
                    deps.interrupt_map.clone(),
                    config.dispatcher.idle_timeout_secs,
                )
            })
            .await;
        let started_at = self.started_at;
        self.processes
            .tick("process sweep", || {
                let pool = pool.clone();
                let idle_secs = config.tools.bash.idle_process_reap_secs;
                tokio::spawn(async move {
                    let now = chrono::Utc::now().timestamp();
                    crate::agent_processes::sweep(&pool, now, started_at, idle_secs).await;
                })
            })
            .await;
        dissolve_idle_workstreams(pool, events).await;
        ping_callbacks(deps).await;
    }
}

async fn dissolve_idle_workstreams(pool: &SqlitePool, events: &broadcast::Sender<SystemEvent>) {
    let workstreams = match db::list_idle_workstreams(pool).await {
        Ok(workstreams) => workstreams,
        Err(error) => {
            warn!(%error, "Error finding idle workstreams");
            return;
        }
    };
    for workstream in workstreams {
        let agents = match db::dissolve_idle_workstream(pool, &workstream).await {
            Ok(agents) if agents.is_empty() => continue,
            Ok(agents) => agents,
            Err(error) => {
                warn!(%workstream, %error, "Failed to dissolve workstream");
                continue;
            }
        };
        info!(%workstream, freed = agents.len(), "Dissolved idle workstream");
        for (id, _) in agents {
            events::emit(
                events,
                SystemEvent::AgentWorkstreamExited {
                    id,
                    workstream: workstream.clone(),
                },
            );
        }
        events::emit(events, SystemEvent::WorkstreamDissolved { workstream });
    }
}

fn spawn_workspace_cleanup(deps: &TurnDeps) -> JoinHandle<()> {
    let pool = deps.pool.clone();
    let workspace = deps.config.workspace.clone();
    let canvas = deps.config.paths.canvas_id.clone();
    let catalog_events = deps.events.clone();
    tokio::spawn(async move {
        crate::tools::tool_package::deliver_notices(&pool, &canvas, &catalog_events).await;
        if let Err(e) = crate::tool_catalog::detach_inactive(&pool, &canvas).await {
            warn!(error = %e, "stale catalog pin cleanup failed");
        }
        if let Err(e) = crate::tool_catalog::reclaim(&pool).await {
            warn!(error = %e, "expired catalog reclamation failed");
        }
        if let Err(e) = crate::lifecycle::retry_terminated_workspaces(&pool, &workspace).await {
            warn!(error = %e, "workspace cleanup retry scan failed");
        }
    })
}

pub(super) fn spawn_idle_expiry_worker(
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

async fn ping_callbacks(deps: &TurnDeps) {
    let (pool, events) = (&deps.pool, &deps.events);
    let ping_interval = deps.config.tools.callback_ping_interval_secs;
    match db::list_agents_needing_callback_ping(pool, ping_interval).await {
        Ok(agents) if !agents.is_empty() => {
            for agent in agents {
                debug!(
                    "Pinging agent with pending callbacks: {} ({})",
                    agent.title, agent.id
                );
                // The candidate list is only a prefilter. This rechecks callback,
                // idle, and inbox state before committing the reminder.
                match db::enqueue_callback_ping(
                    pool,
                    &agent.id,
                    ping_interval,
                    ping::build_ping_payload,
                )
                .await
                {
                    Ok(Some(msg)) => {
                        events::emit_message_sent(events, &msg);
                    }
                    Ok(None) => {}
                    Err(e) => warn!("Failed to ping agent {}: {}", agent.id, e),
                }
            }
        }
        Err(e) => warn!("Error finding agents needing ping: {}", e),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn overdue_cleanup_neither_blocks_nor_overlaps_an_active_worker() {
        let mut worker = Worker::new(Duration::ZERO);
        let (release, held) = tokio::sync::oneshot::channel();
        worker
            .tick("cleanup", || {
                tokio::spawn(async move { held.await.unwrap() })
            })
            .await;
        tokio::time::timeout(
            Duration::from_secs(5),
            worker.tick("cleanup", || panic!("overlap")),
        )
        .await
        .unwrap();
        release.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while !worker.task.as_ref().unwrap().is_finished() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let mut restarted = false;
        worker
            .tick("cleanup", || {
                restarted = true;
                tokio::spawn(async {})
            })
            .await;
        assert!(restarted);
    }
}
