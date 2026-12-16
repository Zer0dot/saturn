use crate::db::models::*;
use sqlx::{SqliteConnection, SqlitePool};
use std::str::FromStr;
use tracing::warn;

use super::agents::{row_to_agent, AGENT_COLUMNS_A};
use super::messages::{self, ReservedMessageError};
use super::{new_id, now};

/// Classifies callback kind by precedence: purpose set→Credential, system
/// asker→Signal, question/sub_questions→Ask, else Spawn. Shared to avoid drift.
fn classify_callback_kind(
    asker: &MessageSender,
    purpose: Option<&str>,
    question: Option<&str>,
    has_sub_questions: bool,
) -> CallbackKind {
    if purpose.is_some() {
        CallbackKind::Credential
    } else if matches!(asker, MessageSender::System) {
        CallbackKind::Signal
    } else if question.is_some() || has_sub_questions {
        CallbackKind::Ask
    } else {
        CallbackKind::Spawn
    }
}

pub(super) fn row_to_callback(r: CallbackRow) -> Callback {
    let status = CallbackStatus::from_str(&r.status).unwrap_or_else(|_| {
        warn!(id = %r.id, status = %r.status, "Invalid callback status, defaulting to Pending");
        CallbackStatus::Pending
    });
    let asker = match (r.sender_kind.as_str(), r.sender_id) {
        ("agent", Some(id)) => MessageSender::Agent(id),
        ("user", Some(id)) => MessageSender::User(id),
        ("system", _) => MessageSender::System,
        (kind, _) => {
            warn!(id = %r.id, sender_kind = %kind, "Unknown callback sender_kind, defaulting to System");
            MessageSender::System
        }
    };
    let sub_questions: Option<Vec<SubQuestion>> = r
        .sub_questions
        .as_deref()
        .and_then(|s| serde_json::from_str(s).ok());
    let kind = classify_callback_kind(
        &asker,
        r.purpose.as_deref(),
        r.question.as_deref(),
        sub_questions.is_some(),
    );
    Callback {
        id: r.id,
        asker,
        to_agent: r.to_agent,
        status,
        created_at: r.created_at,
        expected_wait_secs: r.expected_wait_secs,
        last_pinged_at: r.last_pinged_at,
        target_user_id: r.target_user_id,
        skill_name: r.skill_name,
        question: r.question,
        options: r
            .options
            .as_deref()
            .and_then(|s| serde_json::from_str(s).ok()),
        sub_questions,
        purpose: r.purpose,
        purpose_ref: r.purpose_ref,
        response_payload: r.response_payload,
        resolved_at: r.resolved_at,
        fail_reason: r.fail_reason,
        target_id: r.target_id,
        kind,
    }
}

const CALLBACK_COLUMNS: &str = "id, sender_kind, sender_id, to_agent, status, created_at, expected_wait_secs, last_pinged_at, target_user_id, skill_name, question, options, sub_questions, purpose, purpose_ref, response_payload, resolved_at, fail_reason";

/// fail_reason for asker-terminated-first; const keeps both fail-paths in sync.
const ASKER_TERMINATED_REASON: &str = "asker_terminated";

#[cfg(test)]
mod test_hooks {
    use std::sync::{Mutex, OnceLock};
    use tokio::sync::oneshot;

    type PublicationGate = (oneshot::Sender<()>, oneshot::Receiver<()>);
    static PUBLICATION_GATES: OnceLock<Mutex<std::collections::HashMap<String, PublicationGate>>> =
        OnceLock::new();

    pub fn install_publication_gate(
        callback_id: &str,
    ) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        let (observed_tx, observed_rx) = oneshot::channel();
        let (release_tx, release_rx) = oneshot::channel();
        PUBLICATION_GATES
            .get_or_init(Default::default)
            .lock()
            .unwrap()
            .insert(callback_id.to_string(), (observed_tx, release_rx));
        (observed_rx, release_tx)
    }

    pub async fn pause_publication(callback_id: &str) {
        let gate = PUBLICATION_GATES
            .get_or_init(Default::default)
            .lock()
            .unwrap()
            .remove(callback_id);
        if let Some((observed, release)) = gate {
            observed.send(()).unwrap();
            release.await.unwrap();
        }
    }

    tokio::task_local! {
        pub static FAILURE_READ_GATE: tokio::sync::mpsc::UnboundedSender<oneshot::Sender<()>>;
    }

    pub async fn pause_failure_writer() {
        if let Ok(gate) = FAILURE_READ_GATE.try_with(Clone::clone) {
            let (release, wait) = oneshot::channel();
            gate.send(release).unwrap();
            wait.await.unwrap();
        }
    }
}

/// SELECT with derived `target_id` (COALESCE ephemeral_parent_id else to_agent);
/// `c.`-qualified since the `agents` join shares column names. Caller appends WHERE.
pub(super) const CALLBACK_SELECT_WITH_TARGET: &str = "SELECT c.id, c.sender_kind, c.sender_id, c.to_agent, c.status, c.created_at, c.expected_wait_secs, c.last_pinged_at, c.target_user_id, c.skill_name, c.question, c.options, c.sub_questions, c.purpose, c.purpose_ref, c.response_payload, c.resolved_at, c.fail_reason, COALESCE(a.ephemeral_parent_id, c.to_agent) AS target_id FROM callbacks c LEFT JOIN agents a ON a.id = c.to_agent";

/// Idle, nonwaiting agents owing replies, throttled separately per callback.
pub async fn list_agents_needing_callback_ping(
    pool: &SqlitePool,
    ping_interval_secs: u64,
) -> Result<Vec<Agent>, sqlx::Error> {
    let ts = now();
    sqlx::query_as::<_, AgentRow>(&format!(
        "SELECT DISTINCT {AGENT_COLUMNS_A}
         FROM agents a
         WHERE a.status = 'idle'
           AND a.ephemeral_parent_id IS NULL
           AND NOT EXISTS (
             SELECT 1 FROM callbacks outbound
             WHERE outbound.sender_kind = 'agent' AND outbound.sender_id = a.id
               AND outbound.status = 'pending'
           )
           AND EXISTS (
             SELECT 1 FROM callbacks c
             WHERE c.to_agent = a.id AND c.status = 'pending'
               AND (c.reminder_deferred_until IS NULL OR c.reminder_deferred_until <= ?)
               AND (
                 c.last_pinged_at IS NULL
                 OR c.last_pinged_at + ? <= ?
               )
           )
           AND NOT EXISTS (SELECT 1 FROM messages m WHERE m.to_agent = a.id AND m.processed = 0)"
    ))
    .bind(ts)
    .bind(ping_interval_secs as i64)
    .bind(ts)
    .fetch_all(pool)
    .await
    .map(|rows| {
        rows.into_iter()
            .map(row_to_agent)
            .filter(|agent| !crate::callback_delivery::user_answer_in_flight(&agent.id))
            .collect()
    })
}

/// Atomically evaluate and enqueue a callback reminder for one agent.
///
/// The candidate list is only an optimization. This transaction rechecks the
/// authoritative callback, agent, and inbox state before it writes anything.
/// Each message owns one callback ID so fulfillment can remove it atomically.
pub async fn enqueue_callback_ping<F>(
    pool: &SqlitePool,
    agent_id: &str,
    ping_interval_secs: u64,
    build_payload: F,
) -> Result<Option<Message>, sqlx::Error>
where
    F: FnOnce(&[(String, String, String)], &[OutboundPendingCallback], i64) -> String,
{
    enqueue_callback_ping_with_clock(pool, agent_id, ping_interval_secs, build_payload, now).await
}

async fn enqueue_callback_ping_with_clock<F>(
    pool: &SqlitePool,
    agent_id: &str,
    ping_interval_secs: u64,
    build_payload: F,
    clock: impl FnOnce() -> i64,
) -> Result<Option<Message>, sqlx::Error>
where
    F: FnOnce(&[(String, String, String)], &[OutboundPendingCallback], i64) -> String,
{
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    if crate::callback_delivery::user_answer_in_flight(agent_id) {
        tx.commit().await?;
        return Ok(None);
    }
    // The throttle begins when this writer owns current callback state.
    let ts = clock();
    let inbound: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT c.id, COALESCE(a.title, 'unknown'), COALESCE(m.payload, 'no message found')
         FROM callbacks c
         LEFT JOIN agents a ON c.sender_kind = 'agent' AND a.id = c.sender_id
         LEFT JOIN messages m ON m.callback_id = c.id AND m.msg_type = 'callback_request'
         WHERE c.to_agent = ? AND c.status = 'pending'
           AND (c.reminder_deferred_until IS NULL OR c.reminder_deferred_until <= ?)
           AND EXISTS (
             SELECT 1 FROM agents recipient
             WHERE recipient.id = ?
               AND recipient.status = 'idle'
               AND recipient.ephemeral_parent_id IS NULL
               AND NOT EXISTS (
                 SELECT 1 FROM callbacks outbound
                 WHERE outbound.sender_kind = 'agent' AND outbound.sender_id = recipient.id
                   AND outbound.status = 'pending'
               )
               AND NOT EXISTS (
                 SELECT 1 FROM messages queued
                 WHERE queued.to_agent = recipient.id AND queued.processed = 0
               )
           )
           AND (
             c.last_pinged_at IS NULL
             OR c.last_pinged_at + ? <= ?
           )
         ORDER BY (c.last_pinged_at IS NULL) DESC,
                  c.last_pinged_at ASC, c.created_at ASC, c.id ASC
         LIMIT 1",
    )
    .bind(agent_id)
    .bind(ts)
    .bind(agent_id)
    .bind(ping_interval_secs as i64)
    .bind(ts)
    .fetch_all(&mut *tx)
    .await?;

    if inbound.is_empty() {
        tx.commit().await?;
        return Ok(None);
    }

    let outbound = list_outbound_pending_callbacks_with_executor(&mut *tx, agent_id).await?;
    let payload = build_payload(&inbound, &outbound, ts);
    let callback_id = &inbound[0].0;
    let sender = MessageSender::System;
    let message = super::messages::create_message(
        &mut *tx,
        &sender,
        agent_id,
        MessageType::System,
        Urgency::Normal,
        None,
        &payload,
        Some(callback_id),
        None,
    )
    .await?;

    sqlx::query("UPDATE callbacks SET last_pinged_at = ? WHERE status = 'pending' AND id = ?")
        .bind(ts)
        .bind(callback_id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(Some(message))
}

#[derive(Debug, thiserror::Error)]
pub enum CallbackDeferralError {
    #[error("defer_for_secs exceeds the representable deadline")]
    InvalidDuration,
    #[error("Callback is not a pending inbound obligation owned by this agent")]
    NotOwnedPending,
    #[error(transparent)]
    Database(#[from] sqlx::Error),
}

/// Replace a pending obligation's reminder deadline; zero clears it.
pub async fn defer_callback_reminders(
    pool: &SqlitePool,
    agent_id: &str,
    callback_id: &str,
    defer_for_secs: u64,
) -> Result<Option<i64>, CallbackDeferralError> {
    let seconds =
        i64::try_from(defer_for_secs).map_err(|_| CallbackDeferralError::InvalidDuration)?;
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let deadline = if seconds == 0 {
        None
    } else {
        Some(
            now()
                .checked_add(seconds)
                .ok_or(CallbackDeferralError::InvalidDuration)?,
        )
    };
    let updated = sqlx::query(
        "UPDATE callbacks SET reminder_deferred_until = ?
         WHERE id = ? AND to_agent = ? AND status = 'pending'",
    )
    .bind(deadline)
    .bind(callback_id)
    .bind(agent_id)
    .execute(&mut *tx)
    .await?;
    if updated.rows_affected() != 1 {
        return Err(CallbackDeferralError::NotOwnedPending);
    }
    if deadline.is_some() {
        sqlx::query(
            "DELETE FROM messages WHERE callback_id = ? AND to_agent = ?
             AND processed = 0 AND sender_kind = 'system' AND msg_type = 'system'
             AND urgency = 'normal'",
        )
        .bind(callback_id)
        .bind(agent_id)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(deadline)
}

/// Messages accepted together with the idle-to-executing dispatch claim.
#[derive(Debug)]
pub struct DispatchClaim {
    pub(crate) agent_id: String,
    pub(crate) messages: Vec<Message>,
}

impl DispatchClaim {
    pub fn messages(&self) -> &[Message] {
        &self.messages
    }
}

pub fn is_callback_reminder(message: &Message) -> bool {
    matches!(message.sender, MessageSender::System)
        && message.msg_type == MessageType::System
        && message.urgency == Urgency::Normal
        && message.callback_id.is_some()
}

/// Accept a current batch from idle; reminder settlement after commit is concurrent.
pub async fn claim_idle_agent_messages<F>(
    pool: &SqlitePool,
    agent_id: &str,
    build_payload: F,
) -> Result<Option<DispatchClaim>, sqlx::Error>
where
    F: FnOnce(&[(String, String, String)], &[OutboundPendingCallback], i64) -> String,
{
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let current_workstream = sqlx::query_scalar::<_, Option<String>>(
        "SELECT workstream FROM agents WHERE id = ? AND status = 'idle'",
    )
    .bind(agent_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(current_workstream) = current_workstream else {
        tx.commit().await?;
        return Ok(None);
    };

    if crate::callback_delivery::user_answer_in_flight(agent_id) {
        sqlx::query("DELETE FROM messages WHERE to_agent = ? AND processed = 0 AND sender_kind = 'system' AND msg_type = 'system' AND urgency = 'normal' AND callback_id IS NOT NULL")
            .bind(agent_id).execute(&mut *tx).await?;
    }
    sqlx::query(
        "DELETE FROM messages
         WHERE to_agent = ? AND processed = 0 AND sender_kind = 'system'
           AND msg_type = 'system' AND urgency = 'normal' AND callback_id IS NOT NULL
           AND (
             NOT EXISTS (SELECT 1 FROM callbacks c
                         WHERE c.id = messages.callback_id AND c.to_agent = ? AND c.status = 'pending'
                           AND (c.reminder_deferred_until IS NULL OR c.reminder_deferred_until <= ?))
             OR EXISTS (SELECT 1 FROM callbacks outbound
                        WHERE outbound.sender_kind = 'agent' AND outbound.sender_id = ? AND outbound.status = 'pending')
             OR EXISTS (SELECT 1 FROM messages traffic WHERE traffic.to_agent = ? AND traffic.processed = 0
                        AND NOT (traffic.sender_kind = 'system' AND traffic.msg_type = 'system'
                                 AND traffic.urgency = 'normal' AND traffic.callback_id IS NOT NULL))
           )",
    )
    .bind(agent_id).bind(agent_id).bind(now()).bind(agent_id).bind(agent_id)
    .execute(&mut *tx).await?;

    let mut messages = super::messages::get_next_message_batch_with_connection(
        &mut tx,
        agent_id,
        current_workstream.as_deref(),
    )
    .await?;
    if messages.is_empty() {
        tx.commit().await?;
        return Ok(None);
    }
    if is_callback_reminder(&messages[0]) {
        let inbound: Vec<(String, String, String)> = sqlx::query_as(
            "SELECT c.id, COALESCE(a.title, 'unknown'), COALESCE(request.payload, 'no message found')
             FROM callbacks c
             LEFT JOIN agents a ON c.sender_kind = 'agent' AND a.id = c.sender_id
             LEFT JOIN messages request ON request.callback_id = c.id AND request.msg_type = 'callback_request'
             WHERE c.id = ? AND c.to_agent = ? AND c.status = 'pending'",
        ).bind(messages[0].callback_id.as_deref()).bind(agent_id).fetch_all(&mut *tx).await?;
        let outbound = list_outbound_pending_callbacks_with_executor(&mut *tx, agent_id).await?;
        messages[0].payload = build_payload(&inbound, &outbound, now());
        sqlx::query("UPDATE messages SET payload = ? WHERE id = ?")
            .bind(&messages[0].payload)
            .bind(&messages[0].id)
            .execute(&mut *tx)
            .await?;
    }
    sqlx::query("UPDATE agents SET status = 'executing', last_activity = ? WHERE id = ? AND status = 'idle'")
        .bind(now()).bind(agent_id).execute(&mut *tx).await?;
    tx.commit().await?;
    Ok(Some(DispatchClaim {
        agent_id: agent_id.to_string(),
        messages,
    }))
}

/// Create a callback obligation. `to_agent: None` = user-facing (ask_user),
/// `Some(id)` = agent-to-agent. `target_user` restricts who may fulfill
/// (only meaningful when `to_agent` is None); blocks holder termination.
#[allow(clippy::too_many_arguments)]
pub async fn create_callback<'e, E>(
    executor: E,
    asker: &MessageSender,
    to_agent: Option<&str>,
    expected_wait_secs: u64,
    target_user: Option<&str>,
    question: Option<&str>,
    options: Option<&[String]>,
    sub_questions: Option<&[SubQuestion]>,
    purpose: Option<&str>,
    purpose_ref: Option<&str>,
) -> Result<Callback, sqlx::Error>
where
    E: sqlx::Executor<'e, Database = sqlx::Sqlite>,
{
    let id = new_id();
    let ts = now();
    let options_json = options.map(|o| serde_json::to_string(o).unwrap());
    let sub_questions_json = sub_questions.map(|s| serde_json::to_string(s).unwrap());
    let sender_kind = asker.kind_str();
    let sender_id = asker.id();

    sqlx::query(
        "INSERT INTO callbacks (id, sender_kind, sender_id, to_agent, status, created_at, expected_wait_secs, target_user_id, question, options, sub_questions, purpose, purpose_ref)
         VALUES (?, ?, ?, ?, 'pending', ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(sender_kind)
    .bind(sender_id)
    .bind(to_agent)
    .bind(ts)
    .bind(expected_wait_secs as i64)
    .bind(target_user)
    .bind(question)
    .bind(&options_json)
    .bind(&sub_questions_json)
    .bind(purpose)
    .bind(purpose_ref)
    .execute(executor)
    .await?;

    Ok(Callback {
        id,
        asker: asker.clone(),
        to_agent: to_agent.map(String::from),
        status: CallbackStatus::Pending,
        created_at: ts,
        expected_wait_secs: expected_wait_secs as i64,
        last_pinged_at: None,
        target_user_id: target_user.map(String::from),
        skill_name: None,
        question: question.map(String::from),
        options: options.map(|o| o.to_vec()),
        sub_questions: sub_questions.map(|s| s.to_vec()),
        purpose: purpose.map(String::from),
        purpose_ref: purpose_ref.map(String::from),
        response_payload: None,
        resolved_at: None,
        fail_reason: None,
        // Freshly created; the persistent target is re-derived on read surfaces.
        target_id: None,
        kind: classify_callback_kind(asker, purpose, question, sub_questions.is_some()),
    })
}

pub async fn create_skill_callback(
    pool: &SqlitePool,
    asker: &MessageSender,
    fork_id: &str,
    ping_interval: u64,
    skill_name: &str,
) -> Result<Callback, sqlx::Error> {
    let mut tx = pool.begin().await?;
    let mut callback = create_callback(
        &mut *tx,
        asker,
        Some(fork_id),
        ping_interval,
        None,
        Some(&format!("skill:{skill_name}")),
        None,
        None,
        None,
        None,
    )
    .await?;
    sqlx::query("UPDATE callbacks SET skill_name = ? WHERE id = ?")
        .bind(skill_name)
        .bind(&callback.id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    callback.skill_name = Some(skill_name.into());
    Ok(callback)
}

/// Publish an agent callback request and its inbox message in one commit.
/// A dispatcher cannot observe a pending callback without its request.
#[allow(clippy::too_many_arguments)]
pub async fn create_callback_request_message(
    pool: &SqlitePool,
    asker: &MessageSender,
    to_agent: &str,
    expected_wait_secs: u64,
    workstream: Option<&str>,
    urgency: Urgency,
    payload: &str,
    attachments: Option<&[String]>,
) -> Result<(Callback, Message), sqlx::Error> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    // The writer reservation orders admission with terminal transitions. If
    // termination wins first, its sweep cannot be followed by a new pending
    // obligation; if admission wins first, the later sweep observes both rows.
    let recipient_active: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM agents WHERE id = ? AND status != 'terminated')",
    )
    .bind(to_agent)
    .fetch_one(&mut *tx)
    .await?;
    if !recipient_active {
        return Err(sqlx::Error::RowNotFound);
    }
    if let MessageSender::Agent(asker_id) = asker {
        let asker_active: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM agents WHERE id = ? AND status != 'terminated')",
        )
        .bind(asker_id)
        .fetch_one(&mut *tx)
        .await?;
        if !asker_active {
            return Err(sqlx::Error::RowNotFound);
        }
    }
    let callback = create_callback(
        &mut *tx,
        asker,
        Some(to_agent),
        expected_wait_secs,
        None,
        None,
        None,
        None,
        None,
        None,
    )
    .await?;
    let message = super::messages::create_message(
        &mut *tx,
        asker,
        to_agent,
        MessageType::CallbackRequest,
        urgency,
        workstream,
        payload,
        Some(&callback.id),
        attachments,
    )
    .await?;
    tx.commit().await?;
    Ok((callback, message))
}

/// Persist the responder's answer on the callback row (all asker kinds);
/// read surfaces use the column instead of joining through `messages`.
pub async fn set_callback_response_payload<'e>(
    executor: impl sqlx::Executor<'e, Database = sqlx::Sqlite>,
    callback_id: &str,
    response_payload: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE callbacks SET response_payload = ? WHERE id = ?")
        .bind(response_payload)
        .bind(callback_id)
        .execute(executor)
        .await?;
    Ok(())
}

/// User's outbound callbacks, filtered to their own asks (multiplayer scoping).
pub async fn get_user_asked_callbacks(
    pool: &SqlitePool,
    user_id: &str,
) -> Result<Vec<Callback>, sqlx::Error> {
    sqlx::query_as::<_, CallbackRow>(&format!(
        "SELECT {CALLBACK_COLUMNS}
         FROM callbacks
         WHERE sender_kind = 'user' AND sender_id = ?
         ORDER BY created_at DESC"
    ))
    .bind(user_id)
    .fetch_all(pool)
    .await
    .map(|rows| rows.into_iter().map(row_to_callback).collect())
}

/// CAS-claim a callback as fulfilled (`status='pending'` guard); `true` =
/// winner (sole owner of response delivery), `false` loser must not enqueue.
/// A winning claim also removes its linked, unprocessed reminder atomically.
pub async fn fulfill_callback(pool: &SqlitePool, id: &str) -> Result<bool, sqlx::Error> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let claimed = claim_callback_answer(&mut tx, id).await?;
    tx.commit().await?;
    Ok(claimed)
}

pub async fn claim_callback_answer(
    conn: &mut sqlx::SqliteConnection,
    id: &str,
) -> Result<bool, sqlx::Error> {
    let res =
        sqlx::query("UPDATE callbacks SET status = 'fulfilled', resolved_at = ? WHERE id = ? AND status = 'pending'")
            .bind(now())
            .bind(id)
            .execute(&mut *conn)
            .await?;
    let claimed = res.rows_affected() == 1;
    if claimed {
        retract_callback_reminder(conn, id).await?;
    }
    Ok(claimed)
}

/// Optional inbox publication for a callback answer.
pub struct CallbackInboxDelivery<'a> {
    pub sender: &'a MessageSender,
    pub recipient: &'a str,
    pub payload: &'a str,
    pub workstream: Option<&'a str>,
    pub attachments: Option<&'a [String]>,
}

#[derive(Debug)]
pub enum CallbackAnswerPublication {
    Direct,
    Inbox(Box<Message>, StoppedRequests),
    RecipientGone,
}

/// Commit answer and local delivery together, without a fulfilled-but-unread gap.
pub async fn publish_callback_answer(
    pool: &SqlitePool,
    callback_id: &str,
    answer: &str,
    delivery: Option<CallbackInboxDelivery<'_>>,
    interrupt_map: &crate::InterruptMap,
    sync_parked: Option<&crate::skills::sync_wait::SyncParked>,
) -> Result<Option<CallbackAnswerPublication>, sqlx::Error> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let publication = publish_callback_answer_in_transaction(
        &mut tx,
        callback_id,
        answer,
        delivery,
        interrupt_map,
        sync_parked,
        None,
    )
    .await?;
    tx.commit().await?;
    Ok(publication)
}

pub(crate) async fn publish_reserved_callback_answer(
    pool: &SqlitePool,
    callback_id: &str,
    answer: &str,
    delivery: CallbackInboxDelivery<'_>,
    interrupt_map: &crate::InterruptMap,
    message_id: String,
) -> Result<Option<CallbackAnswerPublication>, ReservedMessageError> {
    let MessageSender::User(user_id) = delivery.sender else {
        return Err(ReservedMessageError::Invalid);
    };
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    if get_reservable_callback(&mut *tx, callback_id, delivery.recipient, user_id)
        .await?
        .is_none()
    {
        return Err(ReservedMessageError::Invalid);
    }
    messages::check_reserved_insert(&mut tx, delivery.recipient, &message_id).await?;
    let publication = publish_callback_answer_in_transaction(
        &mut tx,
        callback_id,
        answer,
        Some(delivery),
        interrupt_map,
        None,
        Some(message_id),
    )
    .await?;
    tx.commit().await?;
    Ok(publication)
}

async fn publish_callback_answer_in_transaction(
    conn: &mut SqliteConnection,
    callback_id: &str,
    answer: &str,
    delivery: Option<CallbackInboxDelivery<'_>>,
    interrupt_map: &crate::InterruptMap,
    sync_parked: Option<&crate::skills::sync_wait::SyncParked>,
    reserved_id: Option<String>,
) -> Result<Option<CallbackAnswerPublication>, sqlx::Error> {
    let result = sqlx::query("UPDATE callbacks SET status = 'fulfilled', resolved_at = ?, response_payload = ? WHERE id = ? AND status = 'pending'")
        .bind(now()).bind(answer).bind(callback_id).execute(&mut *conn).await?;
    if result.rows_affected() == 0 {
        return Ok(None);
    }
    #[cfg(test)]
    test_hooks::pause_publication(callback_id).await;
    retract_callback_reminder(conn, callback_id).await?;
    let message = if let Some(delivery) = delivery {
        let active = reserved_id.is_some()
            || messages::is_active_message_recipient(&mut *conn, delivery.recipient).await?;
        // Select direct transport only after all potentially delayed state reads.
        if sync_parked.is_some_and(|set| crate::skills::sync_wait::is_awaited(set, callback_id)) {
            CallbackAnswerPublication::Direct
        } else if active {
            crate::interrupt::signal(
                interrupt_map,
                delivery.recipient,
                crate::interrupt::InterruptCause::PriorityMessage,
            );
            let message = messages::insert_message(
                &mut *conn,
                reserved_id.unwrap_or_else(new_id),
                delivery.sender,
                delivery.recipient,
                MessageType::CallbackResponse,
                Urgency::Normal,
                delivery.workstream,
                delivery.payload,
                Some(callback_id),
                delivery.attachments,
            )
            .await?;
            let stopped = if matches!(delivery.sender, MessageSender::User(_)) {
                crate::authorization::lineage::stop_on_input(
                    conn,
                    interrupt_map,
                    &message.id,
                    answer,
                )
                .await?
            } else {
                Vec::new()
            };
            CallbackAnswerPublication::Inbox(Box::new(message), stopped)
        } else {
            CallbackAnswerPublication::RecipientGone
        }
    } else {
        CallbackAnswerPublication::Direct
    };
    Ok(Some(message))
}

/// Revert a CAS claim to `pending` (guarded by `status='fulfilled'` so it
/// can't resurrect a failed callback); sound only before the inbox response exists.
pub async fn reopen_callback(pool: &SqlitePool, id: &str) -> Result<bool, sqlx::Error> {
    let res = sqlx::query(
        "UPDATE callbacks SET status = 'pending', resolved_at = NULL WHERE id = ? AND status = 'fulfilled'",
    )
    .bind(id)
    .execute(pool)
    .await?;
    Ok(res.rows_affected() == 1)
}

async fn retract_callback_reminder(
    executor: &mut sqlx::SqliteConnection,
    id: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "DELETE FROM messages
         WHERE callback_id = ? AND msg_type = 'system' AND processed = 0",
    )
    .bind(id)
    .execute(executor)
    .await?;
    Ok(())
}

/// Shared fail-path UPDATE plus linked-reminder retraction.
async fn mark_callback_failed(
    executor: &mut sqlx::SqliteConnection,
    id: &str,
    reason: &str,
) -> Result<bool, sqlx::Error> {
    let result = sqlx::query(
        "UPDATE callbacks SET status = 'failed', resolved_at = ?, fail_reason = ? WHERE id = ? AND status = 'pending'",
    )
    .bind(now())
    .bind(reason)
    .bind(id)
    .execute(&mut *executor)
    .await?;
    let failed = result.rows_affected() == 1;
    if failed {
        retract_callback_reminder(executor, id).await?;
    }
    Ok(failed)
}

/// (callback id, responder) for post-commit failure events and fork teardown.
pub type StoppedRequests = Vec<(String, String)>;

// Stop owns the writer transaction. Settle only agent asks from this lineage;
// blocking waiters observe the terminal row. An inbox cascade would start a
// new turn for the stopped asker.
pub(crate) async fn stop_delegated_requests(
    conn: &mut sqlx::SqliteConnection,
    user: Option<&str>,
    conversation: &str,
) -> sqlx::Result<StoppedRequests> {
    let ids: StoppedRequests = sqlx::query_as(
        "SELECT c.id,c.to_agent FROM callbacks c JOIN authorization_callbacks a ON a.callback=c.id
         JOIN authorization_inputs i ON i.message=CASE WHEN a.origin LIKE 'limits:%' THEN substr(a.origin,8) ELSE a.origin END
         WHERE c.status='pending' AND c.to_agent IS NOT NULL
         AND i.conversation=?1 AND (?2 IS NULL OR i.user_id=?2)",
    ).bind(conversation).bind(user).fetch_all(&mut *conn).await?;
    for (id, _) in &ids {
        mark_callback_failed(conn, id, ObligationFailReason::Stopped.as_str()).await?;
    }
    Ok(ids)
}

pub async fn fail_callback(pool: &SqlitePool, id: &str, reason: &str) -> Result<bool, sqlx::Error> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let failed = mark_callback_failed(&mut tx, id, reason).await?;
    tx.commit().await?;
    Ok(failed)
}

/// Callbacks this agent must fulfill; blocks termination while pending.
pub async fn get_pending_obligations(
    pool: &SqlitePool,
    agent_id: &str,
) -> Result<Vec<Callback>, sqlx::Error> {
    sqlx::query_as::<_, CallbackRow>(&format!(
        "SELECT {CALLBACK_COLUMNS}
         FROM callbacks WHERE to_agent = ? AND status = 'pending'"
    ))
    .bind(agent_id)
    .fetch_all(pool)
    .await
    .map(|rows| rows.into_iter().map(row_to_callback).collect())
}

pub(crate) async fn note_skill_block(pool: &SqlitePool, fork: &str) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE callbacks SET skill_step_blocked = 1
                 WHERE id = (SELECT spawn_callback_id FROM agents WHERE id = ?)
                 AND to_agent = ? AND skill_name IS NOT NULL AND status = 'pending'",
    )
    .bind(fork)
    .bind(fork)
    .execute(pool)
    .await?;
    Ok(())
}

pub(crate) async fn skill_step_blocked(pool: &SqlitePool, id: &str) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM callbacks WHERE id = ?
                        AND skill_name IS NOT NULL AND skill_step_blocked = 1)",
    )
    .bind(id)
    .fetch_one(pool)
    .await
}

/// Get a callback by ID.
pub async fn get_callback<'e, E>(pool: E, id: &str) -> Result<Option<Callback>, sqlx::Error>
where
    E: sqlx::Executor<'e, Database = sqlx::Sqlite>,
{
    sqlx::query_as::<_, CallbackRow>(&format!(
        "SELECT {CALLBACK_COLUMNS}
         FROM callbacks WHERE id = ?"
    ))
    .bind(id)
    .fetch_optional(pool)
    .await
    .map(|opt| opt.map(row_to_callback))
}

pub(crate) async fn get_reservable_callback<'e, E>(
    executor: E,
    id: &str,
    agent: &str,
    user: &str,
) -> Result<Option<Callback>, sqlx::Error>
where
    E: sqlx::Executor<'e, Database = sqlx::Sqlite>,
{
    sqlx::query_as::<_, CallbackRow>(&format!(
        "SELECT {CALLBACK_COLUMNS} FROM callbacks WHERE id = ?
         AND status = 'pending' AND purpose IS NULL AND to_agent IS NULL
         AND sender_kind = 'agent' AND sender_id = ?
         AND (target_user_id IS NULL OR target_user_id = ?)"
    ))
    .bind(id)
    .bind(agent)
    .bind(user)
    .fetch_optional(executor)
    .await
    .map(|row| {
        row.map(row_to_callback)
            .filter(|cb| cb.kind == CallbackKind::Ask)
    })
}

/// Callbacks this agent awaits; blocks termination while pending.
pub async fn get_awaiting_callbacks(
    pool: &SqlitePool,
    agent_id: &str,
) -> Result<Vec<Callback>, sqlx::Error> {
    sqlx::query_as::<_, CallbackRow>(&format!(
        "SELECT {CALLBACK_COLUMNS}
         FROM callbacks WHERE sender_kind = 'agent' AND sender_id = ? AND status = 'pending'"
    ))
    .bind(agent_id)
    .fetch_all(pool)
    .await
    .map(|rows| rows.into_iter().map(row_to_callback).collect())
}

/// Outbound pending callback with target title/status joined for display.
/// `response_queued` = fulfilled but still unprocessed in the inbox — without
/// it, callers would respawn agents already answering.
#[derive(Debug, Clone)]
pub struct OutboundPendingCallback {
    pub id: String,
    pub to_agent_id: Option<String>,
    pub to_agent_title: Option<String>,
    pub to_agent_status: Option<String>,
    pub created_at: i64,
    pub expected_wait_secs: i64,
    pub last_pinged_at: Option<i64>,
    pub question: Option<String>,
    /// Per-question list for batched asks (scalar `question` NULL then).
    pub sub_questions: Option<Vec<SubQuestion>>,
    pub response_queued: bool,
}

/// Whether the agent is still genuinely waiting on an ask of its own.
/// Strictly `pending`: an answered-but-unread reply means the wait is over —
/// counting it would defer a fork's answer on the very turn that reply lands,
/// and nothing would wake it again.
pub async fn has_pending_outbound_ask(
    pool: &SqlitePool,
    from_agent: &str,
) -> Result<bool, sqlx::Error> {
    let row: (i64,) = sqlx::query_as(
        "SELECT EXISTS (
           SELECT 1 FROM callbacks
           WHERE sender_kind = 'agent' AND sender_id = ? AND status = 'pending'
         )",
    )
    .bind(from_agent)
    .fetch_one(pool)
    .await?;
    Ok(row.0 != 0)
}

pub async fn list_outbound_pending_callbacks(
    pool: &SqlitePool,
    from_agent: &str,
) -> Result<Vec<OutboundPendingCallback>, sqlx::Error> {
    list_outbound_pending_callbacks_with_executor(pool, from_agent).await
}

async fn list_outbound_pending_callbacks_with_executor<'e, E>(
    executor: E,
    from_agent: &str,
) -> Result<Vec<OutboundPendingCallback>, sqlx::Error>
where
    E: sqlx::Executor<'e, Database = sqlx::Sqlite>,
{
    // Union: pending rows + fulfilled rows whose response message is still
    // unprocessed in the caller's inbox — both are open to the caller.
    let rows: Vec<(String, Option<String>, Option<String>, Option<String>, i64, i64, Option<i64>, Option<String>, Option<String>, i64)> = sqlx::query_as(
        "SELECT * FROM (
           SELECT c.id, c.to_agent, a.title, a.status, c.created_at, c.expected_wait_secs, c.last_pinged_at, c.question, c.sub_questions, 0 as response_queued
           FROM callbacks c
           LEFT JOIN agents a ON a.id = c.to_agent
           WHERE c.sender_kind = 'agent' AND c.sender_id = ? AND c.status = 'pending'
           UNION ALL
           SELECT c.id, c.to_agent, a.title, a.status, c.created_at, c.expected_wait_secs, c.last_pinged_at, c.question, c.sub_questions, 1 as response_queued
           FROM callbacks c
           LEFT JOIN agents a ON a.id = c.to_agent
           WHERE c.sender_kind = 'agent' AND c.sender_id = ? AND c.status = 'fulfilled'
             AND EXISTS (
               SELECT 1 FROM messages m
               WHERE m.callback_id = c.id
                 AND m.to_agent = c.sender_id
                 AND m.msg_type = 'callback_response'
                 AND m.processed = 0
             )
         ) ORDER BY created_at ASC",
    )
    .bind(from_agent)
    .bind(from_agent)
    .fetch_all(executor)
    .await?;
    Ok(rows
        .into_iter()
        .map(
            |(
                id,
                to_agent_id,
                to_agent_title,
                to_agent_status,
                created_at,
                expected_wait_secs,
                last_pinged_at,
                question,
                sub_questions,
                response_queued,
            ): (_, _, _, _, _, _, _, _, Option<String>, i64)| {
                OutboundPendingCallback {
                    id,
                    to_agent_id,
                    to_agent_title,
                    to_agent_status,
                    created_at,
                    expected_wait_secs,
                    last_pinged_at,
                    question,
                    sub_questions: sub_questions
                        .as_deref()
                        .and_then(|s| serde_json::from_str(s).ok()),
                    response_queued: response_queued != 0,
                }
            },
        )
        .collect())
}

/// Callback this agent owes a response on, with requester title for display.
#[derive(Debug, Clone)]
pub struct InboundPendingObligation {
    pub id: String,
    pub from_agent_id: Option<String>,
    pub from_agent_title: Option<String>,
    pub created_at: i64,
    pub expected_wait_secs: i64,
    pub last_pinged_at: Option<i64>,
    pub reminder_deferred_until: Option<i64>,
    pub question: Option<String>,
}

pub(crate) async fn owned_pending_callback_ids_by_prefix(
    pool: &SqlitePool,
    owner: &str,
    prefix: &str,
) -> Result<Vec<String>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT id FROM callbacks WHERE to_agent = ?1 AND status = 'pending'
         AND substr(id, 1, length(?2)) = ?2 LIMIT 2",
    )
    .bind(owner)
    .bind(prefix)
    .fetch_all(pool)
    .await
}

pub async fn list_inbound_pending_obligations(
    pool: &SqlitePool,
    to_agent: &str,
) -> Result<Vec<InboundPendingObligation>, sqlx::Error> {
    // LEFT JOIN matches agent askers only; user/system askers join NULL.
    let rows: Vec<(
        String,
        Option<String>,
        Option<String>,
        i64,
        i64,
        Option<i64>,
        Option<i64>,
        Option<String>,
    )> = sqlx::query_as(
        "SELECT c.id,
                CASE WHEN c.sender_kind = 'agent' THEN c.sender_id ELSE NULL END,
                a.title,
                c.created_at, c.expected_wait_secs, c.last_pinged_at, c.reminder_deferred_until, c.question
         FROM callbacks c
         LEFT JOIN agents a ON c.sender_kind = 'agent' AND a.id = c.sender_id
         WHERE c.to_agent = ? AND c.status = 'pending'
         ORDER BY c.created_at ASC",
    )
    .bind(to_agent)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(
            |(
                id,
                from_agent_id,
                from_agent_title,
                created_at,
                expected_wait_secs,
                last_pinged_at,
                reminder_deferred_until,
                question,
            )| {
                InboundPendingObligation {
                    id,
                    from_agent_id,
                    from_agent_title,
                    created_at,
                    expected_wait_secs,
                    last_pinged_at,
                    reminder_deferred_until,
                    question,
                }
            },
        )
        .collect())
}

/// On forced termination: fail pending obligations + send CallbackFailed
/// messages, in one transaction to avoid partial failure.
pub async fn fail_pending_obligations(
    pool: &SqlitePool,
    dead_agent_id: &str,
    reason: ObligationFailReason,
    interrupt_map: &crate::InterruptMap,
) -> Result<Vec<Callback>, sqlx::Error> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    #[cfg(test)]
    test_hooks::pause_failure_writer().await;

    // Read obligations inside the transaction to avoid races.
    let obligations: Vec<Callback> = sqlx::query_as::<_, CallbackRow>(&format!(
        "SELECT {CALLBACK_COLUMNS}
         FROM callbacks WHERE to_agent = ? AND to_agent IS NOT NULL AND status = 'pending'"
    ))
    .bind(dead_agent_id)
    .fetch_all(&mut *tx)
    .await?
    .into_iter()
    .map(row_to_callback)
    .collect();

    #[cfg(test)]
    test_hooks::pause_failure_writer().await;

    if obligations.is_empty() {
        tx.commit().await?;
        return Ok(obligations);
    }

    for callback in &obligations {
        mark_callback_failed(&mut tx, &callback.id, reason.as_str()).await?;

        // Inbox notify agent askers only; user/system askers have no inbox
        // (user askers get `UserCallbackFailed` SSE from the lifecycle layer).
        if let MessageSender::Agent(asker_agent) = &callback.asker {
            // Failure notices wake a mid-turn asker like priority messages.
            // Signal pre-commit: the row is invisible until COMMIT, so the
            // dispatcher can't start a turn for it before the signal lands.
            crate::interrupt::signal(
                interrupt_map,
                asker_agent,
                crate::interrupt::InterruptCause::PriorityMessage,
            );
            let msg_id = new_id();
            let ts = now();
            // Raw insert (create_message can't run mid-transaction). Explicit
            // (sender_kind, sender_id) — defaults would misattribute to a user.
            sqlx::query(
                "INSERT INTO messages (id, to_agent, msg_type, workstream, payload, callback_id, processed, created_at, attachments, sender_kind, sender_id)
                 VALUES (?, ?, 'callback_failed', NULL, ?, ?, 0, ?, NULL, 'agent', ?)",
            )
            .bind(&msg_id)
            .bind(asker_agent)
            .bind(reason.cascade_inbox_payload())
            .bind(&callback.id)
            .bind(ts)
            .bind(dead_agent_id)
            .execute(&mut *tx)
            .await?;
        }
    }

    tx.commit().await?;

    Ok(obligations)
}

/// Fail this dead asker's pending agent-responder asks (ephemeral cascade:
/// downstream forks then auto-terminate). Returns failed callbacks so the
/// caller can emit SSE + fire per-`to_agent` cascade hooks. Transactional.
pub async fn fail_outgoing_asks(
    pool: &SqlitePool,
    dead_agent_id: &str,
) -> Result<Vec<Callback>, sqlx::Error> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    #[cfg(test)]
    test_hooks::pause_failure_writer().await;

    let asks: Vec<Callback> = sqlx::query_as::<_, CallbackRow>(&format!(
        "SELECT {CALLBACK_COLUMNS}
         FROM callbacks WHERE sender_kind = 'agent' AND sender_id = ? AND to_agent IS NOT NULL AND status = 'pending'"
    ))
    .bind(dead_agent_id)
    .fetch_all(&mut *tx)
    .await?
    .into_iter()
    .map(row_to_callback)
    .collect();

    #[cfg(test)]
    test_hooks::pause_failure_writer().await;

    if asks.is_empty() {
        tx.commit().await?;
        return Ok(asks);
    }

    for callback in &asks {
        mark_callback_failed(&mut tx, &callback.id, ASKER_TERMINATED_REASON).await?;

        if let Some(to) = &callback.to_agent {
            let msg_id = new_id();
            let ts = now();
            sqlx::query(
                "INSERT INTO messages (id, to_agent, msg_type, workstream, payload, callback_id, processed, created_at, attachments, sender_kind, sender_id)
                 VALUES (?, ?, 'callback_failed', NULL, ?, ?, 0, ?, NULL, 'agent', ?)",
            )
            .bind(&msg_id)
            .bind(to)
            .bind("Asker terminated before receiving response")
            .bind(&callback.id)
            .bind(ts)
            .bind(dead_agent_id)
            .execute(&mut *tx)
            .await?;
        }
    }

    tx.commit().await?;

    Ok(asks)
}

/// Fail pending ask_user callbacks when the asking agent terminates;
/// returns failed IDs so callers can emit matching SSE events.
pub async fn fail_awaiting_user_callbacks(
    pool: &SqlitePool,
    agent_id: &str,
) -> Result<Vec<String>, sqlx::Error> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    #[cfg(test)]
    test_hooks::pause_failure_writer().await;

    let ids: Vec<(String,)> = sqlx::query_as(
        "SELECT id FROM callbacks
         WHERE sender_kind = 'agent' AND sender_id = ? AND to_agent IS NULL AND status = 'pending'",
    )
    .bind(agent_id)
    .fetch_all(&mut *tx)
    .await?;

    #[cfg(test)]
    test_hooks::pause_failure_writer().await;

    for (id,) in &ids {
        mark_callback_failed(&mut tx, id, ASKER_TERMINATED_REASON).await?;
    }
    tx.commit().await?;
    Ok(ids.into_iter().map(|(id,)| id).collect())
}

/// Pending user-facing callbacks this user can answer: untargeted plus
/// those targeted at this user (excludes other users' targeted asks).
pub async fn get_pending_user_callbacks(
    pool: &SqlitePool,
    user_id: &str,
) -> Result<Vec<Callback>, sqlx::Error> {
    sqlx::query_as::<_, CallbackRow>(&format!(
        "SELECT {CALLBACK_COLUMNS}
         FROM callbacks
         WHERE to_agent IS NULL AND status = 'pending'
           AND (target_user_id IS NULL OR target_user_id = ?)
         ORDER BY created_at ASC"
    ))
    .bind(user_id)
    .fetch_all(pool)
    .await
    .map(|rows| rows.into_iter().map(row_to_callback).collect())
}

/// Questions asked OF an agent (responder is one of its ephemeral forks),
/// all asker kinds, canvas-shared. Paginated, newest first.
pub async fn get_asked_questions_for_agent(
    pool: &SqlitePool,
    agent_id: &str,
    limit: i64,
    offset: i64,
) -> Result<Vec<Callback>, sqlx::Error> {
    sqlx::query_as::<_, CallbackRow>(&format!(
        "{CALLBACK_SELECT_WITH_TARGET}
         WHERE a.ephemeral_parent_id = ?
           AND NOT (c.sender_kind = 'system' AND c.purpose IS 'tool_scout')
         ORDER BY c.created_at DESC
         LIMIT ? OFFSET ?"
    ))
    .bind(agent_id)
    .bind(limit)
    .bind(offset)
    .fetch_all(pool)
    .await
    .map(|rows| rows.into_iter().map(row_to_callback).collect())
}

/// One callback visible to `user_id`: agent/system asks are canvas-shared;
/// user asks are private to asker/targeted answerer. `None` otherwise so
/// callers can't probe others' asks.
pub async fn get_callback_visible_to_user(
    pool: &SqlitePool,
    id: &str,
    user_id: &str,
) -> Result<Option<Callback>, sqlx::Error> {
    sqlx::query_as::<_, CallbackRow>(&format!(
        "{CALLBACK_SELECT_WITH_TARGET}
         WHERE c.id = ?
           AND (c.sender_kind != 'user' OR c.sender_id = ? OR c.target_user_id = ?)"
    ))
    .bind(id)
    .bind(user_id)
    .bind(user_id)
    .fetch_optional(pool)
    .await
    .map(|opt| opt.map(row_to_callback))
}

/// User-scoped callback list. `role`: asked (this user's asks) or pending
/// (answerable by this user); optional agent/status filters. Newest first.
pub async fn list_callbacks_for_user(
    pool: &SqlitePool,
    user_id: &str,
    role: CallbackRole,
    agent: Option<&str>,
    status: Option<&str>,
    limit: i64,
    offset: i64,
) -> Result<Vec<Callback>, sqlx::Error> {
    // Each role clause has exactly one `?` (user_id, bound first); then the
    // optional agent/status clauses, then LIMIT/OFFSET, in that order.
    let role_clause = match role {
        CallbackRole::Asked => "c.sender_kind = 'user' AND c.sender_id = ?",
        // User-facing, still open, untargeted or targeted at this user.
        CallbackRole::Pending => {
            "c.to_agent IS NULL AND c.status = 'pending' AND (c.target_user_id IS NULL OR c.target_user_id = ?)"
        }
    };
    let mut clauses = vec![role_clause.to_string()];
    if agent.is_some() {
        clauses.push("COALESCE(a.ephemeral_parent_id, c.to_agent) = ?".to_string());
    }
    if status.is_some() {
        clauses.push("c.status = ?".to_string());
    }
    let sql = format!(
        "{CALLBACK_SELECT_WITH_TARGET} WHERE {} ORDER BY c.created_at DESC LIMIT ? OFFSET ?",
        clauses.join(" AND ")
    );
    let mut q = sqlx::query_as::<_, CallbackRow>(&sql).bind(user_id);
    if let Some(a) = agent {
        q = q.bind(a);
    }
    if let Some(s) = status {
        q = q.bind(s);
    }
    q.bind(limit)
        .bind(offset)
        .fetch_all(pool)
        .await
        .map(|rows| rows.into_iter().map(row_to_callback).collect())
}

/// A pending agent→agent callback with both endpoints attributed to their
/// persistent agent (a fork counts as its `ephemeral_parent_id`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentWaitEdge {
    pub callback_id: String,
    /// The waiting agent (asker).
    pub from: AgentWaitEndpoint,
    /// The awaited agent (owes the response).
    pub to: AgentWaitEndpoint,
    pub created_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentWaitEndpoint {
    pub id: String,
    pub title: String,
    pub status: String,
}

/// Every open agent→agent wait, oldest first. Drops self-edges (an agent
/// awaiting its own fork) and edges touching a terminated agent.
pub async fn list_open_agent_waits(pool: &SqlitePool) -> Result<Vec<AgentWaitEdge>, sqlx::Error> {
    let rows: Vec<(String, String, String, String, String, String, String, i64)> = sqlx::query_as(
        "SELECT c.id, fa.id, fa.title, fa.status, ta.id, ta.title, ta.status, c.created_at
             FROM callbacks c
             JOIN agents s ON s.id = c.sender_id
             JOIN agents t ON t.id = c.to_agent
             JOIN agents fa ON fa.id = COALESCE(s.ephemeral_parent_id, s.id)
             JOIN agents ta ON ta.id = COALESCE(t.ephemeral_parent_id, t.id)
             WHERE c.status = 'pending' AND c.sender_kind = 'agent'
               AND fa.status != 'terminated' AND ta.status != 'terminated'
               AND fa.id != ta.id
             ORDER BY c.created_at, c.id",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(
            |(id, fid, ftitle, fstatus, tid, ttitle, tstatus, created_at)| AgentWaitEdge {
                callback_id: id,
                from: AgentWaitEndpoint {
                    id: fid,
                    title: ftitle,
                    status: fstatus,
                },
                to: AgentWaitEndpoint {
                    id: tid,
                    title: ttitle,
                    status: tstatus,
                },
                created_at,
            },
        )
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn ping_throttle_clock_is_sampled_only_after_the_writer_lock() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ping.db");
        let pool = wal_pool(&path, std::time::Duration::ZERO).await;
        crate::db::run_migrations(&pool).await.unwrap();
        let agent = crate::db::create_agent(
            &pool,
            "responder",
            None,
            None,
            None,
            None,
            None,
            None,
            false,
        )
        .await
        .unwrap();
        let callback = create_callback(
            &pool,
            &MessageSender::System,
            Some(&agent.id),
            0,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .await
        .unwrap();
        let blocker = wal_pool(&path, std::time::Duration::ZERO).await;
        let lock = blocker.begin_with("BEGIN IMMEDIATE").await.unwrap();
        let blocked = enqueue_callback_ping_with_clock(
            &pool,
            &agent.id,
            30,
            crate::dispatcher::ping::build_ping_payload,
            || panic!("sampled before acquiring the writer lock"),
        )
        .await;
        assert!(
            matches!(blocked, Err(sqlx::Error::Database(error)) if error.code().as_deref() == Some("5"))
        );
        lock.rollback().await.unwrap();

        let sampled = callback.created_at + 42;
        let message = enqueue_callback_ping_with_clock(
            &pool,
            &agent.id,
            30,
            crate::dispatcher::ping::build_ping_payload,
            || sampled,
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(message.callback_id.as_deref(), Some(callback.id.as_str()));
        let saved = get_callback(&pool, &callback.id).await.unwrap().unwrap();
        assert_eq!(saved.last_pinged_at, Some(sampled));
    }

    async fn wal_pool(path: &std::path::Path, busy_timeout: std::time::Duration) -> SqlitePool {
        use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};

        SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(
                SqliteConnectOptions::new()
                    .filename(path)
                    .create_if_missing(true)
                    .foreign_keys(true)
                    .busy_timeout(busy_timeout),
            )
            .await
            .unwrap()
    }

    async fn assert_failure_writer_holds_immediate_lock<F, Fut>(function: &'static str, invoke: F)
    where
        F: FnOnce(SqlitePool, String, String) -> Fut,
        Fut: std::future::Future<Output = Result<(), sqlx::Error>> + Send + 'static,
    {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("callbacks.db");
        let writer = wal_pool(&path, std::time::Duration::from_secs(5)).await;
        sqlx::query("PRAGMA journal_mode = WAL")
            .execute(&writer)
            .await
            .unwrap();
        crate::db::run_migrations(&writer).await.unwrap();
        let observer = wal_pool(&path, std::time::Duration::ZERO).await;
        let asker =
            crate::db::create_agent(&writer, "asker", None, None, None, None, None, None, false)
                .await
                .unwrap();
        let responder = crate::db::create_agent(
            &writer,
            "responder",
            None,
            None,
            None,
            None,
            None,
            None,
            false,
        )
        .await
        .unwrap();
        create_callback(
            &writer,
            &MessageSender::Agent(asker.id.clone()),
            Some(&responder.id),
            0,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .await
        .unwrap();
        create_callback(
            &writer,
            &MessageSender::Agent(responder.id.clone()),
            None,
            0,
            None,
            Some("question"),
            None,
            None,
            None,
            None,
        )
        .await
        .unwrap();

        let (gate, mut observed) = tokio::sync::mpsc::unbounded_channel();
        let worker = tokio::spawn(
            test_hooks::FAILURE_READ_GATE.scope(gate, invoke(writer, asker.id, responder.id)),
        );
        for phase in ["before", "after"] {
            let release = observed.recv().await.unwrap();
            let competing_writer = observer.begin_with("BEGIN IMMEDIATE").await;
            assert!(
                matches!(competing_writer, Err(sqlx::Error::Database(error)) if error.code().as_deref() == Some("5")),
                "{function} must hold the writer lock {phase} selecting callbacks"
            );
            release.send(()).unwrap();
        }
        worker.await.unwrap().unwrap();

        let failed: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM callbacks WHERE status = 'failed'")
                .fetch_one(&observer)
                .await
                .unwrap();
        assert_eq!(failed, 1, "{function} must fail its selected callback");
    }

    #[tokio::test]
    async fn failure_writers_hold_current_callback_state_against_a_competing_ping_writer() {
        assert_failure_writer_holds_immediate_lock(
            "fail_pending_obligations",
            |pool, _asker, responder| async move {
                fail_pending_obligations(
                    &pool,
                    &responder,
                    ObligationFailReason::Terminated,
                    &std::sync::Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
                )
                .await
                .map(|_| ())
            },
        )
        .await;
        assert_failure_writer_holds_immediate_lock("fail_outgoing_asks", |pool, asker, _responder| async move {
            fail_outgoing_asks(&pool, &asker).await.map(|_| ())
        })
        .await;
        assert_failure_writer_holds_immediate_lock(
            "fail_awaiting_user_callbacks",
            |pool, _asker, responder| async move {
                fail_awaiting_user_callbacks(&pool, &responder)
                    .await
                    .map(|_| ())
            },
        )
        .await;
    }
    #[tokio::test]
    async fn publication_commit_excludes_half_results_and_rolls_back_insert_failures() {
        for human in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("publication.db");
            let writer = wal_pool(&path, std::time::Duration::from_secs(5)).await;
            sqlx::query("PRAGMA journal_mode = WAL")
                .execute(&writer)
                .await
                .unwrap();
            crate::db::run_migrations(&writer).await.unwrap();
            let observer = wal_pool(&path, std::time::Duration::ZERO).await;
            let parent = crate::db::create_agent(
                &writer, "parent", None, None, None, None, None, None, false,
            )
            .await
            .unwrap();
            let recipient = crate::db::create_agent(
                &writer,
                "recipient",
                None,
                None,
                None,
                None,
                None,
                None,
                false,
            )
            .await
            .unwrap();
            let helper = crate::db::create_agent(
                &writer, "helper", None, None, None, None, None, None, false,
            )
            .await
            .unwrap();
            create_callback(
                &writer,
                &MessageSender::Agent(parent.id),
                Some(&recipient.id),
                0,
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .await
            .unwrap();
            let callback = create_callback(
                &writer,
                &MessageSender::Agent(recipient.id.clone()),
                (!human).then_some(helper.id.as_str()),
                0,
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .await
            .unwrap();
            let (observed, release) = test_hooks::install_publication_gate(&callback.id);
            let publishing_pool = writer.clone();
            let publishing_id = callback.id.clone();
            let target = recipient.id.clone();
            let worker = tokio::spawn(async move {
                let sender = if human {
                    MessageSender::User("synthetic".into())
                } else {
                    MessageSender::Agent(helper.id)
                };
                publish_callback_answer(
                    &publishing_pool,
                    &publishing_id,
                    "complete answer",
                    Some(CallbackInboxDelivery {
                        sender: &sender,
                        recipient: &target,
                        payload: "complete answer",
                        workstream: None,
                        attachments: None,
                    }),
                    &Default::default(),
                    None,
                )
                .await
            });
            observed.await.unwrap();
            let visible = get_callback(&observer, &callback.id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(visible.status, CallbackStatus::Pending);
            assert!(visible.response_payload.is_none());
            assert!(!list_agents_needing_callback_ping(&observer, 1)
                .await
                .unwrap()
                .iter()
                .any(|agent| agent.id == recipient.id));
            assert!(enqueue_callback_ping(
                &observer,
                &recipient.id,
                1,
                crate::dispatcher::ping::build_ping_payload
            )
            .await
            .is_err());
            assert!(claim_idle_agent_messages(
                &observer,
                &recipient.id,
                crate::dispatcher::ping::build_ping_payload
            )
            .await
            .is_err());
            release.send(()).unwrap();
            let CallbackAnswerPublication::Inbox(message, _) =
                worker.await.unwrap().unwrap().unwrap()
            else {
                panic!("expected inbox publication");
            };
            assert_eq!(message.callback_id.as_deref(), Some(callback.id.as_str()));
            assert_eq!(
                get_callback(&observer, &callback.id)
                    .await
                    .unwrap()
                    .unwrap()
                    .response_payload
                    .as_deref(),
                Some("complete answer")
            );
            assert!(enqueue_callback_ping(
                &observer,
                &recipient.id,
                1,
                crate::dispatcher::ping::build_ping_payload
            )
            .await
            .unwrap()
            .is_none());
            let claim = claim_idle_agent_messages(
                &observer,
                &recipient.id,
                crate::dispatcher::ping::build_ping_payload,
            )
            .await
            .unwrap()
            .unwrap();
            assert_eq!(claim.messages()[0].msg_type, MessageType::CallbackResponse);

            let another = create_callback(
                &writer,
                &MessageSender::Agent(recipient.id.clone()),
                None,
                0,
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .await
            .unwrap();
            sqlx::query("CREATE TRIGGER fail_response_insert BEFORE INSERT ON messages WHEN NEW.msg_type = 'callback_response' BEGIN SELECT RAISE(ABORT, 'response failed'); END").execute(&writer).await.unwrap();
            let sender = MessageSender::User("synthetic".into());
            let delivery = || {
                Some(CallbackInboxDelivery {
                    sender: &sender,
                    recipient: &recipient.id,
                    payload: "retry once",
                    workstream: None,
                    attachments: None,
                })
            };
            assert!(publish_callback_answer(
                &writer,
                &another.id,
                "retry once",
                delivery(),
                &Default::default(),
                None
            )
            .await
            .is_err());
            let failed = get_callback(&writer, &another.id).await.unwrap().unwrap();
            assert_eq!(failed.status, CallbackStatus::Pending);
            assert!(failed.response_payload.is_none());
            sqlx::query("DROP TRIGGER fail_response_insert")
                .execute(&writer)
                .await
                .unwrap();
            assert!(publish_callback_answer(
                &writer,
                &another.id,
                "retry once",
                delivery(),
                &Default::default(),
                None
            )
            .await
            .unwrap()
            .is_some());
            assert!(publish_callback_answer(
                &writer,
                &another.id,
                "duplicate",
                delivery(),
                &Default::default(),
                None
            )
            .await
            .unwrap()
            .is_none());
            let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM messages WHERE callback_id = ? AND msg_type = 'callback_response'").bind(&another.id).fetch_one(&writer).await.unwrap();
            assert_eq!(count, 1);
        }
    }
    #[tokio::test]
    async fn actual_answer_writer_routes_dropped_waiter_to_inbox_and_live_waiter_directly() {
        for dropped in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let pool = wal_pool(
                &dir.path().join("sync.db"),
                std::time::Duration::from_secs(5),
            )
            .await;
            crate::db::run_migrations(&pool).await.unwrap();
            let parent =
                crate::db::create_agent(&pool, "parent", None, None, None, None, None, None, false)
                    .await
                    .unwrap();
            let asker =
                crate::db::create_agent(&pool, "asker", None, None, None, None, None, None, false)
                    .await
                    .unwrap();
            let responder = crate::db::create_agent(
                &pool,
                "responder",
                None,
                None,
                None,
                None,
                None,
                None,
                false,
            )
            .await
            .unwrap();
            create_callback(
                &pool,
                &MessageSender::Agent(parent.id),
                Some(&asker.id),
                0,
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .await
            .unwrap();
            let callback = create_callback(
                &pool,
                &MessageSender::Agent(asker.id.clone()),
                Some(&responder.id),
                0,
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .await
            .unwrap();
            let parked = crate::skills::sync_wait::new_parked();
            let guard =
                crate::skills::sync_wait::ParkGuard::new(parked.clone(), callback.id.clone());
            let (observed, release) = test_hooks::install_publication_gate(&callback.id);
            let writer = pool.clone();
            let id = callback.id.clone();
            let waits = parked.clone();
            let worker = tokio::spawn(async move {
                let (events, _) = tokio::sync::broadcast::channel(16);
                let workspace = crate::config::WorkspaceConfig {
                    enabled: false,
                    ..Default::default()
                };
                let interrupts = Default::default();
                let ctx = crate::callback_answer::AnswerCtx {
                    pool: &writer,
                    events: &events,
                    workspace: &workspace,
                    interrupt_map: &interrupts,
                    sync_parked: &waits,
                };
                crate::callback_answer::answer_callback(
                    &ctx,
                    &responder.id,
                    &id,
                    "complete sync result",
                    None,
                    None,
                )
                .await
            });
            observed.await.unwrap();
            let guard = if dropped {
                drop(guard);
                None
            } else {
                Some(guard)
            };
            release.send(()).unwrap();
            let delivered = worker.await.unwrap().unwrap();
            let inbox = crate::db::get_agent_inbox(&pool, &asker.id, false)
                .await
                .unwrap();
            if dropped {
                assert!(matches!(
                    delivered,
                    crate::callback_answer::Delivered::Inbox { .. }
                ));
                assert_eq!(inbox.len(), 1);
                assert_eq!(inbox[0].callback_id.as_deref(), Some(callback.id.as_str()));
                assert_eq!(inbox[0].payload, "complete sync result");
            } else {
                assert!(matches!(
                    delivered,
                    crate::callback_answer::Delivered::SyncSkill
                ));
                assert!(inbox.is_empty());
                assert_eq!(
                    get_callback(&pool, &callback.id)
                        .await
                        .unwrap()
                        .unwrap()
                        .response_payload
                        .as_deref(),
                    Some("complete sync result")
                );
                drop(guard);
                assert!(enqueue_callback_ping(
                    &pool,
                    &asker.id,
                    1,
                    crate::dispatcher::ping::build_ping_payload
                )
                .await
                .unwrap()
                .is_some());
            }
        }
    }
}
