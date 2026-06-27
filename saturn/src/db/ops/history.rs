use crate::db::models::*;
use sqlx::SqlitePool;
use tracing::warn;

use super::agents::get_agent;
use super::{new_id, now};

// =============================================================================
// Agent History Operations (Structured ChatMessage storage)
// =============================================================================

use genai::chat::ChatMessage;

/// Append a ChatMessage to agent's conversation history.
/// Stores the full structured message as JSON.
pub async fn append_history_message(
    pool: &SqlitePool,
    agent_id: &str,
    message: &ChatMessage,
    message_id: Option<&str>,
    from_label: Option<&str>,
) -> Result<(), sqlx::Error> {
    let id = new_id();
    let ts = now();
    let json = serde_json::to_string(message)
        .map_err(|e| sqlx::Error::Protocol(format!("ChatMessage serialization failed: {}", e)))?;

    sqlx::query(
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

    Ok(())
}

/// Check if a history entry already exists for a given message ID.
/// Used for idempotent user message append on re-dispatch after executor failure.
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

/// Parent's max `agent_history.rowid` at fork time, used as the upper bound on
/// inherited rows. SQLite ROWID is monotonic so this gives correct
/// insertion-order bounds (agent_history.id is a UUIDv4 and is NOT sortable —
/// see the `ephemeral_history_snapshot_rowid` column comment in the migration).
/// Returns None if the target has no history rows yet.
pub async fn get_latest_history_rowid(
    pool: &SqlitePool,
    agent_id: &str,
) -> Result<Option<i64>, sqlx::Error> {
    // MAX over an empty set returns NULL; sqlx surfaces that as None.
    let row: Option<(Option<i64>,)> =
        sqlx::query_as("SELECT MAX(rowid) FROM agent_history WHERE agent_id = ?")
            .bind(agent_id)
            .fetch_optional(pool)
            .await?;
    Ok(row.and_then(|(r,)| r))
}

/// The agent's most recent history row (highest rowid), as
/// `(message_json, from_label)`. Lets a caller dedup against the last appended
/// row without loading full history. Returns None when the agent has no rows.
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

/// Snapshot rowid for an ephemeral fork that should start from the target's
/// last settled turn rather than from whatever turn the target happens to be
/// mid-way through. The executor appends the inbound message's user-row to
/// `agent_history` at turn start (`build_message_history`) and the partial
/// assistant/tool rows as the turn proceeds, so `get_latest_history_rowid`
/// taken while the target is replying would seed the fork with that
/// half-finished turn. Instead we snapshot just before the in-flight turn's
/// first row.
///
/// The in-flight turn's anchor is the history row whose `message_id` references
/// a message that is still `processed = 0`. Only inbound user-rows carry a
/// non-null `message_id`, and `post_turn_cleanup` marks the message processed
/// at turn end — including on interrupt — so such a row exists ONLY during a
/// genuine in-flight turn, and at most one (turns serialize per agent; a queued
/// message gets its history row only when its own turn starts). `MIN` is
/// defensive. Returns `anchor - 1` so `rowid <= snapshot` excludes the whole
/// in-flight turn; falls back to `get_latest_history_rowid` when the target is
/// idle (no in-flight row, or the inbound row isn't written yet).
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
        // Inherit everything strictly before the in-flight turn's anchor row.
        return Ok(Some(anchor - 1));
    }
    get_latest_history_rowid(pool, agent_id).await
}

/// Walk back from the end of inherited parent rows and drop any whose
/// `from_label` is neither `'self'` nor `'system'`. The motivation is the
/// "dangling user prompt" case: target was mid-turn or had queued messages at
/// fork time, so its last row is an incoming `'user'` / `'<agent_id>:...'`
/// message with no answering `'self'` row. Without this trim, the fork's
/// history ends in two consecutive user-role messages (parent's dangling
/// prompt + fork's own incoming question) and the LLM gets confused about
/// which one to answer.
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

/// Load all history messages for an agent, ordered by creation time.
/// Returns structured ChatMessage objects.
///
/// For ephemeral forks (`agent.ephemeral_parent_id IS NOT NULL`), the history
/// is the union of:
/// 1. Parent's rows where `rowid <= ephemeral_history_snapshot_rowid`, with the
///    trailing-non-self trim applied.
/// 2. The fork's own rows.
///
/// This is the "virtual history seeding" mechanism.
pub async fn get_history_messages(
    pool: &SqlitePool,
    agent_id: &str,
) -> Result<Vec<ChatMessage>, sqlx::Error> {
    let agent = get_agent(pool, agent_id).await?;

    let mut parent_rows: Vec<(String, Option<String>)> = Vec::new();
    if let Some(a) = &agent {
        if let (Some(parent_id), Some(snap)) = (
            a.ephemeral_parent_id.as_deref(),
            a.ephemeral_history_snapshot_rowid,
        ) {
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

/// Get raw history entries with timestamps for API exposure.
/// Returns each entry as a JSON value (parsed ChatMessage) with created_at added.
pub async fn get_history_entries(
    pool: &SqlitePool,
    agent_id: &str,
    limit: i64,
    offset: i64,
    order: HistoryOrder,
) -> Result<Vec<serde_json::Value>, sqlx::Error> {
    let query_str = match order {
        HistoryOrder::Asc => {
            "SELECT message_json, created_at, from_label FROM agent_history
             WHERE agent_id = ? ORDER BY created_at ASC LIMIT ? OFFSET ?"
        }
        HistoryOrder::Desc => {
            "SELECT message_json, created_at, from_label FROM agent_history
             WHERE agent_id = ? ORDER BY created_at DESC LIMIT ? OFFSET ?"
        }
    };
    let rows: Vec<(String, i64, Option<String>)> = sqlx::query_as(query_str)
        .bind(agent_id)
        .bind(limit)
        .bind(offset)
        .fetch_all(pool)
        .await?;

    Ok(rows
        .into_iter()
        .filter_map(|(json, created_at, from_label)| {
            let mut val: serde_json::Value = serde_json::from_str(&json)
                .map_err(|e| {
                    warn!(agent_id = %agent_id, error = %e, "Corrupted history entry, skipping");
                    e
                })
                .ok()?;
            if let Some(obj) = val.as_object_mut() {
                obj.insert("created_at".to_string(), serde_json::json!(created_at));
                if let Some(from) = from_label {
                    obj.insert("from".to_string(), serde_json::json!(from));
                }
            }
            Some(val)
        })
        .collect())
}

/// Replace all history for an agent with a single compacted summary.
/// Used during auto-compaction to reduce context size.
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

    // Delete all existing history for this agent
    sqlx::query("DELETE FROM agent_history WHERE agent_id = ?")
        .bind(agent_id)
        .execute(&mut *tx)
        .await?;

    // Insert the summary as the new history
    sqlx::query(
        "INSERT INTO agent_history (id, agent_id, message_json, message_id, from_label, created_at)
         VALUES (?, ?, ?, NULL, 'system', ?)",
    )
    .bind(&id)
    .bind(agent_id)
    .bind(&json)
    .bind(ts)
    .execute(&mut *tx)
    .await?;

    tx.commit().await?;

    Ok(())
}

/// Replace the *prefix* of an agent's history (rows with `rowid < tail_start_rowid`)
/// with a single summary, keeping the tail rows verbatim and preserving their
/// ordering. The summary lands at the start of the resulting history.
///
/// Implementation: read tail rows + metadata, delete every row, insert the
/// summary first, then re-insert each tail row in its original order. The
/// re-inserts get fresh (ascending) rowids so `ORDER BY rowid ASC` reads
/// summary-then-tail correctly; original `id` / `message_id` / `from_label` /
/// `created_at` per tail row are preserved.
pub async fn replace_history_prefix_with_summary(
    pool: &SqlitePool,
    agent_id: &str,
    summary_message: &ChatMessage,
    tail_start_rowid: i64,
) -> Result<(), sqlx::Error> {
    if tail_start_rowid <= 0 {
        // Callers always derive this from an existing rowid (≥ 1). A zero or
        // negative value means caller's index → rowid translation is broken;
        // proceeding would either replace nothing (whole history becomes tail)
        // or behave like `replace_history_with_summary`. Refuse and let the
        // caller surface a clearer error.
        return Err(sqlx::Error::Protocol(format!(
            "replace_history_prefix_with_summary called with non-positive tail_start_rowid {} for agent {}",
            tail_start_rowid, agent_id
        )));
    }
    let summary_id = new_id();
    let summary_json = serde_json::to_string(summary_message)
        .map_err(|e| sqlx::Error::Protocol(format!("ChatMessage serialization failed: {}", e)))?;

    let mut tx = pool.begin().await?;

    let tail_rows: Vec<(String, String, Option<String>, Option<String>, i64)> = sqlx::query_as(
        "SELECT id, message_json, message_id, from_label, created_at
         FROM agent_history
         WHERE agent_id = ? AND rowid >= ?
         ORDER BY rowid ASC",
    )
    .bind(agent_id)
    .bind(tail_start_rowid)
    .fetch_all(&mut *tx)
    .await?;

    // Summary timestamp must sort BEFORE the earliest preserved tail row so
    // the public `GET /agents/:id/history` endpoint (which orders by
    // `created_at`, not rowid) shows summary first. Using `now()` would put
    // it after the tail under ASC ordering, scrambling the API view. Fall
    // back to `now()` only when the tail is empty (degenerate case).
    let summary_ts = tail_rows
        .iter()
        .map(|(_, _, _, _, ts)| *ts)
        .min()
        .map(|earliest| earliest.saturating_sub(1))
        .unwrap_or_else(now);

    sqlx::query("DELETE FROM agent_history WHERE agent_id = ?")
        .bind(agent_id)
        .execute(&mut *tx)
        .await?;

    sqlx::query(
        "INSERT INTO agent_history (id, agent_id, message_json, message_id, from_label, created_at)
         VALUES (?, ?, ?, NULL, 'system', ?)",
    )
    .bind(&summary_id)
    .bind(agent_id)
    .bind(&summary_json)
    .bind(summary_ts)
    .execute(&mut *tx)
    .await?;

    for (id, json, message_id, from_label, created_at) in tail_rows {
        sqlx::query(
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
    }

    tx.commit().await?;

    Ok(())
}

/// Read each history row's `rowid` (ascending) along with its position in the
/// in-memory ChatMessage view returned by `get_history_messages`. Used by
/// compaction to translate a tail-start *message index* into a tail-start
/// *rowid* for `replace_history_prefix_with_summary`.
///
/// Only own rows are returned. Inherited ephemeral-parent rows live in a
/// different agent_id and are not deletable from here.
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
