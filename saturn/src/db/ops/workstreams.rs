use crate::db::models::*;
use crate::prefix::{notice, NoticeKind};
use sqlx::SqlitePool;

use super::agents::{row_to_agent, AGENT_COLUMNS};

/// Workstreams whose every live member is idle.
pub(crate) const IDLE_WORKSTREAMS_SQL: &str = "SELECT a.workstream FROM agents a
     WHERE a.workstream IS NOT NULL AND a.status != 'terminated'
     GROUP BY a.workstream
     HAVING COUNT(CASE WHEN a.status != 'idle' THEN 1 END) = 0";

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

pub async fn list_idle_workstreams(pool: &SqlitePool) -> Result<Vec<String>, sqlx::Error> {
    sqlx::query_scalar(IDLE_WORKSTREAMS_SQL)
        .fetch_all(pool)
        .await
}

/// Clears the workstream only if every live member is still idle: a
/// candidate scan can race with a member waking up or joining. Each member's
/// notice is queued in the same commit.
pub async fn dissolve_idle_workstream(
    pool: &SqlitePool,
    workstream: &str,
) -> Result<Vec<(String, String)>, sqlx::Error> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let freed: Vec<(String, String)> = sqlx::query_as(
        "UPDATE agents SET workstream = NULL
         WHERE workstream = ?1 AND status != 'terminated'
           AND NOT EXISTS (
               SELECT 1 FROM agents
               WHERE workstream = ?1 AND status != 'terminated' AND status != 'idle'
           )
         RETURNING id, title",
    )
    .bind(workstream)
    .fetch_all(&mut *tx)
    .await?;
    let name = notice::quoted_name(workstream);
    let body = format!(
        "Your workstream \"{name}\" was dissolved because all its members were idle. \
         You receive all your messages again."
    );
    for (id, _) in &freed {
        notice::queue_on(&mut tx, id, NoticeKind::Workstream, &body).await?;
    }
    tx.commit().await?;
    Ok(freed)
}
