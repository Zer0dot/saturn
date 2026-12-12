use crate::db::models::*;
use sqlx::SqlitePool;

use super::agents::{row_to_agent, AGENT_COLUMNS};

/// List active workstreams with agent counts.
pub async fn list_workstreams(pool: &SqlitePool) -> Result<Vec<(String, i64)>, sqlx::Error> {
    sqlx::query_as(
        "SELECT workstream, COUNT(*) FROM agents
         WHERE workstream IS NOT NULL AND status != 'terminated'
         GROUP BY workstream ORDER BY workstream",
    )
    .fetch_all(pool)
    .await
}

/// Get agents in a specific workstream (non-terminated).
pub async fn get_workstream_agents(
    pool: &SqlitePool,
    workstream: &str,
) -> Result<Vec<Agent>, sqlx::Error> {
    sqlx::query_as::<_, AgentRow>(&format!(
        "SELECT {AGENT_COLUMNS} FROM agents WHERE workstream = ? AND status != 'terminated' ORDER BY created_at DESC"
    ))
    .bind(workstream)
    .fetch_all(pool)
    .await
    .map(|rows| rows.into_iter().map(row_to_agent).collect())
}

/// Find workstreams where ALL member agents are idle (no executing agents).
pub async fn list_idle_workstreams(pool: &SqlitePool) -> Result<Vec<String>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT a.workstream FROM agents a
         WHERE a.workstream IS NOT NULL AND a.status != 'terminated'
         GROUP BY a.workstream
         HAVING COUNT(CASE WHEN a.status != 'idle' THEN 1 END) = 0",
    )
    .fetch_all(pool)
    .await
}

/// Clear workstream for all agents in a given workstream.
pub async fn dissolve_workstream(
    pool: &SqlitePool,
    workstream: &str,
) -> Result<Vec<(String, String)>, sqlx::Error> {
    clear_workstream(pool, workstream, false).await
}

/// A candidate scan can race with a member waking up or joining.
pub async fn dissolve_idle_workstream(
    pool: &SqlitePool,
    workstream: &str,
) -> Result<Vec<(String, String)>, sqlx::Error> {
    clear_workstream(pool, workstream, true).await
}

async fn clear_workstream(
    pool: &SqlitePool,
    workstream: &str,
    require_idle: bool,
) -> Result<Vec<(String, String)>, sqlx::Error> {
    sqlx::query_as(
        "UPDATE agents SET workstream = NULL
         WHERE workstream = ? AND status != 'terminated'
           AND (NOT ? OR NOT EXISTS (
               SELECT 1 FROM agents WHERE workstream = ? AND status NOT IN ('idle', 'terminated')
           ))
         RETURNING id, title",
    )
    .bind(workstream)
    .bind(require_idle)
    .bind(workstream)
    .fetch_all(pool)
    .await
}
