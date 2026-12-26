use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};

use super::{ping, SandboxPolicy, TurnDeps};
use crate::db::{self, SqlitePool};
use crate::events::{self, EventBus, SystemEvent};
use crate::prefix::notice;
use crate::InterruptMap;

const DAY: Duration = Duration::from_secs(24 * 60 * 60);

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
    media: Worker,
    started_at: i64,
}

impl Maintenance {
    pub(super) fn new() -> Self {
        Self {
            workspace: Worker::new(Duration::from_secs(60)),
            expiry: Worker::new(Duration::ZERO),
            processes: Worker::new(Duration::from_secs(30)),
            media: Worker::new(DAY),
            started_at: chrono::Utc::now().timestamp(),
        }
    }

    /// Waits for the media sweep that a pass started; `false` if none did.
    #[cfg(test)]
    pub(super) async fn media_swept(&mut self) -> bool {
        match self.media.task.take() {
            Some(sweep) => sweep.await.is_ok(),
            None => false,
        }
    }

    /// Runs one pass and returns the delay to the next: the poll interval, or
    /// less when a schedule or watcher comes due sooner.
    pub(super) async fn tick(&mut self, deps: &TurnDeps, sandbox: &Arc<SandboxPolicy>) -> Duration {
        let (pool, config, events) = (&deps.pool, &deps.config, &deps.events);
        self.workspace
            .tick("workspace cleanup", || spawn_workspace_cleanup(deps))
            .await;
        let (due, upcoming) = trigger_times(pool).await.unwrap_or_else(|e| {
            warn!("Error finding due triggers: {}", e);
            (true, None)
        });
        if due {
            fire_due_triggers(deps, sandbox).await;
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
        self.media
            .tick("media sweep", || spawn_media_sweep(pool.clone()))
            .await;
        dissolve_idle_workstreams(pool, events).await;
        if let Err(error) = notice::deliver_to_idle(pool, events).await {
            warn!(%error, "queued notices wait for the next pass");
        }
        ping_callbacks(deps).await;

        let poll_interval = Duration::from_millis(config.dispatcher.poll_interval_ms);
        upcoming.map_or(poll_interval, |at| {
            // Agents may ask for any epoch second, up to `i64::MAX`.
            let at_ms = at.saturating_mul(1000);
            let wait_ms = at_ms.saturating_sub(chrono::Utc::now().timestamp_millis());
            poll_interval.min(Duration::from_millis(wait_ms.max(0) as u64))
        })
    }
}

/// Whether any trigger is due, and when the next later one is. Disabled
/// schedules count: their tick advances or deletes them.
async fn trigger_times(pool: &SqlitePool) -> Result<(bool, Option<i64>), sqlx::Error> {
    sqlx::query_as(
        "SELECT COALESCE(MIN(next_fire_at) <= ?1, 0),
                MIN(CASE WHEN next_fire_at > ?1 THEN next_fire_at END)
         FROM integrations
         WHERE next_fire_at IS NOT NULL
           AND (kind != 'watcher' OR COALESCE(json_extract(config, '$.enabled'), 1) = 1)",
    )
    .bind(chrono::Utc::now().timestamp())
    .fetch_one(pool)
    .await
}

async fn fire_due_triggers(deps: &TurnDeps, sandbox: &Arc<SandboxPolicy>) {
    let (pool, config, events) = (&deps.pool, &deps.config, &deps.events);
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
}

async fn dissolve_idle_workstreams(pool: &SqlitePool, events: &EventBus) {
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

fn spawn_media_sweep(pool: SqlitePool) -> JoinHandle<()> {
    tokio::spawn(async move {
        let stored_before = chrono::Utc::now().timestamp() - DAY.as_secs() as i64;
        match db::sweep_media_blobs(&pool, stored_before).await {
            Ok(0) => {}
            Ok(deleted) => info!(deleted, "swept unused media"),
            Err(error) => warn!(%error, "media sweep failed"),
        }
    })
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
    events: EventBus,
    workspace: crate::config::WorkspaceConfig,
    interrupt_map: InterruptMap,
    idle_timeout_secs: u64,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let agents = match db::list_agents_for_termination(&pool, idle_timeout_secs).await {
            Ok(agents) => agents,
            Err(e) => return warn!("Error finding agents for termination: {}", e),
        };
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
    })
}

async fn ping_callbacks(deps: &TurnDeps) {
    let (pool, events) = (&deps.pool, &deps.events);
    let ping_interval = deps.config.tools.callback_ping_interval_secs;
    let agents = match db::list_agents_needing_callback_ping(pool, ping_interval).await {
        Ok(agents) => agents,
        Err(e) => return warn!("Error finding agents needing ping: {}", e),
    };
    for agent in agents {
        debug!(
            "Pinging agent with pending callbacks: {} ({})",
            agent.title, agent.id
        );
        // The list is a prefilter; the enqueue rechecks callback, idle and inbox.
        match db::enqueue_callback_ping(pool, &agent.id, ping_interval, ping::build_ping_payload)
            .await
        {
            Ok(Some(msg)) => events::emit_message_sent(events, &msg),
            Ok(None) => {}
            Err(e) => warn!("Failed to ping agent {}: {}", agent.id, e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support;

    #[tokio::test]
    async fn disabled_watchers_are_never_due_but_disabled_schedules_are() {
        for (kind, enabled, due) in [
            ("watcher", true, true),
            ("watcher", false, false),
            ("schedule", true, true),
            ("schedule", false, true),
        ] {
            let pool = test_support::pool().await;
            let owner = test_support::agent(&pool, "owner").await;
            let config = serde_json::json!({ "enabled": enabled }).to_string();
            let now = chrono::Utc::now().timestamp();
            for (title, at) in [("overdue", now - 60), ("later", now + 60)] {
                let trigger = db::NewAttachedIntegration {
                    next_fire_at: Some(at),
                    ..db::NewAttachedIntegration::by_agent(kind, title, &config, &owner.id)
                };
                db::create_attached_integration(&pool, &trigger)
                    .await
                    .unwrap();
            }
            let times = trigger_times(&pool).await.unwrap();
            assert_eq!(times, (due, due.then_some(now + 60)), "{kind} {enabled}");
        }
    }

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
