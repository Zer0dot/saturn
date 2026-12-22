//! Helpers shared by the compaction and context-ingress tests.

use crate::common::exec;
use saturn::config::ContextConfig;
use saturn::db;
use saturn::executor::{ExecutorContext, ExecutorError};
use sqlx::SqlitePool;

pub fn window(
    max_tokens: usize,
    compact_threshold: usize,
    compact_tail_tokens: usize,
) -> ContextConfig {
    ContextConfig {
        max_tokens,
        compact_threshold,
        compact_tail_tokens,
    }
}

/// One turn with no deadline: some turns tokenize huge histories and are
/// CPU-bound under full-suite load.
pub async fn execute(context: &ExecutorContext, agent: &db::Agent) {
    let (_sender, receiver) = tokio::sync::watch::channel(None);
    context.execute(agent.clone(), receiver).await.unwrap();
}

pub async fn execute_err(context: &ExecutorContext, agent: &db::Agent) -> ExecutorError {
    let (_sender, receiver) = tokio::sync::watch::channel(None);
    context.execute(agent.clone(), receiver).await.unwrap_err()
}

pub async fn processed(pool: &SqlitePool, message_id: &str) -> bool {
    db::get_message(pool, message_id)
        .await
        .unwrap()
        .unwrap()
        .processed
}

pub async fn set_executing(pool: &SqlitePool, agent_id: &str) {
    exec(
        pool,
        "UPDATE agents SET status = 'executing' WHERE id = ?",
        &[agent_id],
    )
    .await;
}
