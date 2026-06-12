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

// =============================================================================
// Workstream Dissolution Operations
// =============================================================================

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
    // Return agent ids+titles before clearing (for event emission)
    let agents: Vec<(String, String)> = sqlx::query_as(
        "SELECT id, title FROM agents WHERE workstream = ? AND status != 'terminated'",
    )
    .bind(workstream)
    .fetch_all(pool)
    .await?;

    sqlx::query(
        "UPDATE agents SET workstream = NULL WHERE workstream = ? AND status != 'terminated'",
    )
    .bind(workstream)
    .execute(pool)
    .await?;

    Ok(agents)
}
