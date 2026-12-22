//! Schedule seeding and one-tick drivers shared by the schedule tests.

use crate::common::create_test_agent;
use saturn::db::{self, Agent, AgentStatus, Integration, Message};
use saturn::events::SystemEvent;
use saturn::interrupt::InterruptCause;
use saturn::scheduler;
use serde_json::{json, Value};
use sqlx::SqlitePool;
use tokio::sync::{broadcast, watch};

pub fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

/// Every-minute schedule; `ephemeral: false` takes the persistent
/// Priority-message path instead of forking the target.
pub fn every_minute(message: &str, ephemeral: bool) -> Value {
    json!({
        "kind": "schedule",
        "oneshot": false,
        "cron": "0 * * * * *",
        "message": message,
        "enabled": true,
        "ephemeral": ephemeral,
    })
}

/// Integration of `kind` created by agent `creator` and attached to `attach`.
pub async fn seed(
    pool: &SqlitePool,
    kind: &str,
    config: Value,
    creator: &str,
    attach: &[&str],
    next_fire_at: Option<i64>,
) -> String {
    let config = config.to_string();
    let integration = db::create_integration(
        pool,
        kind,
        kind,
        kind,
        &config,
        true,
        "self_only",
        "agent",
        creator,
    )
    .await
    .unwrap();
    if let Some(at) = next_fire_at {
        db::set_integration_next_fire_at(pool, &integration.id, at)
            .await
            .unwrap();
    }
    for agent_id in attach {
        db::create_agent_integration(pool, agent_id, &integration.id)
            .await
            .unwrap();
    }
    integration.id
}

/// Schedule created by and attached to `target`, due at `next_fire_at`.
pub async fn seed_due(pool: &SqlitePool, config: Value, target: &str, next_fire_at: i64) -> String {
    seed(
        pool,
        "schedule",
        config,
        target,
        &[target],
        Some(next_fire_at),
    )
    .await
}

/// One scheduler tick with no listeners and no executing agents.
pub async fn tick(pool: &SqlitePool) -> usize {
    tick_with(pool, &broadcast::channel(64).0, &Default::default()).await
}

pub async fn tick_with(
    pool: &SqlitePool,
    events: &broadcast::Sender<SystemEvent>,
    interrupts: &saturn::InterruptMap,
) -> usize {
    scheduler::tick(pool, events, interrupts, &Default::default())
        .await
        .unwrap()
}

/// Registers `agent_id` as executing, as the dispatcher does mid-turn.
pub fn watch_interrupt(
    interrupts: &saturn::InterruptMap,
    agent_id: &str,
) -> watch::Receiver<Option<InterruptCause>> {
    let (tx, rx) = watch::channel(None);
    interrupts
        .lock()
        .unwrap()
        .insert(agent_id.to_string(), tx.into());
    rx
}

pub async fn inbox(pool: &SqlitePool, agent_id: &str) -> Vec<Message> {
    db::get_agent_inbox(pool, agent_id, true).await.unwrap()
}

pub async fn integration(pool: &SqlitePool, id: &str) -> Option<Integration> {
    db::get_integration(pool, id).await.unwrap()
}

/// Fresh agent moved straight to Terminated.
pub async fn terminated(pool: &SqlitePool, title: &str) -> Agent {
    let agent = create_test_agent(pool, title, None).await;
    let transitioned =
        db::transition_agent_status(pool, &agent.id, AgentStatus::Idle, AgentStatus::Terminated)
            .await
            .unwrap();
    assert!(
        transitioned,
        "Idle → Terminated transition must affect one row"
    );
    agent
}
