use crate::db::models::*;
use sqlx::{SqliteConnection, SqlitePool};
use std::str::FromStr;
use tracing::warn;

use super::{new_id, now};

fn row_to_message(r: MessageRow) -> Message {
    // Legacy rows a downgraded writer might leave: 'priority' msg_type maps
    // to standard + priority urgency (migration 018 backfills the rest).
    let (msg_type, legacy_priority) = if r.msg_type == "priority" {
        (MessageType::Standard, true)
    } else {
        let t = MessageType::from_str(&r.msg_type).unwrap_or_else(|_| {
            warn!(id = %r.id, msg_type = %r.msg_type, "Invalid message type, defaulting to Standard");
            MessageType::Standard
        });
        (t, false)
    };
    let urgency = if legacy_priority {
        Urgency::Priority
    } else {
        Urgency::from_str(&r.urgency).unwrap_or_else(|_| {
            warn!(id = %r.id, urgency = %r.urgency, "Invalid urgency, defaulting to Normal");
            Urgency::Normal
        })
    };
    let sender = match (r.sender_kind.as_str(), r.sender_id) {
        ("agent", Some(id)) => MessageSender::Agent(id),
        ("user", Some(id)) => MessageSender::User(id),
        ("user", None) => MessageSender::User("unknown".to_string()), // legacy data
        ("system", _) => MessageSender::System,
        (kind, _) => {
            warn!(id = %r.id, sender_kind = %kind, "Unknown sender_kind, defaulting to System");
            MessageSender::System
        }
    };
    Message {
        id: r.id,
        sender,
        to_agent: r.to_agent,
        msg_type,
        urgency,
        workstream: r.workstream,
        payload: r.payload,
        callback_id: r.callback_id,
        processed: r.processed != 0,
        created_at: r.created_at,
        attachments: r
            .attachments
            .as_deref()
            .and_then(|s| serde_json::from_str(s).ok()),
    }
}

const MESSAGE_COLUMNS: &str = "id, sender_kind, sender_id, to_agent, msg_type, urgency, workstream, payload, callback_id, processed, created_at, attachments";

/// Message fields from any sender to an agent. Attachments are stored as a
/// JSON path array; the executor resolves them at processing time.
pub struct NewMessage<'a> {
    pub sender: &'a MessageSender,
    pub to_agent: &'a str,
    pub msg_type: MessageType,
    pub urgency: Urgency,
    pub workstream: Option<&'a str>,
    pub payload: &'a str,
    pub callback_id: Option<&'a str>,
    pub attachments: Option<&'a [String]>,
}

impl<'a> NewMessage<'a> {
    pub fn new(sender: &'a MessageSender, to_agent: &'a str, payload: &'a str) -> Self {
        Self {
            sender,
            to_agent,
            msg_type: MessageType::Standard,
            urgency: Urgency::Normal,
            workstream: None,
            payload,
            callback_id: None,
            attachments: None,
        }
    }
}

/// Create a message from any sender to an agent.
pub async fn create_message<'e, E>(
    executor: E,
    message: NewMessage<'_>,
) -> Result<Message, sqlx::Error>
where
    E: sqlx::Executor<'e, Database = sqlx::Sqlite>,
{
    insert_message(executor, new_id(), message).await
}

pub(super) async fn insert_message<'e, E>(
    executor: E,
    id: String,
    message: NewMessage<'_>,
) -> Result<Message, sqlx::Error>
where
    E: sqlx::Executor<'e, Database = sqlx::Sqlite>,
{
    let NewMessage {
        sender,
        to_agent,
        msg_type,
        urgency,
        workstream,
        payload,
        callback_id,
        attachments,
    } = message;
    let ts = now();
    let attachments_json = attachments.map(|a| serde_json::to_string(a).unwrap());

    sqlx::query(
        "INSERT INTO messages (id, to_agent, msg_type, urgency, workstream, payload, callback_id, processed, created_at, attachments, sender_kind, sender_id)
         VALUES (?, ?, ?, ?, ?, ?, ?, 0, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(to_agent)
    .bind(msg_type.as_str())
    .bind(urgency.as_str())
    .bind(workstream)
    .bind(payload)
    .bind(callback_id)
    .bind(ts)
    .bind(&attachments_json)
    .bind(sender.kind_str())
    .bind(sender.id())
    .execute(executor)
    .await?;

    Ok(Message {
        id,
        sender: sender.clone(),
        to_agent: to_agent.to_string(),
        msg_type,
        urgency,
        workstream: workstream.map(String::from),
        payload: payload.to_string(),
        callback_id: callback_id.map(String::from),
        processed: false,
        created_at: ts,
        attachments: attachments.map(|a| a.to_vec()),
    })
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum ReservedMessageError {
    #[error("Reservation is not eligible")]
    Invalid,
    #[error("Reserved message ID already exists")]
    Collision,
    #[error(transparent)]
    Database(#[from] sqlx::Error),
}

pub(crate) async fn is_active_message_recipient<'e, E>(
    executor: E,
    recipient: &str,
) -> Result<bool, sqlx::Error>
where
    E: sqlx::Executor<'e, Database = sqlx::Sqlite>,
{
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM agents WHERE id = ? AND status != 'terminated')",
    )
    .bind(recipient)
    .fetch_one(executor)
    .await
}

// The caller holds BEGIN IMMEDIATE through the subsequent INSERT.
pub(super) async fn check_reserved_insert(
    conn: &mut SqliteConnection,
    recipient: &str,
    message_id: &str,
) -> Result<(), ReservedMessageError> {
    if !is_active_message_recipient(&mut *conn, recipient).await? {
        return Err(ReservedMessageError::Invalid);
    }
    let exists: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM messages WHERE id = ?)")
        .bind(message_id)
        .fetch_one(conn)
        .await?;
    if exists {
        return Err(ReservedMessageError::Collision);
    }
    Ok(())
}

pub(crate) async fn publish_user_message(
    pool: &SqlitePool,
    reserved_id: Option<String>,
    urgency: Urgency,
    sender: &MessageSender,
    recipient: &str,
    payload: &str,
    attachments: Option<&[String]>,
    interrupt_map: &crate::InterruptMap,
) -> Result<(Message, crate::db::StoppedRequests), ReservedMessageError> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    if let Some(id) = &reserved_id {
        check_reserved_insert(&mut tx, recipient, id).await?;
    }
    if urgency.is_priority() {
        crate::interrupt::signal(
            interrupt_map,
            recipient,
            crate::interrupt::InterruptCause::PriorityMessage,
        );
    }
    let message = insert_message(
        &mut *tx,
        reserved_id.unwrap_or_else(new_id),
        NewMessage {
            urgency,
            attachments,
            ..NewMessage::new(sender, recipient, payload)
        },
    )
    .await?;
    let stopped =
        crate::authorization::lineage::stop_on_input(&mut tx, interrupt_map, &message.id, payload)
            .await?;
    tx.commit().await?;
    Ok((message, stopped))
}

/// Like `create_message`, but inserts only while the recipient exists and is
/// not terminated; `None` otherwise. Closes the terminate-vs-deliver race.
pub async fn create_message_if_recipient_active(
    pool: &SqlitePool,
    sender: &MessageSender,
    to_agent: &str,
    msg_type: MessageType,
    urgency: Urgency,
    workstream: Option<&str>,
    payload: &str,
    callback_id: Option<&str>,
    attachments: Option<&[String]>,
) -> Result<Option<Message>, sqlx::Error> {
    let id = new_id();
    let ts = now();
    let attachments_json = attachments.map(|a| serde_json::to_string(a).unwrap());

    let result = sqlx::query(
        "INSERT INTO messages (id, to_agent, msg_type, urgency, workstream, payload, callback_id, processed, created_at, attachments, sender_kind, sender_id)
         SELECT ?, ?, ?, ?, ?, ?, ?, 0, ?, ?, ?, ?
         WHERE EXISTS (SELECT 1 FROM agents WHERE id = ? AND status != 'terminated')",
    )
    .bind(&id)
    .bind(to_agent)
    .bind(msg_type.as_str())
    .bind(urgency.as_str())
    .bind(workstream)
    .bind(payload)
    .bind(callback_id)
    .bind(ts)
    .bind(&attachments_json)
    .bind(sender.kind_str())
    .bind(sender.id())
    .bind(to_agent)
    .execute(pool)
    .await?;

    if result.rows_affected() == 0 {
        return Ok(None);
    }

    Ok(Some(Message {
        id,
        sender: sender.clone(),
        to_agent: to_agent.to_string(),
        msg_type,
        urgency,
        workstream: workstream.map(String::from),
        payload: payload.to_string(),
        callback_id: callback_id.map(String::from),
        processed: false,
        created_at: ts,
        attachments: attachments.map(|a| a.to_vec()),
    }))
}

/// Class rank shared by dequeue and any ordering asserts: within an urgency
/// tier, callback_response, callback_failed, callback_request, system, then
/// standard/invite; callback_request outranks system so a fresh agent reads
/// its spawn task before any nudge about it.
const CLASS_RANK_SQL: &str = "CASE msg_type
    WHEN 'callback_response' THEN 1
    WHEN 'callback_failed' THEN 2
    WHEN 'callback_request' THEN 3
    WHEN 'system' THEN 4
    ELSE 5
END";

/// Oldest unprocessed message, two-key ordered: urgency first (priority
/// beats everything, so an urgent ask precedes an urgent standard), then
/// class rank, then FIFO. Only normal-urgency standard/invite classes
/// respect the workstream filter; urgency bypasses it.
pub async fn get_next_message(
    pool: &SqlitePool,
    agent_id: &str,
    workstream: Option<&str>,
) -> Result<Option<Message>, sqlx::Error> {
    get_next_message_with_executor(pool, agent_id, workstream).await
}

async fn get_next_message_with_executor<'e, E>(
    executor: E,
    agent_id: &str,
    workstream: Option<&str>,
) -> Result<Option<Message>, sqlx::Error>
where
    E: sqlx::Executor<'e, Database = sqlx::Sqlite>,
{
    let row = match workstream {
        Some(ws) => {
            sqlx::query_as::<_, MessageRow>(&format!(
                "SELECT {MESSAGE_COLUMNS} FROM messages
                 WHERE to_agent = ? AND processed = 0
                   AND (urgency = 'priority'
                        OR msg_type IN ('callback_response', 'callback_failed', 'callback_request', 'system')
                        OR workstream = ?)
                 ORDER BY (urgency = 'priority') DESC, {CLASS_RANK_SQL} ASC, created_at ASC
                 LIMIT 1"
            ))
            .bind(agent_id)
            .bind(ws)
            .fetch_optional(executor)
            .await?
        }
        None => {
            sqlx::query_as::<_, MessageRow>(&format!(
                "SELECT {MESSAGE_COLUMNS} FROM messages
                 WHERE to_agent = ? AND processed = 0
                 ORDER BY (urgency = 'priority') DESC, {CLASS_RANK_SQL} ASC, created_at ASC
                 LIMIT 1"
            ))
            .bind(agent_id)
            .fetch_optional(executor)
            .await?
        }
    };
    Ok(row.map(row_to_message))
}

/// Next eligible message plus pending same-class messages as one FIFO batch
/// (rapid sends collapse into one turn); head matches `get_next_message`
/// ordering. Batching arms: user standard (normal or urgent, any user) and
/// urgent agent standard (same sender only); everything else turns solo.
/// Normal standard respects the workstream filter, urgent bypasses it.
pub async fn get_next_message_batch(
    pool: &SqlitePool,
    agent_id: &str,
    workstream: Option<&str>,
) -> Result<Vec<Message>, sqlx::Error> {
    let mut connection = pool.acquire().await?;
    get_next_message_batch_with_connection(&mut connection, agent_id, workstream).await
}

pub(super) async fn get_next_message_batch_with_connection(
    connection: &mut sqlx::SqliteConnection,
    agent_id: &str,
    workstream: Option<&str>,
) -> Result<Vec<Message>, sqlx::Error> {
    let head = match get_next_message_with_executor(&mut *connection, agent_id, workstream).await? {
        Some(m) => m,
        None => return Ok(Vec::new()),
    };

    // Batch only standard-class runs: any-user for user heads (normal and
    // urgent alike), same-sender-only for urgent agent heads (agent standard
    // traffic must not fold into another sender's turn). Callback/system/
    // invite classes and normal agent messages turn solo.
    enum BatchArm<'a> {
        UserNormal,
        UserUrgent,
        AgentUrgent(&'a str),
    }
    let arm = match (&head.sender, &head.msg_type, head.urgency) {
        (MessageSender::User(_), MessageType::Standard, Urgency::Normal) => BatchArm::UserNormal,
        (MessageSender::User(_), MessageType::Standard, Urgency::Priority) => BatchArm::UserUrgent,
        (MessageSender::Agent(id), MessageType::Standard, Urgency::Priority) => {
            BatchArm::AgentUrgent(id)
        }
        _ => return Ok(vec![head]),
    };

    // Same-class pending messages, FIFO order; `id != ?` excludes the head
    // (re-prepended below) so it leads even on created_at ties.
    let rest: Vec<MessageRow> = match (arm, workstream) {
        (BatchArm::UserNormal, Some(ws)) => {
            sqlx::query_as::<_, MessageRow>(&format!(
                "SELECT {MESSAGE_COLUMNS} FROM messages
                 WHERE to_agent = ? AND processed = 0 AND msg_type = 'standard'
                   AND urgency = 'normal' AND sender_kind = 'user'
                   AND workstream = ? AND id != ?
                 ORDER BY created_at ASC, id ASC"
            ))
            .bind(agent_id)
            .bind(ws)
            .bind(&head.id)
            .fetch_all(&mut *connection)
            .await?
        }
        (BatchArm::UserNormal, None) => {
            sqlx::query_as::<_, MessageRow>(&format!(
                "SELECT {MESSAGE_COLUMNS} FROM messages
                 WHERE to_agent = ? AND processed = 0 AND msg_type = 'standard'
                   AND urgency = 'normal' AND sender_kind = 'user' AND id != ?
                 ORDER BY created_at ASC, id ASC"
            ))
            .bind(agent_id)
            .bind(&head.id)
            .fetch_all(&mut *connection)
            .await?
        }
        // Urgent arms bypass the workstream filter, like the dequeue.
        (BatchArm::UserUrgent, _) => {
            sqlx::query_as::<_, MessageRow>(&format!(
                "SELECT {MESSAGE_COLUMNS} FROM messages
                 WHERE to_agent = ? AND processed = 0 AND msg_type = 'standard'
                   AND urgency = 'priority' AND sender_kind = 'user' AND id != ?
                 ORDER BY created_at ASC, id ASC"
            ))
            .bind(agent_id)
            .bind(&head.id)
            .fetch_all(&mut *connection)
            .await?
        }
        (BatchArm::AgentUrgent(sender_id), _) => {
            sqlx::query_as::<_, MessageRow>(&format!(
                "SELECT {MESSAGE_COLUMNS} FROM messages
                 WHERE to_agent = ? AND processed = 0 AND msg_type = 'standard'
                   AND urgency = 'priority' AND sender_kind = 'agent'
                   AND sender_id = ? AND id != ?
                 ORDER BY created_at ASC, id ASC"
            ))
            .bind(agent_id)
            .bind(sender_id)
            .bind(&head.id)
            .fetch_all(&mut *connection)
            .await?
        }
    };

    let mut out = Vec::with_capacity(rest.len() + 1);
    out.push(head);
    out.extend(rest.into_iter().map(row_to_message));
    Ok(out)
}

pub async fn mark_message_processed(pool: &SqlitePool, id: &str) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE messages SET processed = 1 WHERE id = ?")
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Mark all `ids` processed in one statement, so a crash mid-batch can't
/// leave siblings re-deliverable after their content already landed in the
/// turn. No-op on an empty slice.
pub async fn mark_messages_processed(pool: &SqlitePool, ids: &[String]) -> Result<(), sqlx::Error> {
    if ids.is_empty() {
        return Ok(());
    }
    let placeholders = "?,".repeat(ids.len());
    let placeholders = placeholders.trim_end_matches(',');
    let sql = format!("UPDATE messages SET processed = 1 WHERE id IN ({placeholders})");
    let mut q = sqlx::query(&sql);
    for id in ids {
        q = q.bind(id);
    }
    q.execute(pool).await?;
    Ok(())
}

/// Get messages in an agent's inbox.
pub async fn get_agent_inbox(
    pool: &SqlitePool,
    agent_id: &str,
    include_processed: bool,
) -> Result<Vec<Message>, sqlx::Error> {
    if include_processed {
        sqlx::query_as::<_, MessageRow>(&format!(
            "SELECT {MESSAGE_COLUMNS}
             FROM messages WHERE to_agent = ? ORDER BY created_at ASC"
        ))
        .bind(agent_id)
        .fetch_all(pool)
        .await
        .map(|rows| rows.into_iter().map(row_to_message).collect())
    } else {
        sqlx::query_as::<_, MessageRow>(&format!(
            "SELECT {MESSAGE_COLUMNS}
             FROM messages WHERE to_agent = ? AND processed = 0 ORDER BY created_at ASC"
        ))
        .bind(agent_id)
        .fetch_all(pool)
        .await
        .map(|rows| rows.into_iter().map(row_to_message).collect())
    }
}

/// Get messages sent by an agent (outbox).
pub async fn get_agent_outbox(
    pool: &SqlitePool,
    agent_id: &str,
    limit: i64,
    offset: i64,
) -> Result<Vec<Message>, sqlx::Error> {
    sqlx::query_as::<_, MessageRow>(&format!(
        "SELECT {MESSAGE_COLUMNS}
         FROM messages WHERE sender_kind = 'agent' AND sender_id = ? ORDER BY created_at DESC LIMIT ? OFFSET ?"
    ))
    .bind(agent_id)
    .bind(limit)
    .bind(offset)
    .fetch_all(pool)
    .await
    .map(|rows| rows.into_iter().map(row_to_message).collect())
}

/// Delete an unprocessed message; false if not found or already processed.
pub async fn delete_unprocessed_message(
    pool: &SqlitePool,
    msg_id: &str,
) -> Result<bool, sqlx::Error> {
    let result = sqlx::query("DELETE FROM messages WHERE id = ? AND processed = 0")
        .bind(msg_id)
        .execute(pool)
        .await?;
    Ok(result.rows_affected() > 0)
}

/// Delete unprocessed inbox messages from a trigger integration, matched by
/// the `[trigger:<kind>:<id>]` payload prefix the runtime prepends to every
/// fire; already-processed messages stay (they're history already seen).
pub async fn delete_pending_trigger_messages(
    pool: &SqlitePool,
    kind: &str,
    integration_id: &str,
) -> Result<u64, sqlx::Error> {
    let prefix = format!("[trigger:{}:{}]", kind, integration_id);
    let pattern = format!("{}%", prefix);
    let result = sqlx::query("DELETE FROM messages WHERE processed = 0 AND payload LIKE ?")
        .bind(pattern)
        .execute(pool)
        .await?;
    Ok(result.rows_affected())
}

/// Get a message by ID.
pub async fn get_message(pool: &SqlitePool, id: &str) -> Result<Option<Message>, sqlx::Error> {
    sqlx::query_as::<_, MessageRow>(&format!(
        "SELECT {MESSAGE_COLUMNS}
         FROM messages WHERE id = ?"
    ))
    .bind(id)
    .fetch_optional(pool)
    .await
    .map(|opt| opt.map(row_to_message))
}

/// Per non-terminated persistent agent, the latest `standard` message
/// `user_id` sent it, newest first: `(agent_id, created_at)`. Answers to
/// asks, agent/system senders and forks are excluded, so only the user's
/// own sends can reorder the list.
pub async fn list_recent_user_sends(
    pool: &SqlitePool,
    user_id: &str,
    limit: i64,
) -> Result<Vec<(String, i64)>, sqlx::Error> {
    sqlx::query_as(
        "SELECT r.to_agent, r.last_sent
         FROM (
             SELECT to_agent, MAX(created_at) AS last_sent, MAX(rowid) AS last_row
             FROM messages
             WHERE sender_kind = 'user' AND sender_id = ? AND msg_type = 'standard'
             GROUP BY to_agent
         ) r JOIN agents a ON a.id = r.to_agent
         WHERE a.status != 'terminated' AND a.ephemeral_parent_id IS NULL
         ORDER BY r.last_sent DESC, r.last_row DESC
         LIMIT ?",
    )
    .bind(user_id)
    .bind(limit)
    .fetch_all(pool)
    .await
}
