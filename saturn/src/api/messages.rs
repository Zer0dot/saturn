use super::auth::CurrentUser;
use super::{
    db_error, error_response, require_live_agent, validate_attachments_in_uploads_dir,
    validate_pagination, AppState,
};
use crate::db::{self, CallbackStatus, CredentialPurpose, MessageSender, MessageType, User};
use crate::events::{self, SystemEvent};
use crate::util::truncate;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::Json;

mod credentials;
mod github_grant;

#[derive(serde::Deserialize)]
pub struct InboxQuery {
    #[serde(default)]
    include_processed: bool,
}

#[derive(serde::Deserialize)]
pub struct OutboxQuery {
    #[serde(default = "default_limit")]
    limit: i64,
    #[serde(default)]
    offset: i64,
}

fn default_limit() -> i64 {
    50
}

#[derive(serde::Deserialize)]
pub struct MessagePayload {
    payload: String,
    #[serde(default)]
    attachments: Vec<String>,
    callback_id: Option<String>,
}

/// Wrap the shared validator with the HTTP status mapping the API layer expects:
/// a misconfigured uploads dir is a server fault (500), bad client paths are 400.
fn validate_attachments(
    attachments: &[String],
    upload_dir: &str,
) -> Result<(), (StatusCode, String)> {
    validate_attachments_in_uploads_dir(attachments, upload_dir).map_err(|msg| {
        let status = if msg == "Upload directory not configured" {
            StatusCode::INTERNAL_SERVER_ERROR
        } else {
            StatusCode::BAD_REQUEST
        };
        (status, msg)
    })
}

/// True if a callback's `purpose` string is a known credential kind. Single
/// source of truth: `CredentialPurpose::parse` — adding a new credential
/// variant to that enum automatically extends this predicate without
/// changes here.
fn purpose_is_credential(purpose: Option<&str>) -> bool {
    purpose.and_then(CredentialPurpose::parse).is_some()
}

/// Redaction-aware preview for the `payload_preview` field on the
/// `handle_callback_response` INFO log. Credential callbacks emit a fixed
/// marker so plaintext never lands in stdout/journald/log aggregators (those
/// surfaces are outside the at-rest encrypt boundary). Non-credential
/// callbacks keep the existing 200-char truncated preview.
fn callback_payload_log_preview(purpose: Option<&str>, payload: &str) -> String {
    if purpose_is_credential(purpose) {
        "[credential redacted]".to_string()
    } else {
        truncate(payload, 200)
    }
}

/// Frame a user's ask_user answer with the original question(s) + options so the
/// agent sees the full Q&A unit on wake.
///
/// Three shapes, in precedence order:
/// 1. **Batched** (`sub_questions` non-empty): the answer payload is a JSON
///    array of `{"question","answer"}` objects (one per sub-question, in order).
///    Render each pair as one labeled Q&A block so the agent gets the whole
///    batch in a single message. Batched asks never carry a credential purpose.
/// 2. **Single question** (`question` set): one `Question/Options/Answer` block,
///    credential answers redacted.
/// 3. **Pass-through** (no question — agent-to-agent callbacks): the raw answer.
fn frame_ask_user_answer(
    question: Option<&str>,
    options: Option<&[String]>,
    sub_questions: Option<&[crate::db::SubQuestion]>,
    answer: &str,
    purpose: Option<&str>,
) -> String {
    if let Some(subs) = sub_questions {
        if !subs.is_empty() {
            return frame_batched_answer(subs, answer);
        }
    }
    let Some(q) = question else {
        return answer.to_string();
    };
    let mut out = format!("Question: {}\n", q);
    if let Some(opts) = options {
        if !opts.is_empty() {
            out.push_str(&format!("Options: {}\n", opts.join(", ")));
        }
    }
    // Credential prompts: redact the user's answer in the agent's history.
    // The plaintext is encrypted server-side; agents shouldn't see secrets
    // in their own conversation log. The per-variant hint string is owned
    // by `CredentialPurpose::agent_history_hint` — exhaustive match there
    // forces new variants to ship redaction in the same patch.
    let displayed_answer = match purpose.and_then(CredentialPurpose::parse) {
        Some(p) => p.agent_history_hint().to_string(),
        None => answer.to_string(),
    };
    out.push_str(&format!("\nAnswer: {}", displayed_answer));
    out
}

/// Pair each sub-question with the user's answer. The payload is normally the
/// JSON array the client submits: `[{"question","answer"}, …]`; we pair by the
/// callback's stored `sub_questions` order, matching each answer positionally
/// (the client always submits in batch order) and falling back to a
/// question-text lookup only when the positional entry is absent or its text
/// disagrees — so a reordered/partial payload still frames sensibly, and two
/// sub-questions sharing identical text each keep their own answer.
///
/// When the payload is NOT that array (e.g. the toolbar/composer "Dismiss"
/// button sends a plain "User declined to answer." string), the whole raw
/// payload is applied as the answer to every sub-question — so a decline reads
/// as a decline on each question rather than vanishing into "(no answer)".
/// A genuinely empty/garbage array still renders "(no answer)" per question.
fn frame_batched_answer(subs: &[crate::db::SubQuestion], answer_payload: &str) -> String {
    let parsed = serde_json::from_str::<Vec<serde_json::Value>>(answer_payload).ok();
    // A non-array payload (plain text) becomes a blanket answer for every Q.
    let blanket: Option<&str> = if parsed.is_none() {
        Some(answer_payload)
    } else {
        None
    };
    let parsed = parsed.unwrap_or_default();
    let mut out = String::new();
    for (i, sub) in subs.iter().enumerate() {
        if i > 0 {
            out.push('\n');
        }
        // Match the answer entry positionally first (the client submits in
        // batch order), falling back to a question-text lookup only when the
        // positional entry is absent or its text disagrees. Index-first keeps
        // two sub-questions with identical text from collapsing onto the first
        // matching entry.
        let positional = parsed.get(i).filter(|e| {
            let q = e.get("question").and_then(|v| v.as_str());
            q.is_none() || q == Some(sub.question.as_str())
        });
        let ans = blanket
            .or_else(|| {
                positional
                    .or_else(|| {
                        parsed.iter().find(|e| {
                            e.get("question").and_then(|v| v.as_str())
                                == Some(sub.question.as_str())
                        })
                    })
                    .and_then(|e| e.get("answer").and_then(|v| v.as_str()))
            })
            .unwrap_or("(no answer)");
        out.push_str(&format!("Question: {}\n", sub.question));
        if !sub.options.is_empty() {
            out.push_str(&format!("Options: {}\n", sub.options.join(", ")));
        }
        out.push_str(&format!("Answer: {}\n", ans));
    }
    out
}

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route("/agents/{id}/inbox", get(get_inbox).post(post_inbox))
        .route("/agents/{id}/outbox", get(get_outbox))
        .route("/agents/{id}/priority", post(post_priority))
        .route("/agents/{id}/inbox/clear", post(clear_inbox))
        .route("/agents/{id}/inbox/{msg_id}", delete(delete_message))
}

async fn get_inbox(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(query): Query<InboxQuery>,
) -> Response {
    // Verify agent exists
    match db::get_agent(&state.pool, &id).await {
        Ok(None) => return error_response(StatusCode::NOT_FOUND, "not_found", "Agent not found"),
        Err(e) => return db_error(e),
        _ => {}
    }

    match db::get_agent_inbox(&state.pool, &id, query.include_processed).await {
        Ok(messages) => Json(messages).into_response(),
        Err(e) => db_error(e),
    }
}

async fn get_outbox(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(query): Query<OutboxQuery>,
) -> Response {
    if let Err(resp) = validate_pagination(query.limit, query.offset) {
        return resp;
    }

    match db::get_agent(&state.pool, &id).await {
        Ok(None) => return error_response(StatusCode::NOT_FOUND, "not_found", "Agent not found"),
        Err(e) => return db_error(e),
        _ => {}
    }

    match db::get_agent_outbox(&state.pool, &id, query.limit, query.offset).await {
        Ok(messages) => Json(messages).into_response(),
        Err(e) => db_error(e),
    }
}

async fn post_inbox(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    Path(id): Path<String>,
    Json(body): Json<MessagePayload>,
) -> Response {
    post_message_impl(state, user, id, body, MessageType::Standard, false).await
}

async fn post_priority(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    Path(id): Path<String>,
    Json(body): Json<MessagePayload>,
) -> Response {
    post_message_impl(state, user, id, body, MessageType::Priority, true).await
}

/// Shared body for `POST /agents/{id}/inbox` and `POST /agents/{id}/priority`.
/// Differs only in the `MessageType` written, the log-line prefix, and the
/// optional trailing interrupt-signal — kept gated by `interrupt_after` so
/// the priority path remains the sole emitter of `PriorityMessage` interrupts.
async fn post_message_impl(
    state: AppState,
    user: User,
    id: String,
    body: MessagePayload,
    msg_type: MessageType,
    interrupt_after: bool,
) -> Response {
    if let Err(resp) = require_live_agent(
        &state.pool,
        &id,
        "Cannot send messages to a terminated agent",
    )
    .await
    {
        return resp;
    }

    if !body.attachments.is_empty() {
        if let Err((status, msg)) =
            validate_attachments(&body.attachments, &state.config.uploads.dir)
        {
            return error_response(status, "invalid_attachment", &msg);
        }
    }

    let type_str = msg_type.as_str();

    // Handle callback response (from ask_user)
    if let Some(ref cb_id) = body.callback_id {
        return handle_callback_response(&state, &user, &id, &body, cb_id, type_str).await;
    }

    let atts = if body.attachments.is_empty() {
        None
    } else {
        Some(body.attachments.as_slice())
    };
    let sender = MessageSender::User(user.id.clone());
    // Signal the priority interrupt BEFORE creating the message. If we created
    // it first, the dispatcher could pick up the now-ready message, spawn the
    // turn to *process* it, and install that turn's interrupt channel — all
    // before this signal fires — so the signal would land on the processing
    // turn and abort it: the priority message gets recorded, then the framing
    // after it, and it is never handled (the inversion the user reported).
    // Signaling first means the signal can only reach a genuinely-running
    // *prior* turn (interrupting it, with the framing written to that turn);
    // the priority message is created afterward and handled in a fresh turn, so
    // the framing precedes the priority in history and the priority is
    // processed. Idle agent → no running turn → the signal is a harmless no-op.
    if interrupt_after {
        crate::interrupt::signal(
            &state.interrupt_map,
            &id,
            crate::interrupt::InterruptCause::PriorityMessage,
        );
    }
    match db::create_message(
        &state.pool,
        &sender,
        &id,
        msg_type,
        None,
        &body.payload,
        None,
        atts,
    )
    .await
    {
        Ok(msg) => {
            if interrupt_after {
                tracing::info!(
                    target: "saturn::api",
                    agent_id = %id,
                    message_id = %msg.id,
                    message_type = %type_str,
                    payload_preview = %truncate(&body.payload, 200),
                    "Priority user message received via HTTP API"
                );
            } else {
                tracing::info!(
                    target: "saturn::api",
                    agent_id = %id,
                    message_id = %msg.id,
                    message_type = %type_str,
                    payload_preview = %truncate(&body.payload, 200),
                    "User message received via HTTP API"
                );
            }
            let attachments = msg.attachments.clone().unwrap_or_default();
            events::emit(
                &state.events,
                SystemEvent::MessageSent {
                    id: msg.id.clone(),
                    sender: sender.clone(),
                    to: id.clone(),
                    msg_type: type_str.to_string(),
                    payload: msg.payload.clone(),
                    created_at: msg.created_at,
                    workstream: None,
                    attachments,
                },
            );
            (StatusCode::CREATED, Json(msg)).into_response()
        }
        Err(e) => db_error(e),
    }
}

/// Handle a user response to an ask_user callback.
/// Validates the callback, fulfills it, and creates a CallbackResponse message.
async fn handle_callback_response(
    state: &AppState,
    user: &User,
    agent_id: &str,
    body: &MessagePayload,
    callback_id: &str,
    log_type: &str,
) -> Response {
    let callback = match db::get_callback(&state.pool, callback_id).await {
        Ok(Some(cb)) => cb,
        Ok(None) => {
            return error_response(
                StatusCode::NOT_FOUND,
                "callback_not_found",
                "Callback not found",
            )
        }
        Err(e) => return db_error(e),
    };

    // Must be a user-facing callback (to_agent=NULL)
    if callback.to_agent.is_some() {
        return error_response(
            StatusCode::BAD_REQUEST,
            "invalid_callback",
            "This callback is not addressed to the user",
        );
    }

    if callback.status != CallbackStatus::Pending {
        return error_response(
            StatusCode::CONFLICT,
            "callback_already_resolved",
            &format!("Callback is already {:?}", callback.status),
        );
    }

    // The target agent must match the callback's requester. This endpoint
    // handles ask_user (user replies on behalf of an agent's callback), so
    // we expect an agent asker — user/system-asker callbacks are fulfilled
    // by the fork via send_message, not by users via this path.
    let asker_agent_ok = matches!(
        &callback.asker,
        crate::db::MessageSender::Agent(id) if id == agent_id
    );
    if !asker_agent_ok {
        return error_response(
            StatusCode::BAD_REQUEST,
            "wrong_agent",
            "Callback asker does not match the target agent",
        );
    }

    // If callback targets a specific user, only that user can answer
    if let Some(ref target_id) = callback.target_user_id {
        if target_id != &user.id {
            return error_response(
                StatusCode::FORBIDDEN,
                "wrong_user",
                "This callback is addressed to a different user",
            );
        }
    }

    // Atomically claim the callback BEFORE any side effects. The CAS is the
    // race-safe backstop behind the fast-path Pending check above: two POSTs
    // for the same callback that both read `pending` (overlapping in time) both
    // clear that check, but only one wins this UPDATE. The loser stops here with
    // a 409 and creates no message, so a single answer can never enqueue two
    // inbox `CallbackResponse` rows.
    match db::fulfill_callback(&state.pool, callback_id).await {
        Ok(true) => {}
        Ok(false) => {
            return error_response(
                StatusCode::CONFLICT,
                "callback_already_resolved",
                "Callback is already resolved",
            )
        }
        Err(e) => return db_error(e),
    }
    // Persist the response on the callback row so future
    // GET /agents/{id}/asked-questions can backfill SSE-missed answers.
    // Mirrors the agent-asker + system-asker paths in send_message::exec.
    if let Err(e) = db::set_callback_response_payload(&state.pool, callback_id, &body.payload).await
    {
        // This write runs immediately after the CAS claim, before any inbox
        // message exists or any side effect fires. Revert the claim to pending
        // so the lost response is retryable — a retry re-claims cleanly instead
        // of hitting `callback_already_resolved`. Single-delivery still holds:
        // the row only returns to pending because nothing was delivered.
        //
        // Best-effort: a crash between the claim and this revert leaves the
        // callback fulfilled-but-empty (a rare local-disk-write-failure window).
        // A transaction would close it but can't span the post-claim non-DB side
        // effects (the interrupt signal must precede message creation), so this
        // window is an accepted limitation.
        let _ = db::reopen_callback(&state.pool, callback_id).await;
        return db_error(e);
    }
    events::emit(
        &state.events,
        SystemEvent::CallbackFulfilled {
            id: callback_id.to_string(),
            response: body.payload.clone(),
            options: callback.options.clone().unwrap_or_default(),
        },
    );

    // Credential callbacks (issued by the create_http_integration /
    // create_mcp_integration / create_watcher flows) encrypt + persist the
    // user's answer and run kind-specific post-persist work before the
    // agent-facing message is framed below (which redacts the plaintext).
    let credential_outcome = match callback
        .purpose
        .as_deref()
        .and_then(CredentialPurpose::parse)
    {
        Some(CredentialPurpose::Integration) => {
            credentials::handle_http_integration_credential(
                state,
                user,
                agent_id,
                &callback,
                &body.payload,
            )
            .await
        }
        Some(CredentialPurpose::Mcp) => {
            credentials::handle_mcp_credential(state, user, agent_id, &callback, &body.payload)
                .await
        }
        Some(CredentialPurpose::Watcher) => {
            credentials::handle_watcher_credential(state, user, agent_id, &callback, &body.payload)
                .await
        }
        None => Ok(()),
    };
    if let Err(resp) = credential_outcome {
        return resp;
    }

    // Non-credential purpose hooks (the answer is NOT redacted): run approval
    // side effects before framing the agent's answer. request_github_repo
    // records the per-agent repo grant on "Approve".
    if callback.purpose.as_deref() == Some(crate::tools::request_github_repo::PURPOSE) {
        if let Err(resp) =
            github_grant::handle_github_repo_grant(state, agent_id, &callback, &body.payload).await
        {
            return resp;
        }
    }

    let atts = if body.attachments.is_empty() {
        None
    } else {
        Some(body.attachments.as_slice())
    };
    // Frame ask_user responses with the original question + options so the
    // agent can disambiguate on wake, even if compaction has since erased the
    // prior ask_user tool_call from history. Agent-to-agent callbacks never
    // have `question` set, so they pass through untouched. Credential
    // prompts get the answer redacted (see frame_ask_user_answer).
    let framed_payload = frame_ask_user_answer(
        callback.question.as_deref(),
        callback.options.as_deref(),
        callback.sub_questions.as_deref(),
        &body.payload,
        callback.purpose.as_deref(),
    );
    let sender = MessageSender::User(user.id.clone());
    match db::create_message(
        &state.pool,
        &sender,
        agent_id,
        MessageType::CallbackResponse,
        None,
        &framed_payload,
        Some(callback_id),
        atts,
    )
    .await
    {
        Ok(msg) => {
            tracing::info!(
                target: "saturn::api",
                agent_id = %agent_id,
                message_id = %msg.id,
                callback_id = %callback_id,
                message_type = %log_type,
                payload_preview = %callback_payload_log_preview(callback.purpose.as_deref(), &body.payload),
                "User callback response received via HTTP API"
            );
            let attachments = msg.attachments.clone().unwrap_or_default();
            events::emit(
                &state.events,
                SystemEvent::MessageSent {
                    id: msg.id.clone(),
                    sender: sender.clone(),
                    to: agent_id.to_string(),
                    msg_type: "callback_response".to_string(),
                    payload: msg.payload.clone(),
                    created_at: msg.created_at,
                    workstream: None,
                    attachments,
                },
            );
            (StatusCode::CREATED, Json(msg)).into_response()
        }
        Err(e) => db_error(e),
    }
}

async fn delete_message(
    State(state): State<AppState>,
    Path((agent_id, msg_id)): Path<(String, String)>,
) -> Response {
    // Check the message exists and belongs to this agent
    let msg = match db::get_message(&state.pool, &msg_id).await {
        Ok(Some(m)) => m,
        Ok(None) => return error_response(StatusCode::NOT_FOUND, "not_found", "Message not found"),
        Err(e) => return db_error(e),
    };

    if msg.to_agent != agent_id {
        return error_response(
            StatusCode::FORBIDDEN,
            "wrong_agent",
            "Message does not belong to this agent's inbox",
        );
    }

    if msg.processed {
        return error_response(
            StatusCode::CONFLICT,
            "already_processed",
            "Cannot delete an already processed message",
        );
    }

    match db::delete_unprocessed_message(&state.pool, &msg_id).await {
        Ok(true) => {
            let _ = apply_inbox_message_cascade(&state, &msg).await;
            events::emit(
                &state.events,
                SystemEvent::MessageDeleted {
                    id: msg_id.clone(),
                    agent_id: agent_id.clone(),
                    reason: "user_deleted".to_string(),
                },
            );
            Json(serde_json::json!({ "deleted": true })).into_response()
        }
        Ok(false) => error_response(
            StatusCode::CONFLICT,
            "already_processed",
            "Message was processed before it could be deleted",
        ),
        Err(e) => db_error(e),
    }
}

/// Outcome of running the inbox-delete cascade on a single message. Used by
/// both the single-delete (`DELETE /agents/{id}/inbox/{msg_id}`) and the
/// bulk-clear (`POST /agents/{id}/inbox/clear`) handlers so the cascade
/// contract is single-sourced.
#[derive(Debug, Default)]
struct InboxCascadeOutcome {
    callback_failed: bool,
    fork_terminated: bool,
}

/// Per-message cascade run after a queued inbox message is deleted. If the
/// message carried a `CallbackRequest` whose callback is still pending: fail
/// the callback, emit `CallbackFailed`, notify the asker (agent → inbox msg;
/// user → `UserCallbackFailed` SSE; system → no-op), and fire
/// `maybe_auto_terminate_after_callback` so any ephemeral fork on the
/// responder side unwinds. All steps are best-effort — errors logged, no
/// abort. Returns observable counts the caller surfaces in the response.
async fn apply_inbox_message_cascade(state: &AppState, msg: &db::Message) -> InboxCascadeOutcome {
    let mut outcome = InboxCascadeOutcome::default();
    if msg.msg_type != MessageType::CallbackRequest {
        return outcome;
    }
    let Some(callback_id) = msg.callback_id.as_deref() else {
        return outcome;
    };
    let cb = match db::get_callback(&state.pool, callback_id).await {
        Ok(Some(cb)) => cb,
        _ => return outcome,
    };
    // Dedup guard: if the callback is already failed (e.g. by clear-all's
    // Pass 1 fail_outgoing_asks fan-out), don't re-fail and don't re-emit
    // CallbackFailed/UserCallbackFailed. The Pass 2 inbox-drain still
    // deletes the row; we just skip the cascade work to avoid double events
    // and duplicate cascade inbox messages.
    if cb.status == db::CallbackStatus::Failed {
        return outcome;
    }
    let _ = db::fail_callback(&state.pool, callback_id, "message_deleted").await;
    outcome.callback_failed = true;
    events::emit(
        &state.events,
        SystemEvent::CallbackFailed {
            id: callback_id.to_string(),
            reason: "message_deleted".to_string(),
        },
    );
    // Notify the asker. Agent-asker: write a callback_failed message into
    // their inbox. User-asker: emit UserCallbackFailed SSE — users have no
    // inbox. System-asker: nothing to notify; the fork's auto-terminate
    // hook below catches the cleanup.
    match &cb.asker {
        crate::db::MessageSender::Agent(asker_agent) => {
            let _ = db::create_message(
                &state.pool,
                &MessageSender::Agent(msg.to_agent.clone()),
                asker_agent,
                MessageType::CallbackFailed,
                None,
                "Callback request message was deleted before processing",
                Some(callback_id),
                None,
            )
            .await;
        }
        crate::db::MessageSender::User(asker_user) => {
            events::emit(
                &state.events,
                SystemEvent::UserCallbackFailed {
                    callback_id: callback_id.to_string(),
                    user_id: asker_user.clone(),
                    reason: "message_deleted".to_string(),
                },
            );
        }
        crate::db::MessageSender::System => {}
    }
    if let Some(to) = cb.to_agent.as_deref() {
        if let Ok(true) = crate::lifecycle::maybe_auto_terminate_after_callback(
            &state.pool,
            &state.events,
            &state.config.workspace,
            &state.interrupt_map,
            to,
            callback_id,
        )
        .await
        {
            outcome.fork_terminated = true;
        }
    }
    outcome
}

/// Aggregate counters returned by `clear_inbox_inner` for a single agent.
/// Shared shape so both the per-agent endpoint and the canvas-wide
/// `POST /agents/clear-all` get the same observability surface.
#[derive(Debug, Default)]
pub(crate) struct InboxClearOutcome {
    pub deleted: u64,
    pub callbacks_failed: u64,
    pub auto_terminated_forks: u64,
}

/// Drain one agent's unprocessed inbox + run the per-message cascade.
/// Returns aggregate counters. Extracted from `clear_inbox` so the
/// canvas-wide `clear_all_handler` reuses the same source-of-truth for
/// the per-message cascade behavior.
pub(crate) async fn clear_inbox_inner(
    state: &AppState,
    agent_id: &str,
) -> Result<InboxClearOutcome, sqlx::Error> {
    let mut outcome = InboxClearOutcome::default();
    let msgs = db::get_agent_inbox(&state.pool, agent_id, false).await?;
    for msg in &msgs {
        // delete_unprocessed_message returns Ok(true) on actual delete,
        // Ok(false) if the row was processed between fetch and delete
        // (executor race). Skip races silently.
        if let Ok(true) = db::delete_unprocessed_message(&state.pool, &msg.id).await {
            outcome.deleted += 1;
            events::emit(
                &state.events,
                SystemEvent::MessageDeleted {
                    id: msg.id.clone(),
                    agent_id: agent_id.to_string(),
                    reason: "cleared".to_string(),
                },
            );
            let cascade = apply_inbox_message_cascade(state, msg).await;
            if cascade.callback_failed {
                outcome.callbacks_failed += 1;
            }
            if cascade.fork_terminated {
                outcome.auto_terminated_forks += 1;
            }
        }
    }
    Ok(outcome)
}

async fn clear_inbox(State(state): State<AppState>, Path(agent_id): Path<String>) -> Response {
    match db::get_agent(&state.pool, &agent_id).await {
        Ok(Some(_)) => {}
        Ok(None) => return error_response(StatusCode::NOT_FOUND, "not_found", "Agent not found"),
        Err(e) => return db_error(e),
    }

    let outcome = match clear_inbox_inner(&state, &agent_id).await {
        Ok(o) => o,
        Err(e) => return db_error(e),
    };

    Json(serde_json::json!({
        "deleted": outcome.deleted,
        "callbacks_failed": outcome.callbacks_failed,
        "auto_terminated_forks": outcome.auto_terminated_forks,
    }))
    .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn callback_payload_log_preview_redacts_integration_credential() {
        assert_eq!(
            callback_payload_log_preview(Some("integration_credential"), "sk-secret-token-xyz"),
            "[credential redacted]"
        );
    }

    #[test]
    fn callback_payload_log_preview_redacts_mcp_credential() {
        assert_eq!(
            callback_payload_log_preview(Some("mcp_credential"), "bot-token-123"),
            "[credential redacted]"
        );
    }

    #[test]
    fn callback_payload_log_preview_redacts_watcher_credential() {
        assert_eq!(
            callback_payload_log_preview(Some("watcher_credential"), "AKIA-aws-secret"),
            "[credential redacted]"
        );
    }

    #[test]
    fn callback_payload_log_preview_preserves_non_credential_preview() {
        assert_eq!(
            callback_payload_log_preview(None, "the answer is yes"),
            "the answer is yes"
        );
        // Future-proofing: an unknown purpose isn't auto-treated as a
        // credential. If a new credential purpose ships, both
        // `purpose_is_credential` and `frame_ask_user_answer` must be updated.
        assert_eq!(
            callback_payload_log_preview(Some("some_future_non_credential_purpose"), "hello"),
            "hello"
        );
    }

    #[test]
    fn callback_payload_log_preview_truncates_long_non_credential() {
        let long = "x".repeat(500);
        let preview = callback_payload_log_preview(None, &long);
        // truncate() caps at max_len; the exact wrap shape (ellipsis or not) is
        // owned by util::truncate, so we just assert "shorter than input".
        assert!(
            preview.len() < long.len(),
            "non-credential preview should be truncated; got {} chars from {} input",
            preview.len(),
            long.len()
        );
    }

    fn subs() -> Vec<crate::db::SubQuestion> {
        vec![
            crate::db::SubQuestion {
                question: "Which database?".into(),
                options: vec!["postgres".into(), "sqlite".into()],
            },
            crate::db::SubQuestion {
                question: "Deploy now?".into(),
                options: vec![],
            },
        ]
    }

    #[test]
    fn frame_batched_answer_pairs_each_question_to_its_answer() {
        let payload = serde_json::json!([
            { "question": "Which database?", "answer": "postgres" },
            { "question": "Deploy now?", "answer": "yes" },
        ])
        .to_string();
        let out = frame_batched_answer(&subs(), &payload);
        assert!(out.contains("Question: Which database?"));
        assert!(out.contains("Options: postgres, sqlite"));
        assert!(out.contains("Answer: postgres"));
        assert!(out.contains("Question: Deploy now?"));
        assert!(out.contains("Answer: yes"));
        // A free-form sub-question shows no Options line.
        let deploy_block = out.split("Question: Deploy now?").nth(1).unwrap();
        assert!(!deploy_block.contains("Options:"));
    }

    #[test]
    fn frame_batched_answer_matches_by_question_text_when_reordered() {
        // Answers in reverse order still pair correctly via question-text match.
        let payload = serde_json::json!([
            { "question": "Deploy now?", "answer": "no" },
            { "question": "Which database?", "answer": "sqlite" },
        ])
        .to_string();
        let out = frame_batched_answer(&subs(), &payload);
        let db_block = out.split("Question: Which database?").nth(1).unwrap();
        assert!(
            db_block.starts_with("\nOptions: postgres, sqlite\nAnswer: sqlite"),
            "Q1 must pair with sqlite regardless of payload order, got: {out}"
        );
    }

    #[test]
    fn frame_batched_answer_marks_missing_array_entry_as_no_answer() {
        // Well-formed array but missing the Q2 entry → Q2 shows "(no answer)".
        let payload = serde_json::json!([
            { "question": "Which database?", "answer": "postgres" },
        ])
        .to_string();
        let out = frame_batched_answer(&subs(), &payload);
        assert!(out.contains("Answer: postgres"));
        assert!(
            out.contains("Answer: (no answer)"),
            "unanswered sub-question must render a placeholder, got: {out}"
        );
    }

    #[test]
    fn frame_batched_answer_keeps_distinct_answers_for_duplicate_question_text() {
        // Two sub-questions with byte-identical text must each render their own
        // answer — positional pairing prevents both collapsing onto the first
        // payload entry's answer.
        let dup_subs = vec![
            crate::db::SubQuestion {
                question: "Pick one".into(),
                options: vec![],
            },
            crate::db::SubQuestion {
                question: "Pick one".into(),
                options: vec![],
            },
        ];
        let payload = serde_json::json!([
            { "question": "Pick one", "answer": "first" },
            { "question": "Pick one", "answer": "second" },
        ])
        .to_string();
        let out = frame_batched_answer(&dup_subs, &payload);
        assert!(out.contains("Answer: first"), "got: {out}");
        assert!(out.contains("Answer: second"), "got: {out}");
        assert_eq!(out.matches("Answer: first").count(), 1, "got: {out}");
    }

    #[test]
    fn frame_batched_answer_applies_plain_text_payload_to_every_question() {
        // The Dismiss button sends a plain string, not the JSON array. It must
        // read as a decline on EVERY sub-question, not vanish into "(no answer)".
        let out = frame_batched_answer(&subs(), "User declined to answer.");
        assert_eq!(out.matches("Answer: User declined to answer.").count(), 2);
        assert_eq!(out.matches("Answer: (no answer)").count(), 0);
    }

    #[test]
    fn frame_ask_user_answer_routes_batches_to_batched_framing() {
        let s = subs();
        let payload = serde_json::json!([
            { "question": "Which database?", "answer": "postgres" },
            { "question": "Deploy now?", "answer": "yes" },
        ])
        .to_string();
        // sub_questions present (non-empty) → batched path, ignoring scalar args.
        let out = frame_ask_user_answer(None, None, Some(&s), &payload, None);
        assert!(out.contains("Question: Which database?"));
        assert!(out.contains("Question: Deploy now?"));
    }

    #[test]
    fn frame_ask_user_answer_empty_sub_questions_uses_scalar_path() {
        // An empty sub_questions slice must not hijack the single-question path.
        let out = frame_ask_user_answer(Some("Q?"), None, Some(&[]), "A", None);
        assert_eq!(out, "Question: Q?\n\nAnswer: A");
    }

    #[test]
    fn purpose_is_credential_matches_known_purposes() {
        assert!(purpose_is_credential(Some("integration_credential")));
        assert!(purpose_is_credential(Some("mcp_credential")));
        assert!(purpose_is_credential(Some("watcher_credential")));
        assert!(!purpose_is_credential(None));
        assert!(!purpose_is_credential(Some("ask_user")));
        assert!(!purpose_is_credential(Some("")));
    }

    /// Concurrency invariant — source-level because the dispatcher race that
    /// makes the order matter isn't exercised in tests (an idle agent makes the
    /// signal a no-op and an executing one receives it either way, so no
    /// behavioral test distinguishes the orderings). In `post_message_impl` the
    /// priority `interrupt::signal` MUST precede `db::create_message`: if the
    /// message is created first, the dispatcher can spawn the turn that
    /// processes it and install that turn's interrupt channel before the signal
    /// fires, so the signal aborts the *processing* turn — the priority message
    /// is recorded, the framing lands after it, and it's never handled.
    #[test]
    fn priority_signal_precedes_message_create() {
        let src = include_str!("messages.rs");
        let body = src
            .split("async fn post_message_impl")
            .nth(1)
            .and_then(|s| s.split("\nasync fn ").next())
            .expect("post_message_impl present in source");
        let signal_at = body
            .find("interrupt::signal(")
            .expect("post_message_impl must signal the priority interrupt");
        let create_at = body
            .find("db::create_message(")
            .expect("post_message_impl must create the message");
        assert!(
            signal_at < create_at,
            "interrupt::signal must precede db::create_message in post_message_impl \
             (signal@{signal_at} vs create@{create_at}) — otherwise the priority signal \
             races onto the turn dispatched to process the message and aborts it"
        );
    }
}
