use crate::db::models::*;
use sqlx::SqlitePool;
use std::str::FromStr;
use tracing::warn;

use super::agents::{row_to_agent, AGENT_COLUMNS_A};
use super::{new_id, now};

/// Classify a callback by what it IS. Precedence: a credential-collection
/// callback (a `purpose` is set) and a system-asker signal are not "questions",
/// so they're classified before `Ask`; everything else with no question is a
/// bare `Spawn` request-callback. Single source for the two construction sites
/// (`row_to_callback` + `create_callback`) so they can't drift.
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

fn row_to_callback(r: CallbackRow) -> Callback {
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

const CALLBACK_COLUMNS: &str = "id, sender_kind, sender_id, to_agent, status, created_at, expected_wait_secs, last_pinged_at, target_user_id, question, options, sub_questions, purpose, purpose_ref, response_payload, resolved_at, fail_reason";

/// `fail_reason` wire string set when a callback fails because its asker (not
/// its responder) went away — matches the `CallbackFailed.reason` the lifecycle
/// cascade emits. Bound (not inlined) so the two fail-paths stay in lockstep.
const ASKER_TERMINATED_REASON: &str = "asker_terminated";

/// SELECT for callback reads that need the derived `target_id` (the persistent
/// target behind a responder fork). Columns are `c.`-qualified because the
/// `agents` join shares names (`id`/`status`/`created_at`); `target_id` is the
/// `COALESCE` of the fork's parent and the raw `to_agent`. Append a `WHERE`.
const CALLBACK_SELECT_WITH_TARGET: &str = "SELECT c.id, c.sender_kind, c.sender_id, c.to_agent, c.status, c.created_at, c.expected_wait_secs, c.last_pinged_at, c.target_user_id, c.question, c.options, c.sub_questions, c.purpose, c.purpose_ref, c.response_payload, c.resolved_at, c.fail_reason, COALESCE(a.ephemeral_parent_id, c.to_agent) AS target_id FROM callbacks c LEFT JOIN agents a ON a.id = c.to_agent";

/// Find idle agents with pending callbacks that are due for a ping.
///
/// Three-branch timing:
/// 1. First ping, no outbound pending → fire now (zombie short-circuit; agent
///    has come to rest with no delegated work and an unfulfilled obligation).
/// 2. First ping, outbound pending → wait `expected_wait_secs` (legitimate
///    delegator grace; child gets time to respond before we eat a turn
///    asking the parent to send a status update).
/// 3. Subsequent ping → throttled by `last_pinged_at + ping_interval_secs`.
pub async fn list_agents_needing_callback_ping(
    pool: &SqlitePool,
    ping_interval_secs: u64,
) -> Result<Vec<Agent>, sqlx::Error> {
    let ts = now();
    sqlx::query_as::<_, AgentRow>(&format!(
        "SELECT DISTINCT {AGENT_COLUMNS_A}
         FROM agents a
         WHERE a.status = 'idle'
           AND EXISTS (
             SELECT 1 FROM callbacks c
             WHERE c.to_agent = a.id AND c.status = 'pending'
               AND (
                 (c.last_pinged_at IS NULL AND NOT EXISTS (
                     SELECT 1 FROM callbacks o
                     WHERE o.sender_kind = 'agent' AND o.sender_id = a.id AND o.status = 'pending'
                 ))
                 OR (c.last_pinged_at IS NULL AND c.created_at + c.expected_wait_secs <= ?)
                 OR (c.last_pinged_at IS NOT NULL AND c.last_pinged_at + ? <= ?)
               )
           )
           AND NOT EXISTS (SELECT 1 FROM messages m WHERE m.to_agent = a.id AND m.processed = 0)"
    ))
    .bind(ts)
    .bind(ping_interval_secs as i64)
    .bind(ts)
    .fetch_all(pool)
    .await
    .map(|rows| rows.into_iter().map(row_to_agent).collect())
}

/// Get pending callback details for an agent that are due for a ping.
/// Returns: callback ID, requester name, and original message.
/// Same three-branch timing as `list_agents_needing_callback_ping`.
pub async fn get_pending_callback_details(
    pool: &SqlitePool,
    agent_id: &str,
    ping_interval_secs: u64,
) -> Result<Vec<(String, String, String)>, sqlx::Error> {
    let ts = now();
    // Join callbacks → messages (to get original payload) and agents (to get requester name)
    let rows: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT c.id, COALESCE(a.title, 'unknown'), COALESCE(m.payload, 'no message found')
         FROM callbacks c
         LEFT JOIN agents a ON c.sender_kind = 'agent' AND a.id = c.sender_id
         LEFT JOIN messages m ON m.callback_id = c.id AND m.msg_type = 'callback_request'
         WHERE c.to_agent = ? AND c.status = 'pending'
           AND (
             (c.last_pinged_at IS NULL AND NOT EXISTS (
                 SELECT 1 FROM callbacks o
                 WHERE o.sender_kind = 'agent' AND o.sender_id = ? AND o.status = 'pending'
             ))
             OR (c.last_pinged_at IS NULL AND c.created_at + c.expected_wait_secs <= ?)
             OR (c.last_pinged_at IS NOT NULL AND c.last_pinged_at + ? <= ?)
           )",
    )
    .bind(agent_id)
    .bind(agent_id)
    .bind(ts)
    .bind(ping_interval_secs as i64)
    .bind(ts)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

/// Update `last_pinged_at` for the given callback IDs to the current time.
pub async fn mark_callbacks_pinged(
    pool: &SqlitePool,
    callback_ids: &[String],
) -> Result<(), sqlx::Error> {
    if callback_ids.is_empty() {
        return Ok(());
    }
    let ts = now();
    let placeholders = "?,".repeat(callback_ids.len());
    let placeholders = placeholders.trim_end_matches(',');
    let sql = format!("UPDATE callbacks SET last_pinged_at = ? WHERE id IN ({placeholders})");
    let mut q = sqlx::query(&sql).bind(ts);
    for id in callback_ids {
        q = q.bind(id);
    }
    q.execute(pool).await?;
    Ok(())
}

// =============================================================================
// Callback Operations
// =============================================================================

/// Create a callback obligation.
///
/// - `asker` carries the originator identity. Agent and user asks set
///   `MessageSender::{Agent,User}(id)`; ephemeral-schedule fork spawn callbacks
///   set `MessageSender::System`.
/// - `to_agent: None` = user-facing callback (from `ask_user`); `Some(id)` = agent-to-agent.
/// - `target_user: Some(id)` restricts which user can fulfill (strict targeting).
///   Only meaningful when `to_agent` is `None`. If `None`, any authenticated user can answer.
///
/// Sacred invariant: agents cannot be auto-terminated while they hold pending obligations.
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

/// Persist the responder's answer on the callback row. Called from
/// `send_message`'s fulfill path before flipping the callback to `fulfilled`,
/// for every asker kind. Originally user-only (users have no inbox, so the
/// column was the delivery channel); broadened to all askers so a future
/// `GET /agents/{id}/asked-questions` endpoint can backfill SSE-missed
/// callback responses by column lookup rather than joining through
/// `messages`. `GET /callbacks/asked` still reads it for user-askers.
pub async fn set_callback_response_payload(
    pool: &SqlitePool,
    callback_id: &str,
    response_payload: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE callbacks SET response_payload = ? WHERE id = ?")
        .bind(response_payload)
        .bind(callback_id)
        .execute(pool)
        .await?;
    Ok(())
}

/// User's outbound callbacks — pending and recently-fulfilled with response.
/// Strictly filtered by user-asker rows so multiplayer users only see their own asks.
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

/// Atomically claim a pending callback as fulfilled. The `status = 'pending'`
/// guard makes this a compare-and-swap: when two fulfillment paths race on the
/// same callback, exactly one UPDATE touches a row. Returns `true` to the caller
/// that won the claim (it alone owns response-payload persistence and the inbox
/// `CallbackResponse` message), `false` to a loser whose row was already
/// resolved — that caller must NOT enqueue a duplicate response.
pub async fn fulfill_callback(pool: &SqlitePool, id: &str) -> Result<bool, sqlx::Error> {
    let res =
        sqlx::query("UPDATE callbacks SET status = 'fulfilled', resolved_at = ? WHERE id = ? AND status = 'pending'")
            .bind(now())
            .bind(id)
            .execute(pool)
            .await?;
    Ok(res.rows_affected() == 1)
}

/// Compensating revert for a CAS claim whose immediate follow-up write failed
/// before any response was delivered. Flips `fulfilled` back to `pending` so the
/// caller can retry and the response is not lost. Guarded on `status =
/// 'fulfilled'` so it only ever undoes a claim this request still owns — it can
/// never resurrect a `failed` callback or a claim a concurrent path has since
/// resolved. Only sound to call before the inbox `CallbackResponse` message
/// exists (no delivery to roll back). Returns `true` if a row was reverted.
pub async fn reopen_callback(pool: &SqlitePool, id: &str) -> Result<bool, sqlx::Error> {
    let res = sqlx::query(
        "UPDATE callbacks SET status = 'pending', resolved_at = NULL WHERE id = ? AND status = 'fulfilled'",
    )
    .bind(id)
    .execute(pool)
    .await?;
    Ok(res.rows_affected() == 1)
}

/// Shared core of every fail path: flip one callback row to `failed`,
/// stamping `resolved_at` + `fail_reason`. Generic over the executor so the
/// transactional cascade paths and the plain pool path issue the identical
/// UPDATE — the four fail flows must not drift on this statement.
async fn mark_callback_failed<'e, E>(executor: E, id: &str, reason: &str) -> Result<(), sqlx::Error>
where
    E: sqlx::Executor<'e, Database = sqlx::Sqlite>,
{
    sqlx::query(
        "UPDATE callbacks SET status = 'failed', resolved_at = ?, fail_reason = ? WHERE id = ?",
    )
    .bind(now())
    .bind(reason)
    .bind(id)
    .execute(executor)
    .await?;
    Ok(())
}

pub async fn fail_callback(pool: &SqlitePool, id: &str, reason: &str) -> Result<(), sqlx::Error> {
    mark_callback_failed(pool, id, reason).await
}

/// Get callbacks that this agent must fulfill (obligations).
/// Agents cannot terminate while they have pending obligations.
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

/// Get a callback by ID (for validation).
pub async fn get_callback(pool: &SqlitePool, id: &str) -> Result<Option<Callback>, sqlx::Error> {
    sqlx::query_as::<_, CallbackRow>(&format!(
        "SELECT {CALLBACK_COLUMNS}
         FROM callbacks WHERE id = ?"
    ))
    .bind(id)
    .fetch_optional(pool)
    .await
    .map(|opt| opt.map(row_to_callback))
}

/// Get callbacks this agent is waiting for (sent CallbackRequest, awaiting response).
/// Agents cannot terminate while awaiting callbacks.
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

/// Outbound pending callback with the target agent's title and status joined in.
/// Used by the `list_pending_callbacks` tool so agents can see who they're waiting on
/// — and whether that agent is still alive — before spawning a replacement.
///
/// `response_queued` is true when the callback has already been fulfilled by
/// the responder but the response message is still sitting in the caller's
/// inbox unprocessed. This happens when many siblings reply near-simultaneously:
/// Saturn processes one message per turn, so responses #2..N wait. Without this
/// flag, the caller sees those callbacks "drop off" the pending list and may
/// wrongly respawn agents whose answers are already on the way.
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
    /// Batched ask: the per-question list when this callback carried 2+ questions
    /// (scalar `question` is NULL in that case). `None` for single-question/agent asks.
    pub sub_questions: Option<Vec<SubQuestion>>,
    pub response_queued: bool,
}

pub async fn list_outbound_pending_callbacks(
    pool: &SqlitePool,
    from_agent: &str,
) -> Result<Vec<OutboundPendingCallback>, sqlx::Error> {
    // Two buckets unioned:
    //   1. status = 'pending' — responder hasn't replied yet (response_queued = 0).
    //   2. status = 'fulfilled' AND a corresponding callback_response message is
    //      still unprocessed in the caller's inbox (response_queued = 1).
    // Both are "open from the caller's perspective" — the caller hasn't seen
    // the answer in history yet, so listing them prevents duplicate respawns.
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
    .fetch_all(pool)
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

/// Inbound pending obligation: a callback this agent owes a response on,
/// joined with the requester's title for display. Mirrors `OutboundPendingCallback`
/// so the `list_pending_callbacks` tool can surface both directions symmetrically.
#[derive(Debug, Clone)]
pub struct InboundPendingObligation {
    pub id: String,
    pub from_agent_id: Option<String>,
    pub from_agent_title: Option<String>,
    pub created_at: i64,
    pub expected_wait_secs: i64,
    pub last_pinged_at: Option<i64>,
    pub question: Option<String>,
}

pub async fn list_inbound_pending_obligations(
    pool: &SqlitePool,
    to_agent: &str,
) -> Result<Vec<InboundPendingObligation>, sqlx::Error> {
    // LEFT JOIN keyed on agent-asker rows only — user/system askers join NULL
    // and the consumer renders them via the (None, None) display arm.
    let rows: Vec<(
        String,
        Option<String>,
        Option<String>,
        i64,
        i64,
        Option<i64>,
        Option<String>,
    )> = sqlx::query_as(
        "SELECT c.id,
                CASE WHEN c.sender_kind = 'agent' THEN c.sender_id ELSE NULL END,
                a.title,
                c.created_at, c.expected_wait_secs, c.last_pinged_at, c.question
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
                question,
            )| {
                InboundPendingObligation {
                    id,
                    from_agent_id,
                    from_agent_title,
                    created_at,
                    expected_wait_secs,
                    last_pinged_at,
                    question,
                }
            },
        )
        .collect())
}

/// Handle forced termination: mark pending obligations as failed, send CallbackFailed messages.
/// Wrapped in a transaction to avoid partial failure (some callbacks failed, others orphaned).
pub async fn fail_pending_obligations(
    pool: &SqlitePool,
    dead_agent_id: &str,
    reason: ObligationFailReason,
) -> Result<Vec<Callback>, sqlx::Error> {
    let mut tx = pool.begin().await?;

    // Read obligations INSIDE the transaction to avoid race conditions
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

    if obligations.is_empty() {
        tx.commit().await?;
        return Ok(obligations);
    }

    for callback in &obligations {
        mark_callback_failed(&mut *tx, &callback.id, reason.as_str()).await?;

        // Notify the asker via their inbox — but only for agent-asker
        // callbacks. User/system askers have no inbox; the lifecycle layer
        // emits `UserCallbackFailed` SSE for user askers when it reads the
        // returned Vec<Callback>, and system askers need no notification.
        if let MessageSender::Agent(asker_agent) = &callback.asker {
            let msg_id = new_id();
            let ts = now();
            // Raw insert (mid-transaction; create_message takes only &SqlitePool).
            // Sender attribution via (sender_kind, sender_id); omitting them
            // would default to 'user' + NULL and misattribute the cascade
            // message as from a phantom unknown user.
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

/// Fail callbacks where this agent is the asker (agent-asker rows matching
/// `dead_agent_id`) and an agent — not the user — is the responder. Used for
/// the ephemeral cascade: when an ephemeral fork terminates, any outstanding
/// asks it made should fail so downstream ephemeral forks (that were going to
/// answer this agent) can cascade-terminate via their own
/// `auto_terminate_after_callback` hooks.
///
/// Returns the failed callbacks so the caller can both emit `CallbackFailed`
/// SSE events and fire `lifecycle::maybe_auto_terminate_after_callback` for each
/// `to_agent` — that's the cascade engine. Wrapped in a transaction to avoid
/// partial failure. Mirrors `fail_pending_obligations` but inverse-direction.
pub async fn fail_outgoing_asks(
    pool: &SqlitePool,
    dead_agent_id: &str,
) -> Result<Vec<Callback>, sqlx::Error> {
    let mut tx = pool.begin().await?;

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

    if asks.is_empty() {
        tx.commit().await?;
        return Ok(asks);
    }

    for callback in &asks {
        mark_callback_failed(&mut *tx, &callback.id, ASKER_TERMINATED_REASON).await?;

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

/// Cancel pending user-facing callbacks (from ask_user) when the asking agent is
/// terminated. Returns the IDs of the callbacks that were failed so callers can
/// emit matching SSE events.
pub async fn fail_awaiting_user_callbacks(
    pool: &SqlitePool,
    agent_id: &str,
) -> Result<Vec<String>, sqlx::Error> {
    let mut tx = pool.begin().await?;
    let ids: Vec<(String,)> = sqlx::query_as(
        "SELECT id FROM callbacks
         WHERE sender_kind = 'agent' AND sender_id = ? AND to_agent IS NULL AND status = 'pending'",
    )
    .bind(agent_id)
    .fetch_all(&mut *tx)
    .await?;
    for (id,) in &ids {
        mark_callback_failed(&mut *tx, id, ASKER_TERMINATED_REASON).await?;
    }
    tx.commit().await?;
    Ok(ids.into_iter().map(|(id,)| id).collect())
}

/// Get all pending user-facing callbacks this user can answer: untargeted (any
/// user) plus those specifically targeted at this user. Excludes callbacks
/// targeted at other users. Used by `GET /callbacks/pending` to prepopulate
/// questions when a user logs in.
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

/// Every question asked OF an agent: callbacks whose responder is an ephemeral
/// fork of `agent_id`, across ALL asker kinds (agent / user / system). Canvas-
/// shared (no per-user scoping) — backs the visualizer's Asked tab on refresh.
/// Paginated, newest first.
pub async fn get_asked_questions_for_agent(
    pool: &SqlitePool,
    agent_id: &str,
    limit: i64,
    offset: i64,
) -> Result<Vec<Callback>, sqlx::Error> {
    sqlx::query_as::<_, CallbackRow>(&format!(
        "{CALLBACK_SELECT_WITH_TARGET}
         WHERE a.ephemeral_parent_id = ?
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

/// A single callback visible to `user_id`. Agent/system callbacks are canvas-
/// shared (visible to any authed user, matching `/agents/{id}/callbacks`); a
/// user-asker callback is private to its asker or its targeted answerer.
/// Returns `None` (→ 404) otherwise, so a caller can't probe others' asks.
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

/// Unified user-scoped callback list. `role`: `"asked"` (callbacks this user
/// asked) or `"pending"` (user-facing callbacks this user can answer). Optional
/// `agent` filters by the derived persistent target; optional `status` filters
/// lifecycle state. Paginated, newest first. The handler validates `role`.
pub async fn list_callbacks_for_user(
    pool: &SqlitePool,
    user_id: &str,
    role: CallbackRole,
    agent: Option<&str>,
    status: Option<&str>,
    limit: i64,
    offset: i64,
) -> Result<Vec<Callback>, sqlx::Error> {
    // Each role clause carries exactly one `?`, bound first as `user_id` below;
    // the optional agent/status clauses then LIMIT/OFFSET bind in that order.
    let role_clause = match role {
        CallbackRole::Asked => "c.sender_kind = 'user' AND c.sender_id = ?",
        // user-facing, still open, untargeted or targeted at this user.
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
