use super::{create_message, now, NewMessage};
use crate::db::{Message, MessageSender, MessageType, SqlitePool, Urgency};
use sqlx::Sqlite;

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct CommunicationReplyEvent {
    pub message_id: String,
    pub watcher_id: String,
    pub credential_digest: [u8; 32],
    pub operation: String,
    pub destination: String,
    pub update_id: String,
    pub sent_at: i64,
    pub text: String,
}

pub(crate) struct CommunicationReplyDelivery {
    pub credential_digest: [u8; 32],
    pub operation: String,
    pub destination: String,
    pub update_id: String,
    pub sent_at: i64,
    pub text: String,
    pub previous_cursor: String,
    pub next_cursor: String,
}

pub(crate) fn communication_reply_is_fresh(sent_at: i64, now: i64) -> bool {
    sent_at > 0 && (now.saturating_sub(15 * 60)..=now.saturating_add(60)).contains(&sent_at)
}

pub(crate) async fn communication_reply_event(
    pool: &SqlitePool,
    message_id: &str,
) -> Result<Option<CommunicationReplyEvent>, sqlx::Error> {
    let row: Option<(String, String, Vec<u8>, String, String, String, i64, String)> = sqlx::query_as(
        "SELECT message_id, watcher_id, credential_digest, operation, destination, update_id, sent_at, text
         FROM communication_reply_events WHERE message_id = ? AND consumed = 0",
    )
    .bind(message_id)
    .fetch_optional(pool)
    .await?;
    row.map(
        |(message_id, watcher_id, digest, operation, destination, update_id, sent_at, text)| {
            Ok(CommunicationReplyEvent {
                message_id,
                watcher_id,
                credential_digest: digest.try_into().map_err(|_| {
                    sqlx::Error::Protocol("invalid communication credential digest length".into())
                })?,
                operation,
                destination,
                update_id,
                sent_at,
                text,
            })
        },
    )
    .transpose()
}

pub(crate) async fn consume_communication_reply_event(
    pool: &SqlitePool,
    message_id: &str,
) -> Result<bool, sqlx::Error> {
    let result = sqlx::query(
        "UPDATE communication_reply_events SET consumed = 1 WHERE message_id = ? AND consumed = 0",
    )
    .bind(message_id)
    .execute(pool)
    .await?;
    Ok(result.rows_affected() == 1)
}

pub(crate) async fn advance_communication_poll_cursor<'e>(
    executor: impl sqlx::Executor<'e, Database = Sqlite>,
    watcher_id: &str,
    previous_cursor: &str,
    next_cursor: &str,
) -> Result<bool, sqlx::Error> {
    let result = sqlx::query(
        "UPDATE integrations SET config = json_set(config, '$.http_poll.cursor', ?), updated_at = ?
         WHERE id = ? AND kind = 'watcher'
           AND json_extract(config, '$.http_poll.cursor') = ?",
    )
    .bind(next_cursor)
    .bind(now())
    .bind(watcher_id)
    .bind(previous_cursor)
    .execute(executor)
    .await?;
    Ok(result.rows_affected() == 1)
}

pub(crate) async fn enqueue_communication_reply_message(
    pool: &SqlitePool,
    watcher_id: &str,
    to_agent: &str,
    urgency: Urgency,
    payload: &str,
    delivery: &CommunicationReplyDelivery,
) -> Result<Option<Message>, sqlx::Error> {
    let mut tx = pool.begin().await?;
    if !advance_communication_poll_cursor(
        &mut *tx,
        watcher_id,
        &delivery.previous_cursor,
        &delivery.next_cursor,
    )
    .await?
    {
        tx.rollback().await?;
        return Ok(None);
    }
    let replay: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM communication_reply_events
         WHERE watcher_id = ? AND credential_digest = ? AND update_id = ?)",
    )
    .bind(watcher_id)
    .bind(delivery.credential_digest.as_slice())
    .bind(&delivery.update_id)
    .fetch_one(&mut *tx)
    .await?;
    if replay {
        tx.commit().await?;
        return Ok(None);
    }
    let message = create_message(
        &mut *tx,
        NewMessage {
            msg_type: MessageType::System,
            urgency,
            ..NewMessage::new(&MessageSender::System, to_agent, payload)
        },
    )
    .await?;
    sqlx::query(
        "INSERT INTO communication_reply_events
         (message_id, watcher_id, credential_digest, operation, destination, update_id, sent_at, text)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&message.id)
    .bind(watcher_id)
    .bind(delivery.credential_digest.as_slice())
    .bind(&delivery.operation)
    .bind(&delivery.destination)
    .bind(&delivery.update_id)
    .bind(delivery.sent_at)
    .bind(&delivery.text)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Some(message))
}

/// Commit a socket message and its replay boundary together. Unlike Telegram
/// this confers no automatic reply capability. Fail closed on a stale session.
pub(crate) async fn enqueue_chat_message(
    pool: &SqlitePool,
    watcher: &str,
    target: &str,
    urgency: Urgency,
    payload: &str,
    previous: &str,
    next: &str,
) -> Result<Option<Message>, sqlx::Error> {
    let mut tx = pool.begin().await?;
    if !advance_communication_poll_cursor(&mut *tx, watcher, previous, next).await? {
        return Ok(None);
    }
    let active: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM integrations i JOIN agent_integrations ai ON ai.integration_id=i.id
         JOIN agents a ON ai.agent_id=a.id WHERE i.id=? AND a.id=? AND a.status != 'terminated'
         AND i.config ->> 'enabled' AND i.config ->> 'persistent')"
    ).bind(watcher).bind(target).fetch_one(&mut *tx).await?;
    if !active {
        return Ok(None);
    }
    let message = create_message(
        &mut *tx,
        NewMessage {
            msg_type: MessageType::System,
            urgency,
            ..NewMessage::new(&MessageSender::System, target, payload)
        },
    )
    .await?;
    tx.commit().await?;
    Ok(Some(message))
}
