//! A loadout mutation and its intent live in one WAL. Queue the notice in the
//! local WAL first, then ACK in the catalog WAL; never mix writes to both.
use super::db;
use crate::prefix::{notice, NoticeKind};
use sqlx::SqlitePool;

/// Moves pin intents into the queues of the agents they concern.
pub async fn drain_notices(pool: &SqlitePool, canvas: &str, limit: usize) -> Result<(), String> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await.map_err(db)?;
    // A compaction can erase the notice before the intent's ACK commits.
    // Forget its local delivery marker only once the intent is durably gone.
    sqlx::query(
        "DELETE FROM main.tool_applied_notices AS a WHERE NOT EXISTS
        (SELECT 1 FROM tool_pin_notices n WHERE n.id=a.id)",
    )
    .execute(&mut *tx)
    .await
    .map_err(db)?;
    let pending: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT id,agent,body FROM tool_pin_notices WHERE canvas=? ORDER BY seq LIMIT ?",
    )
    .bind(canvas)
    .bind(limit.min(32) as i64)
    .fetch_all(&mut *tx)
    .await
    .map_err(db)?;
    for (id, agent, body) in &pending {
        // A bundle restored under the same canvas ID can lack the old agent.
        // Do not queue an orphan notice, nor block later valid ones.
        let fresh = sqlx::query(
            "INSERT INTO main.tool_applied_notices(id) SELECT ?
            WHERE EXISTS (SELECT 1 FROM main.agents WHERE id=? AND ephemeral_parent_id IS NULL)
            ON CONFLICT(id) DO NOTHING",
        )
        .bind(id)
        .bind(agent)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
        if fresh.rows_affected() > 0 {
            let queued = notice::queue_on(&mut tx, agent, NoticeKind::Pin, body);
            queued.await.map_err(db)?;
        }
    }
    tx.commit().await.map_err(db)?;
    if pending.is_empty() {
        return Ok(());
    }
    let mut ack = pool.begin_with("BEGIN IMMEDIATE").await.map_err(db)?;
    for (id, ..) in &pending {
        sqlx::query("DELETE FROM tool_pin_notices WHERE canvas=? AND id=?")
            .bind(canvas)
            .bind(id)
            .execute(&mut *ack)
            .await
            .map_err(db)?;
    }
    ack.commit().await.map_err(db)
}
