use crate::db::models::*;
use sqlx::SqlitePool;
use std::str::FromStr;
use tracing::warn;

use super::{new_id, now};

fn row_to_message(r: MessageRow) -> Message {
    let msg_type = MessageType::from_str(&r.msg_type).unwrap_or_else(|_| {
        warn!(id = %r.id, msg_type = %r.msg_type, "Invalid message type, defaulting to Standard");
        MessageType::Standard
    });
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

const MESSAGE_COLUMNS: &str = "id, sender_kind, sender_id, to_agent, msg_type, workstream, payload, callback_id, processed, created_at, attachments";

/// Create a message from any sender to an agent. Attachments are stored as a
/// JSON path array; the executor resolves them at processing time.
pub async fn create_message<'e, E>(
    executor: E,
    sender: &MessageSender,
    to_agent: &str,
    msg_type: MessageType,
    workstream: Option<&str>,
    payload: &str,
    callback_id: Option<&str>,
    attachments: Option<&[String]>,
) -> Result<Message, sqlx::Error>
where
    E: sqlx::Executor<'e, Database = sqlx::Sqlite>,
{
    let id = new_id();
    let ts = now();
    let attachments_json = attachments.map(|a| serde_json::to_string(a).unwrap());

    sqlx::query(
        "INSERT INTO messages (id, to_agent, msg_type, workstream, payload, callback_id, processed, created_at, attachments, sender_kind, sender_id)
         VALUES (?, ?, ?, ?, ?, ?, 0, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(to_agent)
    .bind(msg_type.as_str())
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
        workstream: workstream.map(String::from),
        payload: payload.to_string(),
        callback_id: callback_id.map(String::from),
        processed: false,
        created_at: ts,
        attachments: attachments.map(|a| a.to_vec()),
    })
}

/// Like `create_message`, but inserts only while the recipient exists and is
/// not terminated; `None` otherwise. Closes the terminate-vs-deliver race.
pub async fn create_message_if_recipient_active(
    pool: &SqlitePool,
    sender: &MessageSender,
    to_agent: &str,
    msg_type: MessageType,
    workstream: Option<&str>,
    payload: &str,
    callback_id: Option<&str>,
    attachments: Option<&[String]>,
) -> Result<Option<Message>, sqlx::Error> {
    let id = new_id();
    let ts = now();
    let attachments_json = attachments.map(|a| serde_json::to_string(a).unwrap());

    let result = sqlx::query(
        "INSERT INTO messages (id, to_agent, msg_type, workstream, payload, callback_id, processed, created_at, attachments, sender_kind, sender_id)
         SELECT ?, ?, ?, ?, ?, ?, 0, ?, ?, ?, ?
         WHERE EXISTS (SELECT 1 FROM agents WHERE id = ? AND status != 'terminated')",
    )
    .bind(&id)
    .bind(to_agent)
    .bind(msg_type.as_str())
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
        workstream: workstream.map(String::from),
        payload: payload.to_string(),
        callback_id: callback_id.map(String::from),
        processed: false,
        created_at: ts,
        attachments: attachments.map(|a| a.to_vec()),
    }))
}

/// Oldest unprocessed message, priority-ordered: priority, callback_response,
/// callback_failed, callback_request, system, then standard (only standard
/// respects the workstream filter); callback_request outranks system so a
/// fresh agent reads its spawn task before any nudge about it.
pub async fn get_next_message(
    pool: &SqlitePool,
    agent_id: &str,
    workstream: Option<&str>,
) -> Result<Option<Message>, sqlx::Error> {
    let row = match workstream {
        Some(ws) => {
            sqlx::query_as::<_, MessageRow>(&format!(
                "SELECT {MESSAGE_COLUMNS} FROM (
                    SELECT *, 1 as priority FROM messages
                    WHERE to_agent = ? AND processed = 0 AND msg_type = 'priority'
                    UNION ALL
                    SELECT *, 2 as priority FROM messages
                    WHERE to_agent = ? AND processed = 0 AND msg_type = 'callback_response'
                    UNION ALL
                    SELECT *, 3 as priority FROM messages
                    WHERE to_agent = ? AND processed = 0 AND msg_type = 'callback_failed'
                    UNION ALL
                    SELECT *, 4 as priority FROM messages
                    WHERE to_agent = ? AND processed = 0 AND msg_type = 'callback_request'
                    UNION ALL
                    SELECT *, 5 as priority FROM messages
                    WHERE to_agent = ? AND processed = 0 AND msg_type = 'system'
                    UNION ALL
                    SELECT *, 6 as priority FROM messages
                    WHERE to_agent = ? AND processed = 0 AND workstream = ?
                ) ORDER BY priority ASC, created_at ASC LIMIT 1"
            ))
            .bind(agent_id)
            .bind(agent_id)
            .bind(agent_id)
            .bind(agent_id)
            .bind(agent_id)
            .bind(agent_id)
            .bind(ws)
            .fetch_optional(pool)
            .await?
        }
        None => {
            sqlx::query_as::<_, MessageRow>(&format!(
                "SELECT {MESSAGE_COLUMNS} FROM (
                    SELECT *, 1 as priority FROM messages
                    WHERE to_agent = ? AND processed = 0 AND msg_type = 'priority'
                    UNION ALL
                    SELECT *, 2 as priority FROM messages
                    WHERE to_agent = ? AND processed = 0 AND msg_type = 'callback_response'
                    UNION ALL
                    SELECT *, 3 as priority FROM messages
                    WHERE to_agent = ? AND processed = 0 AND msg_type = 'callback_failed'
                    UNION ALL
                    SELECT *, 4 as priority FROM messages
                    WHERE to_agent = ? AND processed = 0 AND msg_type = 'callback_request'
                    UNION ALL
                    SELECT *, 5 as priority FROM messages
                    WHERE to_agent = ? AND processed = 0 AND msg_type = 'system'
                    UNION ALL
                    SELECT *, 6 as priority FROM messages
                    WHERE to_agent = ? AND processed = 0
                ) ORDER BY priority ASC, created_at ASC LIMIT 1"
            ))
            .bind(agent_id)
            .bind(agent_id)
            .bind(agent_id)
            .bind(agent_id)
            .bind(agent_id)
            .bind(agent_id)
            .fetch_optional(pool)
            .await?
        }
    };
    Ok(row.map(row_to_message))
}

/// Next eligible message plus pending same-class user messages as one FIFO
/// batch (rapid user messages collapse into one turn); head matches
/// `get_next_message` ordering. Only user Standard/Priority batch — Standard
/// respects the workstream filter, Priority bypasses it; others turn solo.
pub async fn get_next_message_batch(
    pool: &SqlitePool,
    agent_id: &str,
    workstream: Option<&str>,
) -> Result<Vec<Message>, sqlx::Error> {
    let head = match get_next_message(pool, agent_id, workstream).await? {
        Some(m) => m,
        None => return Ok(Vec::new()),
    };

    // Batch only user-origin Standard/Priority: agent-to-agent traffic also
    // rides Standard, so msg_type alone would wrongly fold it into a user's turn.
    let batch_type = match (&head.sender, &head.msg_type) {
        (MessageSender::User(_), MessageType::Standard) => "standard",
        (MessageSender::User(_), MessageType::Priority) => "priority",
        _ => return Ok(vec![head]),
    };

    // Same-class pending messages, FIFO order; `id != ?` excludes the head
    // (re-prepended below) so it leads even on created_at ties.
    let rest: Vec<MessageRow> = match (batch_type, workstream) {
        ("standard", Some(ws)) => {
            sqlx::query_as::<_, MessageRow>(&format!(
                "SELECT {MESSAGE_COLUMNS} FROM messages
                 WHERE to_agent = ? AND processed = 0 AND msg_type = 'standard'
                   AND sender_kind = 'user' AND workstream = ? AND id != ?
                 ORDER BY created_at ASC, id ASC"
            ))
            .bind(agent_id)
            .bind(ws)
            .bind(&head.id)
            .fetch_all(pool)
            .await?
        }
        ("standard", None) => {
            sqlx::query_as::<_, MessageRow>(&format!(
                "SELECT {MESSAGE_COLUMNS} FROM messages
                 WHERE to_agent = ? AND processed = 0 AND msg_type = 'standard'
                   AND sender_kind = 'user' AND id != ?
                 ORDER BY created_at ASC, id ASC"
            ))
            .bind(agent_id)
            .bind(&head.id)
            .fetch_all(pool)
            .await?
        }
        // Priority bypasses the workstream filter in both arms.
        (_, _) => {
            sqlx::query_as::<_, MessageRow>(&format!(
                "SELECT {MESSAGE_COLUMNS} FROM messages
                 WHERE to_agent = ? AND processed = 0 AND msg_type = 'priority'
                   AND sender_kind = 'user' AND id != ?
                 ORDER BY created_at ASC, id ASC"
            ))
            .bind(agent_id)
            .bind(&head.id)
            .fetch_all(pool)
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

/// Mark all `ids` processed in one transaction, so a crash mid-batch can't
/// leave siblings re-deliverable after their content already landed in the
/// turn. No-op on an empty slice.
pub async fn mark_messages_processed(pool: &SqlitePool, ids: &[String]) -> Result<(), sqlx::Error> {
    if ids.is_empty() {
        return Ok(());
    }
    let mut tx = pool.begin().await?;
    for id in ids {
        sqlx::query("UPDATE messages SET processed = 1 WHERE id = ?")
            .bind(id)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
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
