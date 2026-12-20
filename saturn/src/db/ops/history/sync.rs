use super::{raw_page, Bound, HistoryOrder, RawRow};
use serde_json::Value;
use sqlx::SqlitePool;
use std::collections::HashMap;

pub(crate) struct HistoryDelta {
    pub mode: &'static str,
    pub checkpoint: i64,
    pub older_cursor: Option<i64>,
    pub rows: Vec<Value>,
    pub receipts: HashMap<String, String>,
}

pub(crate) async fn sync_history(
    pool: &SqlitePool,
    agent: &str,
    viewer: &str,
    anchor: Option<i64>,
    before: Option<i64>,
    limit: usize,
    receipt_ids: &[String],
) -> Result<Option<HistoryDelta>, sqlx::Error> {
    let mut tx = pool.begin().await?;
    let Some(head): Option<i64> = sqlx::query_scalar(
        "SELECT COALESCE((SELECT MAX(seq) FROM agent_history WHERE agent_id = agents.id), 0)
         FROM agents WHERE id = ?",
    )
    .bind(agent)
    .fetch_optional(&mut *tx)
    .await?
    else {
        return Ok(None);
    };
    let anchor = match anchor {
        Some(seq) if seq != 0 && seq != head => {
            sqlx::query_scalar("SELECT seq FROM agent_history WHERE agent_id = ? AND seq = ?")
                .bind(agent)
                .bind(seq)
                .fetch_optional(&mut *tx)
                .await?
        }
        _ => anchor,
    };
    let (mut mode, checkpoint, bound) = match (anchor, before) {
        (None, _) => ("replace", head, None),
        (Some(seq), Some(cursor)) => ("older", seq, Some(Bound::Before(cursor))),
        (Some(seq), None) if seq == head => ("same", head, None),
        (Some(seq), None) => ("append", head, Some(Bound::After(seq))),
    };
    // Descending deltas already contain the replacement page on overflow.
    let mut rows = if mode == "same" {
        Vec::new()
    } else {
        raw_page(
            &mut tx,
            agent,
            limit as i64 + 1,
            0,
            HistoryOrder::Desc,
            bound,
        )
        .await?
    };
    let receipts = if receipt_ids.is_empty() {
        HashMap::new()
    } else {
        sqlx::query_as::<_, (String, String)>(
            "SELECT r.value, CASE
              WHEN m.id IS NULL THEN 'unknown'
              WHEN EXISTS (SELECT 1 FROM agent_history h
                  WHERE h.agent_id = m.to_agent AND h.message_id = m.id) THEN 'recorded'
              WHEN m.processed THEN 'processed' ELSE 'pending' END
             FROM json_each(?) r LEFT JOIN messages m ON m.id = r.value
              AND m.sender_kind = 'user' AND m.sender_id = ? AND m.to_agent = ?",
        )
        .bind(sqlx::types::Json(receipt_ids))
        .bind(viewer)
        .bind(agent)
        .fetch_all(&mut *tx)
        .await?
        .into_iter()
        .collect()
    };
    tx.commit().await?;
    let older_cursor = if rows.len() > limit {
        if mode == "append" {
            mode = "replace";
        }
        rows.truncate(limit);
        rows.last().map(|row| row.seq)
    } else {
        None
    };
    let rows = rows
        .into_iter()
        .rev()
        .filter_map(RawRow::project)
        .filter(|row| {
            row["role"].is_string()
                && row.get("content").is_some()
                && ["from", "message_id", "msg_type"]
                    .iter()
                    .all(|key| row[*key].is_null() || row[*key].is_string())
        })
        .collect();
    Ok(Some(HistoryDelta {
        mode,
        checkpoint,
        older_cursor,
        rows,
        receipts,
    }))
}
