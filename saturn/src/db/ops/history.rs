use crate::config::SkillsConfig;
use crate::db::models::*;
use sqlx::{SqliteConnection, SqliteExecutor, SqlitePool};
use std::ops::RangeInclusive;
use tracing::warn;

use super::{new_id, now};

use crate::history_projection::{is_settled, HistoryOrigin};
use crate::prefix::{media::MediaBlob, replay, Notice};
use genai::chat::ChatMessage;
use std::collections::{BTreeSet, HashMap};

/// Identity of an inserted history row; `seq` is the rowid clients order by.
/// SSE emits reuse these so events match a later REST fetch.
#[derive(Debug, Clone, Default)]
pub struct AppendedHistoryRow {
    pub seq: i64,
    pub created_at: i64,
    pub message_id: Option<String>,
    pub msg_type: Option<String>,
    pub origin: HistoryOrigin,
    pub task_labels: HashMap<String, String>,
    pub integration_ids: Vec<String>,
    /// What readers see in place of the content.
    pub shown: Option<serde_json::Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub(super) struct HistoryRevisionRow {
    pub seq: i64,
    id: String,
    pub message_json: String,
    pub message_id: Option<String>,
    pub from_label: Option<String>,
    created_at: i64,
    origin: Option<String>,
    notice: Option<String>,
}

impl HistoryRevisionRow {
    /// The same row under a new identity, to be stored for another agent.
    pub(super) fn copied(self) -> Self {
        Self {
            id: new_id(),
            ..self
        }
    }

    /// Appends the row to `agent_id`'s and returns its fresh seq.
    pub(super) async fn store(
        &self,
        conn: &mut SqliteConnection,
        agent_id: &str,
    ) -> Result<i64, sqlx::Error> {
        insert_row(
            conn,
            &self.id,
            agent_id,
            &self.message_json,
            self.message_id.as_deref(),
            self.from_label.as_deref(),
            self.created_at,
            self.origin.as_deref(),
            self.notice.as_deref(),
        )
        .await
    }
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

    /// Inherited rows a fork sees: trailing parent rows not labelled
    /// `self`/`system`, and a trailing truncation notice, are dropped, else a
    /// dangling parent prompt plus the fork's question read as two user turns.
    fn visible_parent_rows(&self) -> &[HistoryRevisionRow] {
        let keep = self.parent_rows.iter().rposition(|row| {
            is_settled(row.from_label.as_deref()) && !is_notice_json(&row.message_json)
        });
        &self.parent_rows[..keep.map_or(0, |index| index + 1)]
    }
}

/// Authoritative history view plus the exact rows and fork bound behind it.
#[derive(Debug, Clone)]
pub struct HistorySnapshot {
    pub messages: Vec<ChatMessage>,
    pub revision: HistoryRevision,
}

/// What the copy of a row in a side conversation keeps of it.
pub(super) struct SnapshotMetadata {
    /// Tells rows that an old version stored from newer ones.
    pub created_at: i64,
    pub notice: Option<String>,
    /// What readers see in place of the content.
    pub shown: Option<serde_json::Value>,
    /// None for context, which was not delivered into the side conversation.
    pub delivery: Option<Delivery>,
}

pub(super) struct Delivery {
    pub message_id: Option<String>,
    pub from_label: Option<String>,
    pub origin: Option<String>,
    pub task_labels: HashMap<String, String>,
}

impl SnapshotMetadata {
    pub(super) fn new(notice: Option<String>, shown: Option<serde_json::Value>) -> Self {
        Self {
            created_at: now(),
            notice,
            shown,
            delivery: None,
        }
    }
}

impl HistorySnapshot {
    /// The rows to copy. Inherited ones are context for the copy, and so are
    /// the agent's own unless it is an earlier round of the conversation.
    pub(super) fn into_projectable_rows(
        self,
        is_round: bool,
    ) -> Result<Vec<(ChatMessage, SnapshotMetadata)>, sqlx::Error> {
        let inherited = self.revision.visible_parent_rows();
        let rows = inherited.iter().chain(&self.revision.own_rows).enumerate();
        let metadata = rows.map(|(at, row)| {
            let mut json = serde_json::from_str(&row.message_json)
                .map_err(|error| sqlx::Error::Protocol(error.to_string()))?;
            let mut metadata = SnapshotMetadata {
                created_at: row.created_at,
                notice: row.notice.clone(),
                shown: crate::history_projection::take_shown(&mut json),
                delivery: None,
            };
            if is_round && at >= inherited.len() {
                metadata.delivery = Some(Delivery {
                    message_id: row.message_id.clone(),
                    from_label: row.from_label.clone(),
                    origin: row.origin.clone(),
                    task_labels: crate::tools::task_metadata::preserved_labels(&json),
                });
            }
            Ok(metadata)
        });
        let metadata: Vec<_> = metadata.collect::<Result<_, sqlx::Error>>()?;
        Ok(self.messages.into_iter().zip(metadata).collect())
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

fn serialize_error(e: serde_json::Error) -> sqlx::Error {
    sqlx::Error::Protocol(format!("ChatMessage serialization failed: {e}"))
}

/// Inserts one row and returns its seq.
pub(super) async fn insert_row<'e>(
    executor: impl SqliteExecutor<'e>,
    id: &str,
    agent_id: &str,
    json: &str,
    message_id: Option<&str>,
    from_label: Option<&str>,
    created_at: i64,
    origin: Option<&str>,
    notice: Option<&str>,
) -> Result<i64, sqlx::Error> {
    let inserted = sqlx::query(
        "INSERT INTO agent_history
           (id, agent_id, message_json, message_id, from_label, created_at, origin, notice)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(id)
    .bind(agent_id)
    .bind(json)
    .bind(message_id)
    .bind(from_label)
    .bind(created_at)
    .bind(origin)
    .bind(notice)
    .execute(executor)
    .await?;
    Ok(inserted.last_insert_rowid())
}

/// What a new history row records beside its message.
#[derive(Default)]
pub struct RowMeta<'a> {
    pub message_id: Option<&'a str>,
    pub from_label: Option<&'a str>,
    /// Derived from the delivered message, else the label, when unset.
    pub origin: Option<HistoryOrigin>,
    pub notice: Option<Notice>,
    pub task_labels: HashMap<String, String>,
    pub integration_ids: Vec<String>,
    /// What readers see in place of the content.
    pub shown: Option<serde_json::Value>,
    /// Remote integrations whose sign-in this agent now waits for.
    pub awaiting_authorization: &'a [String],
}

/// Append a ChatMessage to an agent's history; returns the inserted row identity.
pub async fn append_history_message(
    pool: &SqlitePool,
    agent_id: &str,
    message: &ChatMessage,
    message_id: Option<&str>,
    from_label: Option<&str>,
) -> Result<AppendedHistoryRow, sqlx::Error> {
    let meta = RowMeta {
        message_id,
        from_label,
        ..Default::default()
    };
    append_history_row(pool, agent_id, message, &[], meta).await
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
    let meta = RowMeta {
        message_id,
        from_label,
        origin,
        task_labels: task_labels.clone(),
        ..Default::default()
    };
    append_history_row(pool, agent_id, message, &[], meta).await
}

/// Appends one row, the blobs its message names and its authorization waits
/// in one commit.
pub async fn append_history_row(
    pool: &SqlitePool,
    agent_id: &str,
    message: &ChatMessage,
    media: &[MediaBlob],
    meta: RowMeta<'_>,
) -> Result<AppendedHistoryRow, sqlx::Error> {
    let mut value = serde_json::to_value(message).map_err(serialize_error)?;
    crate::tools::task_metadata::project(&mut value, &meta.task_labels);
    crate::history_projection::set_integration_ids(&mut value, &meta.integration_ids);
    crate::history_projection::set_shown(&mut value, meta.shown.clone());
    let source = match meta.message_id {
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
    let origin = meta.origin.unwrap_or_else(|| {
        source
            .as_ref()
            .map(|(sender, payload, _)| HistoryOrigin::delivered(sender, payload))
            .unwrap_or_else(|| HistoryOrigin::from_label(meta.from_label))
    });
    let created_at = now();
    let notice = meta.notice.map(|notice| notice.to_json());
    let insert = async |conn: &mut SqliteConnection| {
        insert_row(
            conn,
            &new_id(),
            agent_id,
            &value.to_string(),
            meta.message_id,
            meta.from_label,
            created_at,
            Some(origin.as_str()),
            notice.as_deref(),
        )
        .await
    };
    let seq = if media.is_empty() && meta.awaiting_authorization.is_empty() {
        insert(&mut *pool.acquire().await?).await?
    } else {
        let mut tx = pool.begin().await?;
        for blob in media {
            super::put_media_blob(&mut *tx, blob).await?;
        }
        let seq = insert(&mut tx).await?;
        for id in meta.awaiting_authorization {
            crate::mcp::remote::waiters::record(&mut tx, agent_id, id).await?;
        }
        tx.commit().await?;
        seq
    };
    Ok(AppendedHistoryRow {
        seq,
        created_at,
        message_id: meta.message_id.map(str::to_owned),
        msg_type: source.map(|(_, _, kind)| kind),
        origin,
        task_labels: meta.task_labels,
        integration_ids: meta.integration_ids,
        shown: meta.shown,
    })
}

/// Inserts a runtime row under `id`; `tag` is its [`crate::prefix::Notice`].
pub(super) async fn insert_notice(
    conn: &mut SqliteConnection,
    id: &str,
    agent_id: &str,
    message: &ChatMessage,
    tag: Option<&str>,
) -> Result<AppendedHistoryRow, sqlx::Error> {
    let json = serde_json::to_string(message).map_err(serialize_error)?;
    let origin = HistoryOrigin::Runtime;
    let created_at = now();
    let seq = insert_row(
        conn,
        id,
        agent_id,
        &json,
        None,
        Some("system"),
        created_at,
        Some(origin.as_str()),
        tag,
    )
    .await?;
    Ok(AppendedHistoryRow {
        seq,
        created_at,
        origin,
        ..Default::default()
    })
}

/// Whether a history entry exists for a message id — makes append
/// idempotent across executor retries.
pub async fn has_history_for_message(
    pool: &SqlitePool,
    agent_id: &str,
    message_id: &str,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM agent_history WHERE agent_id = ? AND message_id = ?)",
    )
    .bind(agent_id)
    .bind(message_id)
    .fetch_one(pool)
    .await
}

/// Parent's max `agent_history.seq` at fork time (upper bound on inherited
/// rows); seq is monotonic, unlike the UUIDv4 `id`. None if no history yet.
pub async fn get_latest_history_rowid(
    pool: &SqlitePool,
    agent_id: &str,
) -> Result<Option<i64>, sqlx::Error> {
    sqlx::query_scalar("SELECT MAX(seq) FROM agent_history WHERE agent_id = ?")
        .bind(agent_id)
        .fetch_one(pool)
        .await
}

/// Newest `limit` rows as `(message_json, from_label)`, newest first.
pub async fn latest_history_entries(
    pool: &SqlitePool,
    agent_id: &str,
    limit: i64,
) -> Result<Vec<(String, Option<String>)>, sqlx::Error> {
    sqlx::query_as(
        "SELECT message_json, from_label FROM agent_history
         WHERE agent_id = ? ORDER BY seq DESC LIMIT ?",
    )
    .bind(agent_id)
    .bind(limit)
    .fetch_all(pool)
    .await
}

/// Snapshot seq excluding the target's in-flight turn, so a fork never seeds
/// mid-turn: `anchor - 1` for the row still `processed = 0`, else the latest.
/// At most one anchor exists (queued messages get rows only at turn start and
/// cleanup marks processed even on interrupt); `MIN` is defensive.
/// Inherited message links preserve attachment provenance, not deliveries.
pub async fn get_pre_inflight_snapshot_rowid(
    pool: &SqlitePool,
    agent_id: &str,
) -> Result<Option<i64>, sqlx::Error> {
    let anchor: Option<i64> = sqlx::query_scalar(
        "SELECT MIN(h.seq) FROM agent_history h
         JOIN messages m ON m.id = h.message_id
         WHERE h.agent_id = ? AND m.to_agent = h.agent_id AND m.processed = 0",
    )
    .bind(agent_id)
    .fetch_one(pool)
    .await?;
    match anchor {
        Some(anchor) => Ok(Some(anchor - 1)),
        None => get_latest_history_rowid(pool, agent_id).await,
    }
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
        "SELECT EXISTS(SELECT 1 FROM agent_history
         WHERE agent_id = ? AND message_id IS NOT NULL AND message_id NOT IN ({placeholders})
           AND seq > (SELECT COALESCE(MAX(seq), -1) FROM agent_history
                      WHERE agent_id = ? AND message_id IN ({placeholders})))",
    );
    let mut query = sqlx::query_scalar::<_, bool>(&sql);
    for _ in 0..2 {
        query = query.bind(agent_id);
        for id in batch_ids {
            query = query.bind(id);
        }
    }
    query.fetch_one(pool).await
}

fn is_notice_json(json: &str) -> bool {
    serde_json::from_str::<ChatMessage>(json)
        .is_ok_and(|msg| crate::executor::is_truncation_notice(&msg))
}

async fn fetch_rows(
    conn: &mut SqliteConnection,
    agent_id: &str,
    seqs: RangeInclusive<i64>,
) -> Result<Vec<HistoryRevisionRow>, sqlx::Error> {
    sqlx::query_as(
        "SELECT seq, id, message_json, message_id, from_label, created_at, origin, notice
         FROM agent_history WHERE agent_id = ? AND seq BETWEEN ? AND ? ORDER BY seq ASC",
    )
    .bind(agent_id)
    .bind(seqs.start())
    .bind(seqs.end())
    .fetch_all(conn)
    .await
}

async fn load_revision(
    conn: &mut SqliteConnection,
    agent_id: &str,
) -> Result<Option<HistoryRevision>, sqlx::Error> {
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
    let parent_rows = match (parent_id.as_deref(), snapshot_seq) {
        (Some(parent), Some(bound)) => fetch_rows(conn, parent, 0..=bound).await?,
        _ => Vec::new(),
    };
    Ok(Some(HistoryRevision {
        own_rows: fetch_rows(conn, agent_id, 0..=i64::MAX).await?,
        agent_id: agent_id.to_string(),
        status,
        parent_id,
        snapshot_seq,
        parent_rows,
    }))
}

/// Every row that `agent_id` sends, inherited ones first.
pub(super) async fn sent_rows(
    conn: &mut SqliteConnection,
    agent_id: &str,
) -> Result<Vec<HistoryRevisionRow>, sqlx::Error> {
    let revision = load_revision(conn, agent_id).await?;
    let revision = revision.ok_or(sqlx::Error::RowNotFound)?;
    Ok([revision.visible_parent_rows(), &revision.own_rows].concat())
}

/// The agent's own rows up to `bound`. A trailing prompt belongs to a message
/// in flight, which a copy never receives.
pub(super) async fn settled_rows(
    conn: &mut SqliteConnection,
    agent_id: &str,
    bound: i64,
) -> Result<Vec<HistoryRevisionRow>, sqlx::Error> {
    let mut rows = fetch_rows(conn, agent_id, 0..=bound).await?;
    let settled = |row: &HistoryRevisionRow| is_settled(row.from_label.as_deref());
    rows.truncate(rows.iter().rposition(settled).map_or(0, |last| last + 1));
    Ok(rows)
}

/// Makes the rows that `fork` inherits its own, before those it has, and
/// `bound` its snapshot bound.
pub(super) async fn own_inherited_rows(
    conn: &mut SqliteConnection,
    fork: &str,
    bound: Option<i64>,
) -> Result<(), sqlx::Error> {
    let revision = load_revision(conn, fork).await?;
    let revision = revision.ok_or(sqlx::Error::RowNotFound)?;
    sqlx::query("DELETE FROM agent_history WHERE agent_id = ?")
        .bind(fork)
        .execute(&mut *conn)
        .await?;
    let inherited = revision.visible_parent_rows().iter().cloned();
    for row in inherited
        .map(HistoryRevisionRow::copied)
        .chain(revision.own_rows.iter().cloned())
    {
        row.store(conn, fork).await?;
    }
    sqlx::query("UPDATE agents SET ephemeral_history_snapshot_rowid = ? WHERE id = ?")
        .bind(bound)
        .bind(fork)
        .execute(conn)
        .await?;
    Ok(())
}

/// Call it before the rows of `agent_id` from `changed` on change: live forks
/// that may have sent them keep them as they are.
async fn detach_forks(
    conn: &mut SqliteConnection,
    agent_id: &str,
    changed: i64,
) -> Result<(), sqlx::Error> {
    let forks: Vec<String> = sqlx::query_scalar(
        "SELECT id FROM agents
         WHERE ephemeral_parent_id = ? AND ephemeral_history_snapshot_rowid >= ?
           AND status != 'terminated'
           AND (status != 'idle' OR id IN (SELECT agent_id FROM agent_prefix))",
    )
    .bind(agent_id)
    .bind(changed)
    .fetch_all(&mut *conn)
    .await?;
    for fork in forks {
        detach_fork(conn, &fork).await?;
    }
    Ok(())
}

async fn detach_fork(conn: &mut SqliteConnection, fork: &str) -> Result<(), sqlx::Error> {
    // Zero still marks a history that began as its parent's.
    own_inherited_rows(conn, fork, Some(0)).await?;
    if !super::has_prefix(&mut *conn, fork).await? {
        // It may join an epoch that its parent starts without these rows.
        let thinking = survey_history(conn, fork).await?.thinking;
        super::thinking_exclusions::record(conn, fork, &thinking).await?;
    }
    Ok(())
}

/// Gives a live `fork` the rows it inherits, which its parent may yet change.
pub(crate) async fn keep_inherited_rows(pool: &SqlitePool, fork: &str) -> Result<(), sqlx::Error> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    detach_fork(&mut tx, fork).await?;
    tx.commit().await
}

/// Who reads the row `seq` of `agent_id`: that one and its live forks.
pub(crate) async fn history_readers(
    pool: &SqlitePool,
    agent_id: &str,
    seq: i64,
) -> Result<Vec<String>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT id FROM agents WHERE id = ?1 OR ephemeral_parent_id = ?1
           AND ephemeral_history_snapshot_rowid >= ?2 AND status != 'terminated'",
    )
    .bind(agent_id)
    .bind(seq)
    .fetch_all(pool)
    .await
}

/// What a message of a running turn does not say of its row.
pub(super) struct Marked {
    /// Its public form.
    pub message: serde_json::Value,
    pub notice: Option<String>,
    pub shown: Option<serde_json::Value>,
}

/// The rows of `agent_id` that may have a notice tag or show readers something
/// else, in order.
pub(super) async fn marked_rows(
    conn: &mut SqliteConnection,
    agent_id: &str,
) -> Result<Vec<Marked>, sqlx::Error> {
    let rows: Vec<(String, Option<String>)> = sqlx::query_as(
        "SELECT message_json, notice FROM agent_history WHERE agent_id = ?
           AND (instr(message_json, '\"System\"') OR instr(message_json, '\"shown\":')) ORDER BY seq",
    )
    .bind(agent_id)
    .fetch_all(conn)
    .await?;
    let marked = rows.into_iter().filter_map(|(json, notice)| {
        let message = crate::ask_snapshot::public_message(serde_json::from_str(&json).ok()?)?;
        let mut row = serde_json::from_str(&json).ok()?;
        Some(Marked {
            message: serde_json::json!(message),
            notice,
            shown: crate::history_projection::take_shown(&mut row),
        })
    });
    Ok(marked.collect())
}

/// What a new prefix must know of the history it will precede.
#[derive(Default)]
pub(super) struct HistorySurvey {
    pub rows: usize,
    /// The history starts with a compaction summary.
    pub compacted: bool,
    /// Every native thinking block in it.
    pub thinking: BTreeSet<String>,
}

pub(super) async fn survey_history(
    conn: &mut SqliteConnection,
    agent_id: &str,
) -> Result<HistorySurvey, sqlx::Error> {
    let revision = load_revision(conn, agent_id)
        .await?
        .ok_or(sqlx::Error::RowNotFound)?;
    let mut survey = HistorySurvey::default();
    let rows = revision.visible_parent_rows().iter();
    for row in rows.chain(&revision.own_rows) {
        let origin = row.origin.as_deref();
        survey.compacted |= survey.rows == 0 && origin == Some(HistoryOrigin::Compaction.as_str());
        survey.rows += 1;
        // Corrupt rows are never sent and must not block the turn.
        if let Ok(message) = serde_json::from_str(&row.message_json) {
            let digests = crate::reasoning::native_thinking_digests(&message);
            survey.thinking.extend(digests);
        }
    }
    Ok(survey)
}

pub(super) async fn load_history_snapshot_on(
    conn: &mut SqliteConnection,
    agent_id: &str,
) -> Result<Option<HistorySnapshot>, sqlx::Error> {
    let Some(revision) = load_revision(conn, agent_id).await? else {
        return Ok(None);
    };
    let rows = revision.visible_parent_rows().iter();
    let messages = rows
        .chain(&revision.own_rows)
        .map(|row| {
            serde_json::from_str(&row.message_json).map_err(|e| {
                sqlx::Error::Protocol(format!(
                    "Corrupted history entry {} for agent {}: {}",
                    row.id, agent_id, e
                ))
            })
        })
        .collect::<Result<_, _>>()?;
    Ok(Some(HistorySnapshot { messages, revision }))
}

/// Load a transactionally consistent history view and its commit revision.
pub async fn get_history_snapshot(
    pool: &SqlitePool,
    agent_id: &str,
) -> Result<Option<HistorySnapshot>, sqlx::Error> {
    let mut tx = pool.begin().await?;
    let snapshot = load_history_snapshot_on(&mut tx, agent_id).await?;
    tx.commit().await?;
    Ok(snapshot)
}

/// Load all history as ChatMessages in insertion order; ephemeral forks get
/// parent rows up to the snapshot seq (trimmed) + the fork's own rows.
/// Corrupt rows are skipped, not fatal.
pub async fn get_history_messages(
    pool: &SqlitePool,
    agent_id: &str,
) -> Result<Vec<ChatMessage>, sqlx::Error> {
    let Some(revision) = load_revision(&mut *pool.acquire().await?, agent_id).await? else {
        return Ok(Vec::new());
    };
    let mut out = Vec::with_capacity(revision.row_count());
    let inherited = revision.visible_parent_rows().iter();
    for row in inherited.chain(&revision.own_rows) {
        match serde_json::from_str(&row.message_json) {
            Ok(m) => out.push(m),
            Err(e) => warn!(agent_id = %agent_id, error = %e, "Corrupted history entry, skipping"),
        }
    }
    Ok(out)
}

/// Raw history entries for the API, ordered by seq (`created_at` ties by second).
pub async fn get_history_entries(
    pool: &SqlitePool,
    agent_id: &str,
    limit: i64,
    offset: i64,
    order: HistoryOrder,
) -> Result<Vec<serde_json::Value>, sqlx::Error> {
    get_history_entries_before(pool, agent_id, limit, offset, order, None).await
}

/// One page of entries, optionally before an exclusive seq cursor.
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
            shown: crate::history_projection::take_shown(&mut val),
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

/// Stable UUID for one own history seq, used to survive compaction re-sequencing.
pub async fn get_history_row_id_by_seq(
    pool: &SqlitePool,
    agent_id: &str,
    seq: i64,
) -> Result<Option<String>, sqlx::Error> {
    sqlx::query_scalar("SELECT id FROM agent_history WHERE agent_id = ? AND seq = ?")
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
    row_seq(&mut *pool.acquire().await?, agent_id, row_id).await
}

async fn row_seq(
    conn: &mut SqliteConnection,
    agent_id: &str,
    row_id: &str,
) -> Result<Option<i64>, sqlx::Error> {
    sqlx::query_scalar("SELECT seq FROM agent_history WHERE agent_id = ? AND id = ?")
        .bind(agent_id)
        .bind(row_id)
        .fetch_optional(conn)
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
        "SELECT h.id, h.seq, h.message_json, h.from_label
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
    config: &SkillsConfig,
    agent_id: &str,
    row_id: &str,
) -> Result<Option<(u64, i64)>, sqlx::Error> {
    revert_history_from_anchor(pool, config, agent_id, row_id, None).await
}

pub async fn revert_owned_history_from_anchor(
    pool: &SqlitePool,
    config: &SkillsConfig,
    agent_id: &str,
    row_id: &str,
    message_id: &str,
    user_id: &str,
) -> Result<Option<(u64, i64)>, sqlx::Error> {
    revert_history_from_anchor(pool, config, agent_id, row_id, Some((message_id, user_id))).await
}

async fn revert_history_from_anchor(
    pool: &SqlitePool,
    config: &SkillsConfig,
    agent_id: &str,
    row_id: &str,
    owner: Option<(&str, &str)>,
) -> Result<Option<(u64, i64)>, sqlx::Error> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    if let Some((message_id, user_id)) = owner {
        if owned_history_anchor(&mut tx, agent_id, message_id, user_id)
            .await?
            .is_none_or(|(id, _)| id != row_id)
        {
            return Ok(None);
        }
    }
    let Some(seq) = row_seq(&mut tx, agent_id, row_id).await? else {
        return Ok(None);
    };
    detach_forks(&mut tx, agent_id, seq).await?;
    // Ended forks lose rows that their thinking followed: see promotion.
    sqlx::query(
        "UPDATE agent_prefix SET reason = 'cut' WHERE agent_id IN (SELECT id FROM agents
           WHERE ephemeral_parent_id = ? AND ephemeral_history_snapshot_rowid >= ?)",
    )
    .bind(agent_id)
    .bind(seq)
    .execute(&mut *tx)
    .await?;
    let lost = replay::lost_from(&mut tx, &config.canvas_id, agent_id, seq, false).await?;
    let deleted = sqlx::query("DELETE FROM agent_history WHERE agent_id = ? AND seq >= ?")
        .bind(agent_id)
        .bind(seq)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    sqlx::query(
        "DELETE FROM thinking_exclusions WHERE agent_id = ?1
         AND NOT EXISTS (SELECT 1 FROM agent_history WHERE agent_id = ?1)
         AND NOT EXISTS (SELECT 1 FROM agents WHERE id = ?1 AND ephemeral_history_snapshot_rowid IS NOT NULL)",
    )
    .bind(agent_id)
    .execute(&mut *tx)
    .await?;
    super::prefix::clear_sent_on(&mut tx, agent_id).await?;
    replay::replay_on(&mut tx, config, agent_id, seq, &lost, false).await?;
    tx.commit().await?;
    Ok(Some((deleted, seq)))
}

/// Replace all of `agent_id`'s rows with `summary` followed by `tail` under
/// fresh seqs (never reused: clients dedup on them). Live fork snapshots are
/// remapped to the last surviving row at or under their old bound. The
/// agent's prefix goes in the same commit: its next request starts an epoch.
async fn rewrite_history(
    conn: &mut SqliteConnection,
    agent_id: &str,
    summary: &ChatMessage,
    tail: Vec<HistoryRevisionRow>,
    clear_own_bound: bool,
) -> Result<(), sqlx::Error> {
    let summary_json = serde_json::to_string(summary).map_err(serialize_error)?;
    // Seq order already reads summary-then-tail; pin `created_at` before the tail too.
    let summary_ts = tail
        .iter()
        .map(|row| row.created_at)
        .min()
        .map_or_else(now, |earliest| earliest.saturating_sub(1));
    detach_forks(conn, agent_id, 1).await?;
    sqlx::query("DELETE FROM agent_history WHERE agent_id = ?")
        .bind(agent_id)
        .execute(&mut *conn)
        .await?;
    let summary_seq = insert_row(
        &mut *conn,
        &new_id(),
        agent_id,
        &summary_json,
        None,
        Some("system"),
        summary_ts,
        Some(HistoryOrigin::Compaction.as_str()),
        None,
    )
    .await?;
    super::prefix::delete_prefix_on(&mut *conn, agent_id).await?;
    if clear_own_bound && tail.is_empty() {
        sqlx::query("DELETE FROM thinking_exclusions WHERE agent_id = ?")
            .bind(agent_id)
            .execute(&mut *conn)
            .await?;
    }
    let mut seq_map = Vec::with_capacity(tail.len());
    let mut exclusions = BTreeSet::new();
    for row in tail {
        let new_seq = row.store(conn, agent_id).await?;
        // A new summary changes the prefix of every retained signed block.
        let digests = serde_json::from_str(&row.message_json)
            .map(|message| crate::reasoning::native_thinking_digests(&message))
            .unwrap_or_default();
        exclusions.extend(digests.iter().cloned());
        seq_map.push((row.seq, new_seq, digests));
    }
    super::thinking_exclusions::record(&mut *conn, agent_id, &exclusions).await?;

    // An unremapped fork would inherit an empty view: every new seq sits above
    // any pre-compaction bound.
    let forks: Vec<(String, i64, bool)> = sqlx::query_as(
        "SELECT id, ephemeral_history_snapshot_rowid, status != 'terminated' FROM agents
         WHERE ephemeral_parent_id = ? AND ephemeral_history_snapshot_rowid > 0",
    )
    .bind(agent_id)
    .fetch_all(&mut *conn)
    .await?;
    for (fork_id, bound, active) in forks {
        let mut new_bound = summary_seq;
        exclusions.clear();
        for (old, new, digests) in &seq_map {
            if *old > bound {
                break;
            }
            new_bound = *new;
            exclusions.extend(digests.iter().cloned());
        }
        if active {
            exclusions.extend(
                super::thinking_exclusions::before_summary(conn, &fork_id, summary_seq).await?,
            );
        }
        super::thinking_exclusions::record(&mut *conn, &fork_id, &exclusions).await?;
        if new_bound != bound {
            sqlx::query("UPDATE agents SET ephemeral_history_snapshot_rowid = ? WHERE id = ?")
                .bind(new_bound)
                .bind(&fork_id)
                .execute(&mut *conn)
                .await?;
        }
    }

    // The summary covers what this agent inherited; keeping the bound would
    // re-prepend that prefix and re-summarize it every turn.
    if clear_own_bound {
        sqlx::query("UPDATE agents SET ephemeral_history_snapshot_rowid = NULL WHERE id = ?")
            .bind(agent_id)
            .execute(&mut *conn)
            .await?;
    }
    Ok(())
}

/// Replace all history for an agent with a single compacted summary.
pub async fn replace_history_with_summary(
    pool: &SqlitePool,
    agent_id: &str,
    summary_message: &ChatMessage,
) -> Result<(), sqlx::Error> {
    let mut tx = pool.begin().await?;
    rewrite_history(&mut tx, agent_id, summary_message, Vec::new(), true).await?;
    tx.commit().await
}

/// Replace rows before `tail_start_seq` with one summary; tail rows keep
/// their metadata and are reinserted after it.
pub async fn replace_history_prefix_with_summary(
    pool: &SqlitePool,
    agent_id: &str,
    summary_message: &ChatMessage,
    tail_start_seq: i64,
) -> Result<(), sqlx::Error> {
    if tail_start_seq <= 0 {
        // Seqs are ≥1; non-positive means a broken index→seq translation —
        // refuse rather than silently replace nothing.
        return Err(sqlx::Error::Protocol(format!(
            "replace_history_prefix_with_summary called with non-positive tail_start_rowid {} for agent {}",
            tail_start_seq, agent_id
        )));
    }
    let mut tx = pool.begin().await?;
    let tail = fetch_rows(&mut tx, agent_id, tail_start_seq..=i64::MAX).await?;
    rewrite_history(&mut tx, agent_id, summary_message, tail, false).await?;
    tx.commit().await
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
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let current = load_history_snapshot_on(&mut tx, &revision.agent_id)
        .await?
        .ok_or(HistoryCommitError::AgentMissing)?;
    let Some(appended_rows) = current.revision.append_only_suffix_from(revision) else {
        return Err(HistoryCommitError::Conflict {
            expected_rows: revision.row_count(),
            actual_rows: current.revision.row_count(),
        });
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
            return Err(sqlx::Error::Protocol("projected tail row count mismatch".into()).into());
        }
        for (row, message) in tail_rows.iter_mut().zip(projected) {
            let original: serde_json::Value = serde_json::from_str(&row.message_json)
                .map_err(|e| sqlx::Error::Protocol(e.to_string()))?;
            let mut projected =
                serde_json::to_value(message).map_err(|e| sqlx::Error::Protocol(e.to_string()))?;
            crate::history_projection::carry(&original, &mut projected);
            row.message_json = projected.to_string();
        }
    }
    tail_rows.extend_from_slice(appended_rows);
    let whole = matches!(mode, HistoryCompactionMode::WholeReplace);
    rewrite_history(
        &mut tx,
        &revision.agent_id,
        summary_message,
        tail_rows,
        whole,
    )
    .await?;
    tx.commit().await?;
    Ok(appended_count)
}

/// Ascending seqs of the agent's own rows; compaction maps index→tail-start
/// seq (excludes inherited parent rows).
pub async fn get_own_history_rowids(
    pool: &SqlitePool,
    agent_id: &str,
) -> Result<Vec<i64>, sqlx::Error> {
    sqlx::query_scalar("SELECT seq FROM agent_history WHERE agent_id = ? ORDER BY seq ASC")
        .bind(agent_id)
        .fetch_all(pool)
        .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fork_seeding_drops_a_trailing_truncation_notice() {
        let row = |msg: &ChatMessage, label: &str| HistoryRevisionRow {
            seq: 0,
            id: String::new(),
            message_json: serde_json::to_string(msg).unwrap(),
            message_id: None,
            from_label: Some(label.to_string()),
            created_at: 0,
            origin: None,
            notice: None,
        };
        let revision = HistoryRevision {
            agent_id: "fork".into(),
            status: "idle".into(),
            parent_id: Some("parent".into()),
            snapshot_seq: Some(3),
            parent_rows: vec![
                row(&ChatMessage::user("ask"), "user:u1:t"),
                row(&ChatMessage::assistant("half"), "self"),
                row(&crate::executor::truncation_notice(), "system"),
            ],
            own_rows: Vec::new(),
        };
        let visible = revision.visible_parent_rows();
        assert_eq!(visible.len(), 2);
        assert_eq!(visible[1].from_label.as_deref(), Some("self"));
    }

    async fn say(pool: &SqlitePool, agent: &str, text: &str) -> i64 {
        let msg = ChatMessage::assistant(text);
        let row = append_history_message(pool, agent, &msg, None, Some("self"));
        row.await.unwrap().seq
    }

    async fn fork(pool: &SqlitePool, parent: &str, snapshot: i64) -> Agent {
        let snapshot = Some(snapshot);
        crate::db::create_ephemeral_agent(
            pool, "fork", None, None, None, None, None, None, parent, snapshot,
        )
        .await
        .unwrap()
    }

    async fn texts(pool: &SqlitePool, agent: &str) -> Vec<String> {
        let rows = get_history_messages(pool, agent).await.unwrap();
        let texts = rows.iter().map(|row| row.content.joined_texts().unwrap());
        texts.collect()
    }

    #[tokio::test]
    async fn forks_that_may_have_sent_changed_rows_keep_them() {
        use crate::prefix::{Baked, NoticeKind};
        for compacts in [true, false] {
            let pool = crate::test_support::pool().await;
            let parent = crate::test_support::agent(&pool, "parent").await.id;
            say(&pool, &parent, "p1").await;
            let meta = RowMeta {
                from_label: Some("system"),
                notice: Some(Notice {
                    kind: NoticeKind::Github,
                    value: serde_json::json!(["a/b"]),
                }),
                ..Default::default()
            };
            let told = ChatMessage::system("p2");
            let told = append_history_row(&pool, &parent, &told, &[], meta).await;
            let snapshot = say(&pool, &parent, "p3").await;

            let [sent, sending, fresh, ended] = [
                fork(&pool, &parent, snapshot).await.id,
                fork(&pool, &parent, snapshot).await.id,
                fork(&pool, &parent, snapshot).await.id,
                fork(&pool, &parent, snapshot).await.id,
            ];
            let mut own = Vec::new();
            for id in [&sent, &sending, &fresh, &ended] {
                let seq = say(&pool, id, "own").await;
                own.push(get_history_row_id_by_seq(&pool, id, seq).await.unwrap());
            }
            for id in [&sent, &ended] {
                let new = crate::db::NewPrefix {
                    instructions: &Default::default(),
                    system: "system",
                    tools: "tools",
                    baked: &Baked::new(),
                    idle: false,
                };
                let stored = crate::db::commit_prefix(&pool, id, None, new).await;
                assert_eq!(stored.unwrap(), crate::db::Committed::Stored);
            }
            let status = "UPDATE agents SET status = ? WHERE id = ?";
            for (status_is, id) in [("executing", &sending), ("terminated", &ended)] {
                let update = sqlx::query(status).bind(status_is).bind(id);
                update.execute(&pool).await.unwrap();
            }

            let summary = ChatMessage::system("summary");
            let (left, replaced) = if compacts {
                let tail = replace_history_prefix_with_summary(&pool, &parent, &summary, snapshot);
                tail.await.unwrap();
                (vec!["summary", "p3", "own"], ["summary", "p3"].as_slice())
            } else {
                let anchor = get_history_row_id_by_seq(&pool, &parent, told.unwrap().seq);
                let anchor = anchor.await.unwrap().unwrap();
                let cut =
                    revert_history_from_row_id(&pool, &Default::default(), &parent, &anchor).await;
                assert_eq!(cut.unwrap().unwrap().0, 2);
                (vec!["p1", "own"], ["p1"].as_slice())
            };
            assert_eq!(texts(&pool, &parent).await, replaced);
            for id in [&fresh, &ended] {
                assert_eq!(texts(&pool, id).await, left, "{id} sends what is left");
            }
            for again in [false, true] {
                for (id, own) in [(&sent, &own[0]), (&sending, &own[1])] {
                    assert_eq!(texts(&pool, id).await, ["p1", "p2", "p3", "own"]);
                    let fact = crate::db::latest_notice(&pool, id, NoticeKind::Github);
                    assert_eq!(fact.await.unwrap(), Some(serde_json::json!(["a/b"])));
                    let last = get_latest_history_rowid(&pool, id).await.unwrap().unwrap();
                    let last = get_history_row_id_by_seq(&pool, id, last).await.unwrap();
                    assert_eq!(&last, own, "its own rows keep their identity");
                }
                if !again {
                    // Ended ones have to survive it, too.
                    let end = sqlx::query(status).bind("terminated").bind(&sent);
                    end.execute(&pool).await.unwrap();
                    let whole = replace_history_with_summary(&pool, &parent, &summary);
                    whole.await.unwrap();
                }
            }
        }
    }

    #[tokio::test]
    async fn readers_still_see_all_of_the_rows_that_a_compaction_keeps() {
        let pool = crate::test_support::pool().await;
        let id = crate::test_support::agent(&pool, "agent").await.id;
        say(&pool, &id, "summarized").await;
        let meta = RowMeta {
            from_label: Some("self"),
            shown: Some(serde_json::json!([{"Text":"cut before"}])),
            ..Default::default()
        };
        let excerpt = ChatMessage::assistant("excerpt");
        let kept = append_history_row(&pool, &id, &excerpt, &[], meta).await;
        say(&pool, &id, "cut now").await;
        say(&pool, &id, "a call").await;
        let snapshot = get_history_snapshot(&pool, &id).await.unwrap().unwrap();
        let mode = HistoryCompactionMode::PrefixKeepTail {
            tail_start_seq: kept.unwrap().seq,
        };
        // A tool row becomes a record, which has another role.
        let tail = [excerpt.clone(), excerpt, ChatMessage::user("a record")];
        let summary = ChatMessage::system("summary");
        let revision = &snapshot.revision;
        commit_history_compaction_with_tail(&pool, revision, &summary, mode, &tail)
            .await
            .unwrap();
        let sent = ["summary", "excerpt", "excerpt", "a record"];
        assert_eq!(texts(&pool, &id).await, sent);
        let entries = get_history_entries(&pool, &id, 10, 0, HistoryOrder::Asc);
        let entries = entries.await.unwrap();
        let shown = entries.iter().map(|entry| &entry["content"][0]["Text"]);
        assert!(shown.eq(["summary", "cut before", "cut now", "a record"]));
    }

    #[tokio::test]
    async fn corrupt_rows_are_skipped_by_messages_and_fatal_to_snapshots() {
        let pool = crate::test_support::pool().await;
        let parent = crate::test_support::agent(&pool, "parent").await;
        say(&pool, &parent.id, "p1").await;
        let bad_parent = say(&pool, &parent.id, "lost").await;
        let snapshot = say(&pool, &parent.id, "p2").await;
        let fork = fork(&pool, &parent.id, snapshot).await;
        say(&pool, &fork.id, "o1").await;
        let bad_own = say(&pool, &fork.id, "lost").await;
        say(&pool, &fork.id, "o2").await;
        for seq in [bad_parent, bad_own] {
            sqlx::query("UPDATE agent_history SET message_json = '{corrupt' WHERE seq = ?")
                .bind(seq)
                .execute(&pool)
                .await
                .unwrap();
        }

        let got = get_history_messages(&pool, &fork.id).await.unwrap();
        let expected = ["p1", "p2", "o1", "o2"].map(ChatMessage::assistant);
        assert_eq!(
            serde_json::to_string(&got).unwrap(),
            serde_json::to_string(&expected).unwrap()
        );
        // The inherited row fails first; once it is gone, the fork's own does.
        for (agent, seq) in [(&parent.id, bad_parent), (&fork.id, bad_own)] {
            let id = get_history_row_id_by_seq(&pool, agent, seq).await.unwrap();
            let expected = format!("Corrupted history entry {}", id.unwrap());
            let err = get_history_snapshot(&pool, &fork.id).await.unwrap_err();
            assert!(err.to_string().contains(&expected), "{err}");
            sqlx::query("DELETE FROM agent_history WHERE seq = ?")
                .bind(seq)
                .execute(&pool)
                .await
                .unwrap();
        }
        get_history_snapshot(&pool, &fork.id).await.unwrap();
    }
}
