//! Fixtures shared by the agents lifecycle tests.

use saturn::db::{self, AgentStatus, HistoryOrder};
use saturn::interrupt::InterruptCause;
use serde_json::Value;
use sqlx::SqlitePool;
use tokio::sync::watch;

pub async fn history(pool: &SqlitePool, agent_id: &str) -> Vec<Value> {
    db::get_history_entries(pool, agent_id, 100, 0, HistoryOrder::Asc)
        .await
        .unwrap()
}

pub async fn inbox_len(pool: &SqlitePool, agent_id: &str) -> usize {
    db::get_agent_inbox(pool, agent_id, false)
        .await
        .unwrap()
        .len()
}

/// Registers an interrupt watch for `agent_id`, as a bound executor would.
pub fn watch_agent(
    imap: &saturn::InterruptMap,
    agent_id: &str,
) -> watch::Receiver<Option<InterruptCause>> {
    let (tx, rx) = watch::channel(None);
    imap.lock().unwrap().insert(agent_id.to_string(), tx.into());
    rx
}

/// Moves a freshly created (Idle) agent to `status`.
pub async fn set_status(pool: &SqlitePool, agent_id: &str, status: AgentStatus) {
    assert!(
        db::transition_agent_status(pool, agent_id, AgentStatus::Idle, status)
            .await
            .unwrap()
    );
}
