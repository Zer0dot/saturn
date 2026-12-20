use crate::db::models::*;
use sqlx::{SqliteConnection, SqlitePool};
use tracing::warn;

use super::agents::get_agent_fork_bounds;
use super::{new_id, now};

use crate::history_projection::HistoryOrigin;
use genai::chat::ChatMessage;
use std::collections::HashMap;

/// Identity of an inserted history row; `seq` is the rowid clients order by.
/// SSE emits reuse these so events match a later REST fetch.
#[derive(Debug, Clone)]
pub struct AppendedHistoryRow {
    pub seq: i64,
    pub created_at: i64,
    pub message_id: Option<String>,
    pub msg_type: Option<String>,
    pub origin: HistoryOrigin,
    pub task_labels: HashMap<String, String>,
    pub integration_ids: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct HistoryRevisionRow {
    seq: i64,
    id: String,
    message_json: String,
    message_id: Option<String>,
    from_label: Option<String>,
    created_at: i64,
    origin: Option<String>,
}

/// Exact database state underlying a compaction input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryRevision {
    agent_id: String,
    status: String,
    parent_id: Option<String>,
    snapshot_seq: Option<i64>,
    parent_rows: Vec<HistoryRevisionRow>,
    own_rows: Vec<HistoryRevisionRow>,
}

impl HistoryRevision {
    pub fn row_count(&self) -> usize {
        self.parent_rows.len() + self.own_rows.len()
    }

    pub fn has_inherited_history(&self) -> bool {
        self.parent_id.is_some() && self.snapshot_seq.is_some()
    }

    pub fn own_seq_at(&self, index: usize) -> Option<i64> {
        self.own_rows.get(index).map(|row| row.seq)
    }

    fn append_only_suffix_from(&self, expected: &Self) -> Option<&[HistoryRevisionRow]> {
        if self.agent_id != expected.agent_id
            || self.status != expected.status
            || self.parent_id != expected.parent_id
            || self.snapshot_seq != expected.snapshot_seq
            || self.parent_rows != expected.parent_rows
            || !self.own_rows.starts_with(&expected.own_rows)
        {
            return None;
        }
        Some(&self.own_rows[expected.own_rows.len()..])
    }
}

/// Authoritative history view plus the exact rows and fork bound behind it.
#[derive(Debug, Clone)]
pub struct HistorySnapshot {
    pub messages: Vec<ChatMessage>,
    pub revision: HistoryRevision,
}

pub(super) struct SnapshotMetadata {
    pub message_id: Option<String>,
    pub from_label: Option<String>,
    pub created_at: i64,
    pub origin: Option<String>,
    pub task_labels: HashMap<String, String>,
}

impl HistorySnapshot {
    pub(super) fn into_projectable_rows(
        mut self,
    ) -> Result<Vec<(ChatMessage, Option<SnapshotMetadata>)>, sqlx::Error> {
        let inherited = self.messages.len() - self.revision.own_rows.len();
        let own_messages = self.messages.split_off(inherited);
        // Parent context is not a delivery into the side conversation.
        let mut rows: Vec<_> = self
            .messages
            .into_iter()
            .map(|message| (message, None))
            .collect();
        for (message, row) in own_messages.into_iter().zip(self.revision.own_rows) {
            let json = serde_json::from_str(&row.message_json)
                .map_err(|error| sqlx::Error::Protocol(error.to_string()))?;
            rows.push((
                message,
                Some(SnapshotMetadata {
                    message_id: row.message_id,
                    from_label: row.from_label,
                    created_at: row.created_at,
                    origin: row.origin,
                    task_labels: crate::tools::task_metadata::preserved_labels(&json),
                }),
            ));
        }
        Ok(rows)
    }
}

#[derive(Debug, Clone, Copy)]
pub enum HistoryCompactionMode {
    WholeReplace,
    PrefixKeepTail { tail_start_seq: i64 },
}

#[derive(Debug, thiserror::Error)]
pub enum HistoryCommitError {
    #[error("database error: {0}")]
    Database(#[from] sqlx::Error),
    #[error("history revision changed ({expected_rows} rows in snapshot, {actual_rows} rows now)")]
    Conflict {
        expected_rows: usize,
        actual_rows: usize,
    },
    #[error("agent not found")]
    AgentMissing,
}

/// Append a ChatMessage to an agent's history; returns the inserted row identity.
pub async fn append_history_message(
    pool: &SqlitePool,
    agent_id: &str,
    message: &ChatMessage,
    message_id: Option<&str>,
    from_label: Option<&str>,
) -> Result<AppendedHistoryRow, sqlx::Error> {
    append_history_activity(
        pool,
        agent_id,
        message,
        message_id,
        from_label,
        None,
        &HashMap::new(),
    )
    .await
}

pub async fn append_history_activity(
    pool: &SqlitePool,
    agent_id: &str,
    message: &ChatMessage,
    message_id: Option<&str>,
    from_label: Option<&str>,
    origin: Option<HistoryOrigin>,
    task_labels: &HashMap<String, String>,
) -> Result<AppendedHistoryRow, sqlx::Error> {
    let id = new_id();
    let ts = now();
    let mut value = serde_json::to_value(message)
        .map_err(|e| sqlx::Error::Protocol(format!("ChatMessage serialization failed: {}", e)))?;
    crate::tools::task_metadata::project(&mut value, task_labels);
    let json = value.to_string();
    let source = match message_id {
        Some(id) => {
            sqlx::query_as::<_, (String, String, String)>(
                "SELECT sender_kind, payload, msg_type FROM messages WHERE id = ?",
            )
            .bind(id)
            .fetch_optional(pool)
            .await?
        }
        None => None,
    };
    let origin = origin.unwrap_or_else(|| {
        source
            .as_ref()
            .map(|(sender, payload, _)| HistoryOrigin::delivered(sender, payload))
            .unwrap_or_else(|| HistoryOrigin::from_label(from_label))
    });
    let result = sqlx::query(
        "INSERT INTO agent_history (id, agent_id, message_json, message_id, from_label, created_at, origin)
         VALUES (?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(agent_id)
    .bind(&json)
    .bind(message_id)
    .bind(from_label)
    .bind(ts)
    .bind(origin.as_str())
    .execute(pool)
    .await?;
    Ok(AppendedHistoryRow {
        seq: result.last_insert_rowid(),
        created_at: ts,
        message_id: message_id.map(str::to_owned),
        msg_type: source.map(|(_, _, kind)| kind),
        origin,
        task_labels: task_labels.clone(),
        integration_ids: Vec::new(),
    })
}

pub(crate) async fn append_tool_activity(
    pool: &SqlitePool,
    agent_id: &str,
    message: &ChatMessage,
    integration_ids: Vec<String>,
    awaiting_authorization: &[String],
) -> Result<AppendedHistoryRow, sqlx::Error> {
    let mut value = serde_json::to_value(message)
        .map_err(|e| sqlx::Error::Protocol(format!("ChatMessage serialization failed: {e}")))?;
    crate::history_projection::set_integration_ids(&mut value, &integration_ids);
    let created_at = now();
    let origin = HistoryOrigin::Agent;
    let mut tx = pool.begin().await?;
    let result = sqlx::query(
        "INSERT INTO agent_history (id, agent_id, message_json, from_label, created_at, origin)
         VALUES (?, ?, ?, 'self', ?, ?)",
    )
    .bind(new_id())
    .bind(agent_id)
    .bind(value.to_string())
    .bind(created_at)
    .bind(origin.as_str())
    .execute(&mut *tx)
    .await?;
    for id in awaiting_authorization {
        crate::mcp::remote::waiters::record(&mut tx, agent_id, id).await?;
    }
    tx.commit().await?;
    Ok(AppendedHistoryRow {
        seq: result.last_insert_rowid(),
        created_at,
        message_id: None,
        msg_type: None,
        origin,
        task_labels: HashMap::new(),
        integration_ids,
    })
}

pub(crate) async fn append_runtime_notice_on(
    conn: &mut SqliteConnection,
    agent_id: &str,
    message: &ChatMessage,
) -> Result<AppendedHistoryRow, sqlx::Error> {
    let created_at = now();
    let origin = HistoryOrigin::Runtime;
    let json = serde_json::to_string(message)
        .map_err(|e| sqlx::Error::Protocol(format!("ChatMessage serialization failed: {e}")))?;
    let result = sqlx::query(
        "INSERT INTO agent_history (id, agent_id, message_json, from_label, created_at, origin)
         VALUES (?, ?, ?, 'system', ?, ?)",
    )
    .bind(new_id())
    .bind(agent_id)
    .bind(json)
    .bind(created_at)
    .bind(origin.as_str())
    .execute(conn)
    .await?;
    Ok(AppendedHistoryRow {
        seq: result.last_insert_rowid(),
        created_at,
        message_id: None,
        msg_type: None,
        origin,
        task_labels: HashMap::new(),
        integration_ids: Vec::new(),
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

/// Newest `limit` rows as `(message_json, from_label)`, newest first.
pub async fn latest_history_entries(
    pool: &SqlitePool,
    agent_id: &str,
    limit: i64,
) -> Result<Vec<(String, Option<String>)>, sqlx::Error> {
    sqlx::query_as(
        "SELECT message_json, from_label FROM agent_history
         WHERE agent_id = ? ORDER BY rowid DESC LIMIT ?",
    )
    .bind(agent_id)
    .bind(limit)
    .fetch_all(pool)
    .await
}

/// Snapshot rowid excluding the target's in-flight turn (avoids seeding a
/// fork mid-turn); anchor = the row still `processed = 0`, returns `anchor - 1`,
/// or latest rowid when idle. At most one anchor can exist: queued messages
/// get no history row until their own turn starts, and post-turn cleanup
/// marks processed even on interrupt — `MIN` is defensive. Inherited message
/// links preserve attachment provenance, not deliveries to the copied agent.
pub async fn get_pre_inflight_snapshot_rowid(
    pool: &SqlitePool,
    agent_id: &str,
) -> Result<Option<i64>, sqlx::Error> {
    let row: Option<(Option<i64>,)> = sqlx::query_as(
        "SELECT MIN(h.rowid) FROM agent_history h
         JOIN messages m ON m.id = h.message_id
         WHERE h.agent_id = ? AND m.to_agent = h.agent_id AND m.processed = 0",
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

/// Drop trailing inherited rows whose `from_label` isn't `self`/`system`, and
/// a trailing truncation notice — else a dangling parent prompt + the fork's
/// question yield two consecutive user-role messages, confusing the LLM.
fn trim_trailing_non_self(rows: &mut Vec<(String, Option<String>)>) {
    while let Some((json, label)) = rows.last() {
        match label.as_deref() {
            Some("self") | Some("system") if !is_notice_json(json) => break,
            _ => {
                rows.pop();
            }
        }
    }
}

fn is_notice_json(json: &str) -> bool {
    serde_json::from_str::<ChatMessage>(json)
        .is_ok_and(|msg| crate::executor::is_truncation_notice(&msg))
}

pub(super) async fn load_history_snapshot_on(
    conn: &mut SqliteConnection,
    agent_id: &str,
) -> Result<Option<HistorySnapshot>, sqlx::Error> {
    let agent: Option<(Option<String>, Option<i64>, String)> = sqlx::query_as(
        "SELECT ephemeral_parent_id, ephemeral_history_snapshot_rowid, status
         FROM agents WHERE id = ?",
    )
    .bind(agent_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((parent_id, snapshot_seq, status)) = agent else {
        return Ok(None);
    };

    let mut parent_rows = Vec::new();
    if let (Some(parent), Some(bound)) = (parent_id.as_deref(), snapshot_seq) {
        parent_rows = sqlx::query_as::<
            _,
            (
                i64,
                String,
                String,
                Option<String>,
                Option<String>,
                i64,
                Option<String>,
            ),
        >(
            "SELECT rowid, id, message_json, message_id, from_label, created_at, origin
             FROM agent_history WHERE agent_id = ? AND rowid <= ? ORDER BY rowid ASC",
        )
        .bind(parent)
        .bind(bound)
        .fetch_all(&mut *conn)
        .await?
        .into_iter()
        .map(
            |(seq, id, message_json, message_id, from_label, created_at, origin)| {
                HistoryRevisionRow {
                    seq,
                    id,
                    message_json,
                    message_id,
                    from_label,
                    created_at,
                    origin,
                }
            },
        )
        .collect();
    }

    let own_rows = sqlx::query_as::<
        _,
        (
            i64,
            String,
            String,
            Option<String>,
            Option<String>,
            i64,
            Option<String>,
        ),
    >(
        "SELECT rowid, id, message_json, message_id, from_label, created_at, origin
         FROM agent_history WHERE agent_id = ? ORDER BY rowid ASC",
    )
    .bind(agent_id)
    .fetch_all(&mut *conn)
    .await?
    .into_iter()
    .map(
        |(seq, id, message_json, message_id, from_label, created_at, origin)| HistoryRevisionRow {
            seq,
            id,
            message_json,
            message_id,
            from_label,
            created_at,
            origin,
        },
    )
    .collect::<Vec<_>>();

    let mut visible_parent = parent_rows.clone();
    while let Some(row) = visible_parent.last() {
        match row.from_label.as_deref() {
            Some("self") | Some("system") if !is_notice_json(&row.message_json) => break,
            _ => {
                visible_parent.pop();
            }
        }
    }
    let mut messages = Vec::with_capacity(visible_parent.len() + own_rows.len());
    for row in visible_parent.iter().chain(own_rows.iter()) {
        let message = serde_json::from_str(&row.message_json).map_err(|e| {
            sqlx::Error::Protocol(format!(
                "Corrupted history entry {} for agent {}: {}",
                row.id, agent_id, e
            ))
        })?;
        messages.push(message);
    }

    Ok(Some(HistorySnapshot {
        messages,
        revision: HistoryRevision {
            agent_id: agent_id.to_string(),
            status,
            parent_id,
            snapshot_seq,
            parent_rows,
            own_rows,
        },
    }))
}

/// Load a transactionally consistent history view and its commit revision.
pub async fn get_history_snapshot(
    pool: &SqlitePool,
    agent_id: &str,
) -> Result<Option<HistorySnapshot>, sqlx::Error> {
    let mut conn = pool.acquire().await?;
    sqlx::query("BEGIN").execute(&mut *conn).await?;
    let result = load_history_snapshot_on(&mut conn, agent_id).await;
    let end = sqlx::query(if result.is_ok() { "COMMIT" } else { "ROLLBACK" })
        .execute(&mut *conn)
        .await;
    match (result, end) {
        (Ok(snapshot), Ok(_)) => Ok(snapshot),
        (Err(error), _) => Err(error),
        (Ok(_), Err(error)) => Err(error),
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
    for (json, from_label) in parent_rows {
        if let Ok(m) = serde_json::from_str(&json).map_err(|e| {
            warn!(agent_id = %agent_id, error = %e, "Corrupted inherited history entry, skipping");
            e
        }) {
            // The parent's process notes describe the parent's processes.
            if from_label.as_deref() == Some("system") && crate::agent_processes::is_note(&m) {
                continue;
            }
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

/// Raw history entries for the API, ordered by rowid (`created_at` ties by second).
pub async fn get_history_entries(
    pool: &SqlitePool,
    agent_id: &str,
    limit: i64,
    offset: i64,
    order: HistoryOrder,
) -> Result<Vec<serde_json::Value>, sqlx::Error> {
    get_history_entries_before(pool, agent_id, limit, offset, order, None).await
}

/// Exclusive insertion-order cursor; offsets remain available for legacy callers.
pub async fn get_history_entries_before(
    pool: &SqlitePool,
    agent_id: &str,
    limit: i64,
    offset: i64,
    order: HistoryOrder,
    before_seq: Option<i64>,
) -> Result<Vec<serde_json::Value>, sqlx::Error> {
    let rows = raw_page(
        &mut *pool.acquire().await?,
        agent_id,
        limit,
        offset,
        order,
        before_seq.map(Bound::Before),
    )
    .await?;
    Ok(rows.into_iter().filter_map(RawRow::project).collect())
}

mod sync;
pub(crate) use sync::*;

#[derive(sqlx::FromRow)]
struct RawRow {
    message_json: String,
    created_at: i64,
    from_label: Option<String>,
    seq: i64,
    message_id: Option<String>,
    msg_type: Option<String>,
    origin: Option<String>,
}

enum Bound {
    Before(i64),
    After(i64),
}

async fn raw_page(
    conn: &mut SqliteConnection,
    agent_id: &str,
    limit: i64,
    offset: i64,
    order: HistoryOrder,
    bound: Option<Bound>,
) -> Result<Vec<RawRow>, sqlx::Error> {
    let direction = match order {
        HistoryOrder::Asc => "ASC",
        HistoryOrder::Desc => "DESC",
    };
    let (predicate, cursor) = match bound {
        Some(Bound::Before(seq)) => (" AND h.seq < ?", Some(seq)),
        Some(Bound::After(seq)) => (" AND h.seq > ?", Some(seq)),
        None => ("", None),
    };
    let query = format!(
        "SELECT h.message_json, h.created_at, h.from_label, h.seq, h.message_id, m.msg_type, h.origin
         FROM agent_history h LEFT JOIN messages m ON m.id = h.message_id
         WHERE h.agent_id = ?{predicate} ORDER BY h.seq {direction} LIMIT ? OFFSET ?"
    );
    let mut query = sqlx::query_as(&query).bind(agent_id);
    if let Some(seq) = cursor {
        query = query.bind(seq);
    }
    query.bind(limit).bind(offset).fetch_all(conn).await
}

impl RawRow {
    fn project(self) -> Option<serde_json::Value> {
        let Self {
            message_json,
            created_at,
            from_label,
            seq,
            message_id,
            msg_type,
            origin,
        } = self;
        let mut val: serde_json::Value = serde_json::from_str(&message_json)
            .map_err(|_| warn!("Corrupted history entry, skipping"))
            .ok()?;
        let row = AppendedHistoryRow {
            seq,
            created_at,
            origin: HistoryOrigin::persisted(
                origin.as_deref(),
                from_label.as_deref(),
                message_id.as_deref(),
                &val,
            ),
            integration_ids: if from_label.as_deref() == Some("self") && message_id.is_none() {
                crate::history_projection::integration_ids(&val)
            } else {
                Vec::new()
            },
            message_id,
            msg_type,
            task_labels: crate::tools::task_metadata::preserved_labels(&val),
        };
        crate::history_projection::stamp(&mut val, from_label.as_deref(), &row);
        Some(val)
    }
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

/// Stable UUID for one own history seq, used to survive compaction re-sequencing.
pub async fn get_history_row_id_by_seq(
    pool: &SqlitePool,
    agent_id: &str,
    seq: i64,
) -> Result<Option<String>, sqlx::Error> {
    sqlx::query_scalar("SELECT id FROM agent_history WHERE agent_id = ? AND rowid = ?")
        .bind(agent_id)
        .bind(seq)
        .fetch_optional(pool)
        .await
}

/// Current seq for a captured row UUID.
pub async fn get_history_row_seq_by_id(
    pool: &SqlitePool,
    agent_id: &str,
    row_id: &str,
) -> Result<Option<i64>, sqlx::Error> {
    sqlx::query_scalar("SELECT rowid FROM agent_history WHERE agent_id = ? AND id = ?")
        .bind(agent_id)
        .bind(row_id)
        .fetch_optional(pool)
        .await
}

/// Resolve a standard human message to one authenticated sender-owned history row.
pub async fn get_owned_history_anchor(
    pool: &SqlitePool,
    agent_id: &str,
    message_id: &str,
    user_id: &str,
) -> Result<Option<(String, i64)>, sqlx::Error> {
    owned_history_anchor(&mut *pool.acquire().await?, agent_id, message_id, user_id).await
}

async fn owned_history_anchor(
    conn: &mut SqliteConnection,
    agent_id: &str,
    message_id: &str,
    user_id: &str,
) -> Result<Option<(String, i64)>, sqlx::Error> {
    let rows: Vec<(String, i64, String, Option<String>)> = sqlx::query_as(
        "SELECT h.id, h.rowid, h.message_json, h.from_label
         FROM agent_history h JOIN messages m ON h.message_id = m.id
         WHERE h.agent_id = ? AND h.message_id = ?
           AND m.sender_kind = 'user' AND m.sender_id = ?
           AND m.msg_type = 'standard' AND m.callback_id IS NULL LIMIT 2",
    )
    .bind(agent_id)
    .bind(message_id)
    .bind(user_id)
    .fetch_all(conn)
    .await?;
    let [(id, seq, json, from)] = rows.as_slice() else {
        return Ok(None);
    };
    let sender = format!("user:{user_id}");
    let is_sender = from.as_ref().is_some_and(|from| {
        from == &sender
            || from
                .strip_prefix(&sender)
                .is_some_and(|tail| tail.starts_with(':'))
    });
    let is_human = serde_json::from_str::<ChatMessage>(json)
        .is_ok_and(|message| matches!(message.role, genai::chat::ChatRole::User));
    Ok((is_sender && is_human).then(|| (id.clone(), *seq)))
}

/// Resolve a captured row UUID and delete from its current seq atomically.
/// `None` means compaction summarized the anchor; callers must not fall back
/// to its stale numeric seq.
pub async fn revert_history_from_row_id(
    pool: &SqlitePool,
    agent_id: &str,
    row_id: &str,
) -> Result<Option<(u64, i64)>, sqlx::Error> {
    revert_history_from_anchor(pool, agent_id, row_id, None).await
}

pub async fn revert_owned_history_from_anchor(
    pool: &SqlitePool,
    agent_id: &str,
    row_id: &str,
    message_id: &str,
    user_id: &str,
) -> Result<Option<(u64, i64)>, sqlx::Error> {
    revert_history_from_anchor(pool, agent_id, row_id, Some((message_id, user_id))).await
}

async fn revert_history_from_anchor(
    pool: &SqlitePool,
    agent_id: &str,
    row_id: &str,
    owner: Option<(&str, &str)>,
) -> Result<Option<(u64, i64)>, sqlx::Error> {
    let mut conn = pool.acquire().await?;
    sqlx::query("BEGIN IMMEDIATE").execute(&mut *conn).await?;
    let result = async {
        if let Some((message_id, user_id)) = owner {
            if owned_history_anchor(&mut conn, agent_id, message_id, user_id)
                .await?
                .is_none_or(|(id, _)| id != row_id)
            {
                return Ok(None);
            }
        }
        let seq: Option<i64> =
            sqlx::query_scalar("SELECT rowid FROM agent_history WHERE agent_id = ? AND id = ?")
                .bind(agent_id)
                .bind(row_id)
                .fetch_optional(&mut *conn)
                .await?;
        let Some(seq) = seq else {
            return Ok(None);
        };
        let deleted = sqlx::query("DELETE FROM agent_history WHERE agent_id = ? AND rowid >= ?")
            .bind(agent_id)
            .bind(seq)
            .execute(&mut *conn)
            .await?
            .rows_affected();
        Ok::<_, sqlx::Error>(Some((deleted, seq)))
    }
    .await;
    let finish = sqlx::query(if result.is_ok() { "COMMIT" } else { "ROLLBACK" })
        .execute(&mut *conn)
        .await;
    match (result, finish) {
        (Ok(outcome), Ok(_)) => Ok(outcome),
        (Err(error), _) => Err(error),
        (Ok(_), Err(error)) => Err(error),
    }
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
        "INSERT INTO agent_history (id, agent_id, message_json, message_id, from_label, created_at, origin)
         VALUES (?, ?, ?, NULL, 'system', ?, 'compaction')",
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

    let tail_rows: Vec<(
        i64,
        String,
        String,
        Option<String>,
        Option<String>,
        i64,
        Option<String>,
    )> = sqlx::query_as(
        "SELECT rowid, id, message_json, message_id, from_label, created_at, origin
         FROM agent_history
         WHERE agent_id = ? AND rowid >= ?
         ORDER BY rowid ASC",
    )
    .bind(agent_id)
    .bind(tail_start_rowid)
    .fetch_all(&mut *tx)
    .await?;

    // Rowid order already reads summary-then-tail; pin `created_at` before the tail too.
    let summary_ts = tail_rows
        .iter()
        .map(|(_, _, _, _, _, ts, _)| *ts)
        .min()
        .map(|earliest| earliest.saturating_sub(1))
        .unwrap_or_else(now);

    sqlx::query("DELETE FROM agent_history WHERE agent_id = ?")
        .bind(agent_id)
        .execute(&mut *tx)
        .await?;

    let result = sqlx::query(
        "INSERT INTO agent_history (id, agent_id, message_json, message_id, from_label, created_at, origin)
         VALUES (?, ?, ?, NULL, 'system', ?, 'compaction')",
    )
    .bind(&summary_id)
    .bind(agent_id)
    .bind(&summary_json)
    .bind(summary_ts)
    .execute(&mut *tx)
    .await?;
    let summary_rowid = result.last_insert_rowid();

    let mut rowid_map: Vec<(i64, i64)> = Vec::with_capacity(tail_rows.len());
    for (old_rowid, id, json, message_id, from_label, created_at, origin) in tail_rows {
        let result = sqlx::query(
            "INSERT INTO agent_history (id, agent_id, message_json, message_id, from_label, created_at, origin)
             VALUES (?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&id)
        .bind(agent_id)
        .bind(&json)
        .bind(&message_id)
        .bind(&from_label)
        .bind(created_at)
        .bind(&origin)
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

/// Commit a compaction only if every source row and fork bound still matches.
/// `BEGIN IMMEDIATE` makes validation and replacement one writer-serialized step.
pub async fn commit_history_compaction(
    pool: &SqlitePool,
    revision: &HistoryRevision,
    summary_message: &ChatMessage,
    mode: HistoryCompactionMode,
) -> Result<usize, HistoryCommitError> {
    commit_history_compaction_inner(pool, revision, summary_message, mode, None).await
}

/// Commit a one-to-one projected tail, preserving source identities and metadata.
pub async fn commit_history_compaction_with_tail(
    pool: &SqlitePool,
    revision: &HistoryRevision,
    summary_message: &ChatMessage,
    mode: HistoryCompactionMode,
    tail: &[ChatMessage],
) -> Result<usize, HistoryCommitError> {
    commit_history_compaction_inner(pool, revision, summary_message, mode, Some(tail)).await
}

async fn commit_history_compaction_inner(
    pool: &SqlitePool,
    revision: &HistoryRevision,
    summary_message: &ChatMessage,
    mode: HistoryCompactionMode,
    projected_tail: Option<&[ChatMessage]>,
) -> Result<usize, HistoryCommitError> {
    let summary_id = new_id();
    let summary_json = serde_json::to_string(summary_message)
        .map_err(|e| sqlx::Error::Protocol(format!("ChatMessage serialization failed: {}", e)))?;
    let mut conn = pool.acquire().await?;
    sqlx::query("BEGIN IMMEDIATE").execute(&mut *conn).await?;

    let result = async {
        let current = load_history_snapshot_on(&mut conn, &revision.agent_id)
            .await?
            .ok_or(HistoryCommitError::AgentMissing)?;
        let appended_rows = match current.revision.append_only_suffix_from(revision) {
            Some(suffix) => suffix.to_vec(),
            None => {
                return Err(HistoryCommitError::Conflict {
                    expected_rows: revision.row_count(),
                    actual_rows: current.revision.row_count(),
                })
            }
        };
        let appended_count = appended_rows.len();

        let mut tail_rows = match mode {
            HistoryCompactionMode::WholeReplace => Vec::new(),
            HistoryCompactionMode::PrefixKeepTail { tail_start_seq } => {
                if tail_start_seq <= 0 {
                    return Err(sqlx::Error::Protocol(format!(
                        "compaction called with non-positive tail_start_seq {} for agent {}",
                        tail_start_seq, revision.agent_id
                    ))
                    .into());
                }
                revision
                    .own_rows
                    .iter()
                    .filter(|row| row.seq >= tail_start_seq)
                    .cloned()
                    .collect::<Vec<_>>()
            }
        };
        if let Some(projected) = projected_tail {
            if projected.len() != tail_rows.len() {
                return Err(
                    sqlx::Error::Protocol("projected tail row count mismatch".into()).into(),
                );
            }
            for (row, message) in tail_rows.iter_mut().zip(projected) {
                let original: serde_json::Value = serde_json::from_str(&row.message_json)
                    .map_err(|e| sqlx::Error::Protocol(e.to_string()))?;
                let mut projected = serde_json::to_value(message)
                    .map_err(|e| sqlx::Error::Protocol(e.to_string()))?;
                crate::tools::task_metadata::project(
                    &mut projected,
                    &crate::tools::task_metadata::preserved_labels(&original),
                );
                crate::history_projection::set_integration_ids(
                    &mut projected,
                    &crate::history_projection::integration_ids(&original),
                );
                row.message_json = projected.to_string();
            }
        }
        tail_rows.extend(appended_rows);
        let summary_ts = tail_rows
            .iter()
            .map(|row| row.created_at)
            .min()
            .map(|earliest| earliest.saturating_sub(1))
            .unwrap_or_else(now);

        sqlx::query("DELETE FROM agent_history WHERE agent_id = ?")
            .bind(&revision.agent_id)
            .execute(&mut *conn)
            .await?;
        let inserted = sqlx::query(
            "INSERT INTO agent_history
             (id, agent_id, message_json, message_id, from_label, created_at, origin)
             VALUES (?, ?, ?, NULL, 'system', ?, 'compaction')",
        )
        .bind(&summary_id)
        .bind(&revision.agent_id)
        .bind(&summary_json)
        .bind(summary_ts)
        .execute(&mut *conn)
        .await?;
        let summary_seq = inserted.last_insert_rowid();

        let mut seq_map = Vec::with_capacity(tail_rows.len());
        for row in tail_rows {
            let inserted = sqlx::query(
                "INSERT INTO agent_history
                 (id, agent_id, message_json, message_id, from_label, created_at, origin)
                 VALUES (?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(&row.id)
            .bind(&revision.agent_id)
            .bind(&row.message_json)
            .bind(&row.message_id)
            .bind(&row.from_label)
            .bind(row.created_at)
            .bind(&row.origin)
            .execute(&mut *conn)
            .await?;
            seq_map.push((row.seq, inserted.last_insert_rowid()));
        }

        remap_fork_snapshots(&mut conn, &revision.agent_id, |old_bound| {
            seq_map
                .iter()
                .take_while(|(old, _)| *old <= old_bound)
                .last()
                .map(|(_, new)| *new)
                .unwrap_or(summary_seq)
        })
        .await?;

        if matches!(mode, HistoryCompactionMode::WholeReplace) {
            sqlx::query("UPDATE agents SET ephemeral_history_snapshot_rowid = NULL WHERE id = ?")
                .bind(&revision.agent_id)
                .execute(&mut *conn)
                .await?;
        }
        Ok::<usize, HistoryCommitError>(appended_count)
    }
    .await;

    let finish = sqlx::query(if result.is_ok() { "COMMIT" } else { "ROLLBACK" })
        .execute(&mut *conn)
        .await;
    match (result, finish) {
        (Ok(appended), Ok(_)) => Ok(appended),
        (Err(error), _) => Err(error),
        (Ok(_), Err(error)) => Err(error.into()),
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fork_seeding_drops_a_trailing_truncation_notice() {
        let row = |msg: &ChatMessage, label: &str| {
            (serde_json::to_string(msg).unwrap(), Some(label.to_string()))
        };
        let mut rows = vec![
            row(&ChatMessage::user("ask"), "user:u1:t"),
            row(&ChatMessage::assistant("half"), "self"),
            row(&crate::executor::truncation_notice(), "system"),
        ];
        trim_trailing_non_self(&mut rows);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[1].1.as_deref(), Some("self"));
    }
}
