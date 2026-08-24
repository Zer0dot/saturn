use crate::db::models::*;
use sqlx::SqlitePool;
use tracing::warn;

use super::agents::get_agent_fork_bounds;
use super::{new_id, now};

use genai::chat::ChatMessage;

/// Identity of a freshly inserted history row: `seq` is the SQLite rowid (authoritative per-agent insertion order exposed to clients), `created_at` the persisted timestamp. SSE emits use these, not re-stamped values, so the event matches a later REST fetch of the same row.
#[derive(Debug, Clone, Copy)]
pub struct AppendedHistoryRow {
    pub seq: i64,
    pub created_at: i64,
}

/// Append a ChatMessage to an agent's history as structured JSON; returns the inserted row's identity.
pub async fn append_history_message(
    pool: &SqlitePool,
    agent_id: &str,
    message: &ChatMessage,
    message_id: Option<&str>,
    from_label: Option<&str>,
) -> Result<AppendedHistoryRow, sqlx::Error> {
    let id = new_id();
    let ts = now();
    let json = serde_json::to_string(message)
        .map_err(|e| sqlx::Error::Protocol(format!("ChatMessage serialization failed: {}", e)))?;

    let result = sqlx::query(
        "INSERT INTO agent_history (id, agent_id, message_json, message_id, from_label, created_at)
         VALUES (?, ?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(agent_id)
    .bind(&json)
    .bind(message_id)
    .bind(from_label)
    .bind(ts)
    .execute(pool)
    .await?;

    Ok(AppendedHistoryRow {
        seq: result.last_insert_rowid(),
        created_at: ts,
    })
}

/// Whether a history entry exists for a message id — makes append
/// idempotent across executor retries.
pub async fn has_history_for_message(
    pool: &SqlitePool,
    agent_id: &str,
    message_id: &str,
) -> Result<bool, sqlx::Error> {
    let row: (i64,) =
        sqlx::query_as("SELECT COUNT(*) FROM agent_history WHERE agent_id = ? AND message_id = ?")
            .bind(agent_id)
            .bind(message_id)
            .fetch_one(pool)
            .await?;
    Ok(row.0 > 0)
}

/// Parent's max `agent_history.rowid` at fork time (upper bound on inherited
/// rows); ROWID is monotonic, unlike the UUIDv4 `id`. None if no history yet.
pub async fn get_latest_history_rowid(
    pool: &SqlitePool,
    agent_id: &str,
) -> Result<Option<i64>, sqlx::Error> {
    let row: Option<(Option<i64>,)> =
        sqlx::query_as("SELECT MAX(rowid) FROM agent_history WHERE agent_id = ?")
            .bind(agent_id)
            .fetch_optional(pool)
            .await?;
    Ok(row.and_then(|(r,)| r))
}

/// Most recent history row as `(message_json, from_label)`; dedupes appends
/// without loading full history.
pub async fn latest_history_entry(
    pool: &SqlitePool,
    agent_id: &str,
) -> Result<Option<(String, Option<String>)>, sqlx::Error> {
    let row: Option<(String, Option<String>)> = sqlx::query_as(
        "SELECT message_json, from_label FROM agent_history
         WHERE agent_id = ? ORDER BY rowid DESC LIMIT 1",
    )
    .bind(agent_id)
    .fetch_optional(pool)
    .await?;
    Ok(row)
}

/// Snapshot rowid excluding the target's in-flight turn (avoids seeding a
/// fork mid-turn); anchor = the row still `processed = 0`, returns `anchor - 1`,
/// or latest rowid when idle. At most one anchor can exist: queued messages
/// get no history row until their own turn starts, and post-turn cleanup
/// marks processed even on interrupt — `MIN` is defensive.
pub async fn get_pre_inflight_snapshot_rowid(
    pool: &SqlitePool,
    agent_id: &str,
) -> Result<Option<i64>, sqlx::Error> {
    let row: Option<(Option<i64>,)> = sqlx::query_as(
        "SELECT MIN(h.rowid) FROM agent_history h
         JOIN messages m ON m.id = h.message_id
         WHERE h.agent_id = ? AND m.processed = 0",
    )
    .bind(agent_id)
    .fetch_optional(pool)
    .await?;
    if let Some((Some(anchor),)) = row {
        return Ok(Some(anchor - 1));
    }
    get_latest_history_rowid(pool, agent_id).await
}

/// True if a message delivery OUTSIDE `batch_ids` landed after the batch's
/// own rows. A trailing assistant answer then belongs to that later message
/// (e.g. an urgency-jumped priority turn), not to this batch — the
/// re-dispatch skip must not consume the batch as "answered".
pub async fn has_delivery_after_batch(
    pool: &SqlitePool,
    agent_id: &str,
    batch_ids: &[String],
) -> Result<bool, sqlx::Error> {
    if batch_ids.is_empty() {
        return Ok(true);
    }
    let placeholders = vec!["?"; batch_ids.len()].join(", ");
    // COALESCE(-1): no batch rows at all counts every delivery as later —
    // fail toward "don't skip".
    let sql = format!(
        "SELECT COUNT(*) FROM agent_history
         WHERE agent_id = ? AND message_id IS NOT NULL AND message_id NOT IN ({placeholders})
           AND rowid > (SELECT COALESCE(MAX(rowid), -1) FROM agent_history
                        WHERE agent_id = ? AND message_id IN ({placeholders}))",
    );
    let mut q = sqlx::query_as::<_, (i64,)>(&sql).bind(agent_id);
    for id in batch_ids {
        q = q.bind(id);
    }
    q = q.bind(agent_id);
    for id in batch_ids {
        q = q.bind(id);
    }
    let (count,) = q.fetch_one(pool).await?;
    Ok(count > 0)
}

/// Drop trailing inherited rows whose `from_label` isn't `self`/`system` —
/// else a dangling parent prompt + the fork's question yield two consecutive
/// user-role messages, confusing the LLM.
fn trim_trailing_non_self(rows: &mut Vec<(String, Option<String>)>) {
    while let Some((_, label)) = rows.last() {
        match label.as_deref() {
            Some("self") | Some("system") => break,
            _ => {
                rows.pop();
            }
        }
    }
}

/// Load all history as ChatMessages in insertion order; ephemeral forks get
/// parent rows up to the snapshot rowid (trimmed) + the fork's own rows.
pub async fn get_history_messages(
    pool: &SqlitePool,
    agent_id: &str,
) -> Result<Vec<ChatMessage>, sqlx::Error> {
    let fork_bounds = get_agent_fork_bounds(pool, agent_id).await?;

    let mut parent_rows: Vec<(String, Option<String>)> = Vec::new();
    if let Some((parent_id, snapshot_rowid)) = &fork_bounds {
        if let (Some(parent_id), Some(snap)) = (parent_id.as_deref(), *snapshot_rowid) {
            parent_rows = sqlx::query_as(
                "SELECT message_json, from_label FROM agent_history
                 WHERE agent_id = ? AND rowid <= ? ORDER BY rowid ASC",
            )
            .bind(parent_id)
            .bind(snap)
            .fetch_all(pool)
            .await?;
            trim_trailing_non_self(&mut parent_rows);
        }
    }

    let own_rows: Vec<(String,)> = sqlx::query_as(
        "SELECT message_json FROM agent_history
         WHERE agent_id = ? ORDER BY rowid ASC",
    )
    .bind(agent_id)
    .fetch_all(pool)
    .await?;

    let mut out = Vec::with_capacity(parent_rows.len() + own_rows.len());
    for (json, _) in parent_rows {
        if let Ok(m) = serde_json::from_str(&json).map_err(|e| {
            warn!(agent_id = %agent_id, error = %e, "Corrupted inherited history entry, skipping");
            e
        }) {
            out.push(m);
        }
    }
    for (json,) in own_rows {
        if let Ok(m) = serde_json::from_str(&json).map_err(|e| {
            warn!(agent_id = %agent_id, error = %e, "Corrupted history entry, skipping");
            e
        }) {
            out.push(m);
        }
    }
    Ok(out)
}

/// Raw history entries for API exposure: ChatMessage JSON + `created_at`, `seq` (rowid), and `from` (when labeled) injected. Ordered by rowid — `created_at` is second-precision, so same-second ties would otherwise sort arbitrarily.
pub async fn get_history_entries(
    pool: &SqlitePool,
    agent_id: &str,
    limit: i64,
    offset: i64,
    order: HistoryOrder,
) -> Result<Vec<serde_json::Value>, sqlx::Error> {
    let query_str = match order {
        HistoryOrder::Asc => {
            "SELECT message_json, created_at, from_label, rowid FROM agent_history
             WHERE agent_id = ? ORDER BY rowid ASC LIMIT ? OFFSET ?"
        }
        HistoryOrder::Desc => {
            "SELECT message_json, created_at, from_label, rowid FROM agent_history
             WHERE agent_id = ? ORDER BY rowid DESC LIMIT ? OFFSET ?"
        }
    };
    let rows: Vec<(String, i64, Option<String>, i64)> = sqlx::query_as(query_str)
        .bind(agent_id)
        .bind(limit)
        .bind(offset)
        .fetch_all(pool)
        .await?;

    Ok(rows
        .into_iter()
        .filter_map(|(json, created_at, from_label, rowid)| {
            let mut val: serde_json::Value = serde_json::from_str(&json)
                .map_err(|e| {
                    warn!(agent_id = %agent_id, error = %e, "Corrupted history entry, skipping");
                    e
                })
                .ok()?;
            if let Some(obj) = val.as_object_mut() {
                obj.insert("created_at".to_string(), serde_json::json!(created_at));
                obj.insert("seq".to_string(), serde_json::json!(rowid));
                if let Some(from) = from_label {
                    obj.insert("from".to_string(), serde_json::json!(from));
                }
            }
            Some(val)
        })
        .collect())
}

/// Retarget live fork snapshots after their parent's history rows moved.
/// `map_snap` translates each fork's old bound to its post-compaction rowid;
/// seqs are AUTOINCREMENT (never reused), so every reinserted row sits above
/// any pre-compaction bound — an unremapped fork inherits an empty view.
async fn remap_fork_snapshots(
    tx: &mut sqlx::SqliteConnection,
    parent_id: &str,
    map_snap: impl Fn(i64) -> i64,
) -> Result<(), sqlx::Error> {
    let forks: Vec<(String, i64)> = sqlx::query_as(
        "SELECT id, ephemeral_history_snapshot_rowid FROM agents
         WHERE ephemeral_parent_id = ? AND ephemeral_history_snapshot_rowid IS NOT NULL",
    )
    .bind(parent_id)
    .fetch_all(&mut *tx)
    .await?;
    for (fork_id, snap) in forks {
        let new_snap = map_snap(snap);
        if new_snap != snap {
            sqlx::query("UPDATE agents SET ephemeral_history_snapshot_rowid = ? WHERE id = ?")
                .bind(new_snap)
                .bind(&fork_id)
                .execute(&mut *tx)
                .await?;
        }
    }
    Ok(())
}

/// Delete an agent's own history rows with `seq >= from_seq`; returns the
/// count deleted. Child-fork snapshots above the cutoff are not remapped —
/// their `rowid <= snapshot` reads just yield the surviving rows.
pub async fn revert_history_from_seq(
    pool: &SqlitePool,
    agent_id: &str,
    from_seq: i64,
) -> Result<u64, sqlx::Error> {
    let res = sqlx::query("DELETE FROM agent_history WHERE agent_id = ? AND rowid >= ?")
        .bind(agent_id)
        .bind(from_seq)
        .execute(pool)
        .await?;
    Ok(res.rows_affected())
}

/// Replace all history for an agent with a single compacted summary.
/// Fresh rowid on purpose: `seq` is never reused (clients dedup on it);
/// live fork snapshots are remapped to the summary row.
pub async fn replace_history_with_summary(
    pool: &SqlitePool,
    agent_id: &str,
    summary_message: &ChatMessage,
) -> Result<(), sqlx::Error> {
    let id = new_id();
    let ts = now();
    let json = serde_json::to_string(summary_message)
        .map_err(|e| sqlx::Error::Protocol(format!("ChatMessage serialization failed: {}", e)))?;

    let mut tx = pool.begin().await?;

    sqlx::query("DELETE FROM agent_history WHERE agent_id = ?")
        .bind(agent_id)
        .execute(&mut *tx)
        .await?;

    let result = sqlx::query(
        "INSERT INTO agent_history (id, agent_id, message_json, message_id, from_label, created_at)
         VALUES (?, ?, ?, NULL, 'system', ?)",
    )
    .bind(&id)
    .bind(agent_id)
    .bind(&json)
    .bind(ts)
    .execute(&mut *tx)
    .await?;

    let summary_rowid = result.last_insert_rowid();
    remap_fork_snapshots(&mut tx, agent_id, |_| summary_rowid).await?;

    // The summary already covers the rows this agent inherited from its own
    // parent, so drop the snapshot bound: leaving it makes every later load
    // re-prepend that prefix, and a fork whose inherited history alone clears
    // the threshold would re-summarize it every turn, forever.
    sqlx::query("UPDATE agents SET ephemeral_history_snapshot_rowid = NULL WHERE id = ?")
        .bind(agent_id)
        .execute(&mut *tx)
        .await?;

    tx.commit().await?;

    Ok(())
}

/// Replace rows before `tail_start_rowid` with one summary; tail rows are
/// reinserted after so fresh rowids read summary-then-tail, keeping their
/// metadata (`seq` is never reused — clients dedup on it). Live fork
/// snapshots are remapped through the old→new rowid mapping in the same
/// transaction.
pub async fn replace_history_prefix_with_summary(
    pool: &SqlitePool,
    agent_id: &str,
    summary_message: &ChatMessage,
    tail_start_rowid: i64,
) -> Result<(), sqlx::Error> {
    if tail_start_rowid <= 0 {
        // Rowids are ≥1; non-positive means broken index→rowid translation —
        // refuse rather than silently replace nothing.
        return Err(sqlx::Error::Protocol(format!(
            "replace_history_prefix_with_summary called with non-positive tail_start_rowid {} for agent {}",
            tail_start_rowid, agent_id
        )));
    }
    let summary_id = new_id();
    let summary_json = serde_json::to_string(summary_message)
        .map_err(|e| sqlx::Error::Protocol(format!("ChatMessage serialization failed: {}", e)))?;

    let mut tx = pool.begin().await?;

    let tail_rows: Vec<(i64, String, String, Option<String>, Option<String>, i64)> =
        sqlx::query_as(
            "SELECT rowid, id, message_json, message_id, from_label, created_at
         FROM agent_history
         WHERE agent_id = ? AND rowid >= ?
         ORDER BY rowid ASC",
        )
        .bind(agent_id)
        .bind(tail_start_rowid)
        .fetch_all(&mut *tx)
        .await?;

    // Summary inserted first, so rowid order (what the public history endpoint sorts by) already reads summary-then-tail. Still pin its `created_at` before the earliest tail row so timestamp-based views stay coherent; fall back to now() only when the tail is empty.
    let summary_ts = tail_rows
        .iter()
        .map(|(_, _, _, _, _, ts)| *ts)
        .min()
        .map(|earliest| earliest.saturating_sub(1))
        .unwrap_or_else(now);

    sqlx::query("DELETE FROM agent_history WHERE agent_id = ?")
        .bind(agent_id)
        .execute(&mut *tx)
        .await?;

    let result = sqlx::query(
        "INSERT INTO agent_history (id, agent_id, message_json, message_id, from_label, created_at)
         VALUES (?, ?, ?, NULL, 'system', ?)",
    )
    .bind(&summary_id)
    .bind(agent_id)
    .bind(&summary_json)
    .bind(summary_ts)
    .execute(&mut *tx)
    .await?;
    let summary_rowid = result.last_insert_rowid();

    let mut rowid_map: Vec<(i64, i64)> = Vec::with_capacity(tail_rows.len());
    for (old_rowid, id, json, message_id, from_label, created_at) in tail_rows {
        let result = sqlx::query(
            "INSERT INTO agent_history (id, agent_id, message_json, message_id, from_label, created_at)
             VALUES (?, ?, ?, ?, ?, ?)",
        )
        .bind(&id)
        .bind(agent_id)
        .bind(&json)
        .bind(&message_id)
        .bind(&from_label)
        .bind(created_at)
        .execute(&mut *tx)
        .await?;
        rowid_map.push((old_rowid, result.last_insert_rowid()));
    }

    // Old bound → the last surviving row at or under it: the summary when the
    // bound fell inside the summarized prefix, else the mapped tail row.
    remap_fork_snapshots(&mut tx, agent_id, |snap| {
        rowid_map
            .iter()
            .take_while(|(old, _)| *old <= snap)
            .last()
            .map(|(_, new)| *new)
            .unwrap_or(summary_rowid)
    })
    .await?;

    tx.commit().await?;

    Ok(())
}

/// Ascending rowids of the agent's own rows; compaction maps index→tail-start
/// rowid (excludes inherited parent rows).
pub async fn get_own_history_rowids(
    pool: &SqlitePool,
    agent_id: &str,
) -> Result<Vec<i64>, sqlx::Error> {
    let rows: Vec<(i64,)> =
        sqlx::query_as("SELECT rowid FROM agent_history WHERE agent_id = ? ORDER BY rowid ASC")
            .bind(agent_id)
            .fetch_all(pool)
            .await?;
    Ok(rows.into_iter().map(|(r,)| r).collect())
}
