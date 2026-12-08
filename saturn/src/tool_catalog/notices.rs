//! A loadout mutation and its intent live in one WAL. Deliver to the local
//! history WAL first, then ACK in the catalog WAL; never mix writes to both.
use super::{db, Notice};
use crate::db::AppendedHistoryRow;
use crate::history_projection::HistoryOrigin;
use genai::chat::ChatMessage;
use sqlx::SqlitePool;

pub async fn drain_notices(
    pool: &SqlitePool,
    canvas: &str,
    limit: usize,
) -> Result<Vec<Notice>, String> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await.map_err(db)?;
    // A compaction can erase a history row before its outbox ACK commits.
    // Forget its local delivery marker only once the intent is durably gone.
    sqlx::query(
        "DELETE FROM main.tool_applied_notices AS a WHERE NOT EXISTS
        (SELECT 1 FROM tool_pin_notices n WHERE n.id=a.id)",
    )
    .execute(&mut *tx)
    .await
    .map_err(db)?;
    let pending: Vec<(String, String, String, i64)> = sqlx::query_as(
        "SELECT id,agent,body,created_at FROM tool_pin_notices WHERE canvas=? ORDER BY seq LIMIT ?",
    )
    .bind(canvas)
    .bind(limit.min(32) as i64)
    .fetch_all(&mut *tx)
    .await
    .map_err(db)?;
    let mut delivered = Vec::with_capacity(pending.len());
    for (id, agent, body, at) in &pending {
        let message = ChatMessage::system(body.clone());
        let json = serde_json::to_string(&message).map_err(|e| e.to_string())?;
        // A bundle restored under the same canvas ID can lack the old agent.
        // Do not create an orphan history row, nor block later valid notices.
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
            sqlx::query("INSERT INTO main.agent_history (id,agent_id,message_json,from_label,created_at,origin)
                VALUES(?,?,?,'system',?,'runtime') ON CONFLICT(id) DO NOTHING")
                .bind(id).bind(agent).bind(&json).bind(at).execute(&mut *tx).await.map_err(db)?;
        }
        let persisted: Option<(i64, i64)> = sqlx::query_as(
            "SELECT rowid,created_at FROM main.agent_history
            WHERE id=? AND agent_id=? AND origin='runtime' AND message_json=?",
        )
        .bind(id)
        .bind(agent)
        .bind(&json)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db)?;
        delivered.push(persisted.map(|(seq, created_at)| Notice {
            target: agent.clone(),
            message,
            row: AppendedHistoryRow {
                seq,
                created_at,
                message_id: None,
                msg_type: None,
                origin: HistoryOrigin::Runtime,
                task_labels: Default::default(),
                integration_ids: Vec::new(),
            },
        }));
    }
    tx.commit().await.map_err(db)?;
    if pending.is_empty() {
        return Ok(Vec::new());
    }
    let mut ack = pool.begin_with("BEGIN IMMEDIATE").await.map_err(db)?;
    let mut emit = Vec::new();
    for ((id, _, _, _), notice) in pending.into_iter().zip(delivered) {
        let deleted = sqlx::query("DELETE FROM tool_pin_notices WHERE canvas=? AND id=?")
            .bind(canvas)
            .bind(id)
            .execute(&mut *ack)
            .await
            .map_err(db)?;
        // An overlapping drain may have already acknowledged this delivery.
        if deleted.rows_affected() > 0 {
            emit.extend(notice);
        }
    }
    ack.commit().await.map_err(db)?;
    Ok(emit)
}
