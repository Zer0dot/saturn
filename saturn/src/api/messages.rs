use super::auth::CurrentUser;
use super::{
    db_error, error_response, require_live_agent, validate_attachments_in_uploads_dir,
    validate_pagination, AppState,
};
use crate::db::{self, CallbackStatus, CredentialPurpose, MessageSender, MessageType, User};
use crate::events::{self, SystemEvent};
use crate::util::truncate;
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Extension, Json};
use reservations::{ReservationRequest, Reservations};

mod credentials;
mod github_grant;
mod private_host_grant;
mod reservations;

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
    #[serde(default, deserialize_with = "reservations::deserialize_present_string")]
    reservation_id: Option<String>,
}

/// Bad uploads-dir config → 500; bad client paths → 400.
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

/// Whether `purpose` is a known credential kind (`CredentialPurpose::parse`).
fn purpose_is_credential(purpose: Option<&str>) -> bool {
    purpose.and_then(CredentialPurpose::parse).is_some()
}

/// Log preview for callback responses: credential answers are redacted
/// (logs sit outside the at-rest encrypt boundary); others get a 200-char preview.
fn callback_payload_log_preview(purpose: Option<&str>, payload: &str) -> String {
    if purpose_is_credential(purpose) {
        "[credential redacted]".to_string()
    } else {
        truncate(payload, 200)
    }
}

/// Frames a user's ask_user answer with the original question+options so the
/// agent sees the full Q&A on wake. Precedence: non-empty `sub_questions` →
/// batched block; else single question → Q/O/A (credentials redacted); else raw answer.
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
    // Blank lines between every part: the question body is markdown, and a
    // label glued to its first line hides headings, lists and fences.
    let mut out = format!("Question:\n\n{}\n\n", q.trim());
    if let Some(opts) = options {
        if !opts.is_empty() {
            out.push_str(&format!("Options: {}\n\n", opts.join(", ")));
        }
    }
    // Credential answers are redacted; hint is `CredentialPurpose::agent_history_hint`.
    let displayed_answer = match purpose.and_then(CredentialPurpose::parse) {
        Some(p) => p.agent_history_hint().to_string(),
        None => answer.to_string(),
    };
    out.push_str(&format!("Answer: {}", displayed_answer));
    out
}

/// Pairs each sub-question with its answer from the client's JSON array,
/// matched positionally with a question-text fallback (keeps duplicate-text
/// questions distinct on reorder); non-array payload declines every sub-question.
fn frame_batched_answer(subs: &[crate::db::SubQuestion], answer_payload: &str) -> String {
    let parsed = serde_json::from_str::<Vec<serde_json::Value>>(answer_payload).ok();
    // Non-array payload = blanket answer for every sub-question.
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
        // Positional match first, text fallback — keeps duplicate sub-questions distinct.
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
        out.push_str(&format!("Question:\n\n{}\n\n", sub.question.trim()));
        if !sub.options.is_empty() {
            out.push_str(&format!("Options: {}\n\n", sub.options.join(", ")));
        }
        out.push_str(&format!("Answer: {}\n", ans));
    }
    out
}

/// Emits `MessageSent` for a freshly created `Message` row, deriving
/// `msg_type`/`urgency` from it so every call site produces an identical payload.
pub(crate) fn emit_message_sent(
    events: &tokio::sync::broadcast::Sender<SystemEvent>,
    msg: &db::Message,
) {
    events::emit(
        events,
        SystemEvent::MessageSent {
            id: msg.id.clone(),
            sender: msg.sender.clone(),
            to: msg.to_agent.clone(),
            msg_type: msg.msg_type.as_str().to_string(),
            urgency: msg.urgency.as_str().to_string(),
            payload: msg.payload.clone(),
            created_at: msg.created_at,
            workstream: msg.workstream.clone(),
            attachments: msg.attachments.clone().unwrap_or_default(),
        },
    );
}

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route("/agents/{id}/priority", post(post_priority))
        .route("/agents/{id}/priority/reservations", post(reserve_priority))
        .route_layer(Extension(Reservations::default()))
        .route("/agents/{id}/inbox", get(get_inbox).post(post_inbox))
        .route("/agents/{id}/outbox", get(get_outbox))
        .route(
            "/agents/{id}/callbacks/{callback_id}/decline-credential",
            post(decline_credential),
        )
        .route("/agents/{id}/inbox/clear", post(clear_inbox))
        .route("/agents/{id}/inbox/{msg_id}", delete(delete_message))
}

async fn get_inbox(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(query): Query<InboxQuery>,
) -> Response {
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
    if body.reservation_id.is_some() {
        return reservations::invalid();
    }
    post_message_impl(state, user, id, body, db::Urgency::Normal, None).await
}

async fn reserve_priority(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    Extension(reservations): Extension<Reservations>,
    Path(id): Path<String>,
    Json(body): Json<ReservationRequest>,
) -> Response {
    reservations.issue(&state, user.id, id, body).await
}

async fn post_priority(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    Extension(reservations): Extension<Reservations>,
    Path(id): Path<String>,
    Json(mut body): Json<MessagePayload>,
) -> Response {
    let reservation_id = body.reservation_id.take();
    if let Some(message_id) = &reservation_id {
        if !reservations.claim(message_id, &user.id, &id, body.callback_id.as_deref()) {
            return reservations::invalid();
        }
    }
    post_message_impl(state, user, id, body, db::Urgency::Priority, reservation_id).await
}

fn callback_already_resolved() -> Response {
    error_response(
        StatusCode::CONFLICT,
        "callback_already_resolved",
        "Callback is already resolved",
    )
}

fn emit_callback_fulfilled(state: &AppState, callback: &db::Callback, answer: &str) {
    events::emit(
        &state.events,
        SystemEvent::CallbackFulfilled {
            id: callback.id.clone(),
            response: answer.to_string(),
            options: callback.options.clone().unwrap_or_default(),
        },
    );
}

async fn decline_credential(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    Path((id, callback_id)): Path<(String, String)>,
    body: Bytes,
) -> Response {
    if serde_json::from_slice::<serde_json::Value>(&body)
        .is_ok_and(|body| body.get("reservation_id").is_some())
    {
        return reservations::invalid();
    }
    if let Err(resp) = require_live_agent(
        &state.pool,
        &id,
        "Cannot answer callbacks for a terminated agent",
    )
    .await
    {
        return resp;
    }
    handle_callback_response(&state, &user, &id, None, &callback_id, None).await
}

/// Shared body for `POST /agents/{id}/inbox` and `/priority`; both create a
/// Standard message — only urgency differs, and only the urgent path emits
/// `PriorityMessage` interrupts.
async fn post_message_impl(
    state: AppState,
    user: User,
    id: String,
    body: MessagePayload,
    urgency: db::Urgency,
    reservation_id: Option<String>,
) -> Response {
    if reservation_id.is_none() {
        if let Err(resp) = require_live_agent(
            &state.pool,
            &id,
            "Cannot send messages to a terminated agent",
        )
        .await
        {
            return resp;
        }
    }

    if !body.attachments.is_empty() {
        if let Err((status, msg)) =
            validate_attachments(&body.attachments, &state.config.uploads.dir)
        {
            return error_response(status, "invalid_attachment", &msg);
        }
    }

    if let Some(ref cb_id) = body.callback_id {
        return handle_callback_response(&state, &user, &id, Some(&body), cb_id, reservation_id)
            .await;
    }

    let atts = if body.attachments.is_empty() {
        None
    } else {
        Some(body.attachments.as_slice())
    };
    let sender = MessageSender::User(user.id.clone());
    let delivered = if let Some(message_id) = reservation_id {
        db::create_reserved_priority_message(
            &state.pool,
            message_id,
            &sender,
            &id,
            &body.payload,
            atts,
            &state.interrupt_map,
        )
        .await
        .map_err(reservations::delivery_error)
    } else {
        // A published row could dispatch a turn before we signal it.
        if urgency.is_priority() {
            crate::interrupt::signal(
                &state.interrupt_map,
                &id,
                crate::interrupt::InterruptCause::PriorityMessage,
            );
        }
        db::create_message(
            &state.pool,
            &sender,
            &id,
            MessageType::Standard,
            urgency,
            None,
            &body.payload,
            None,
            atts,
        )
        .await
        .map_err(db_error)
    };
    match delivered {
        Ok(msg) => {
            tracing::info!(
                target: "saturn::api",
                agent_id = %id,
                message_id = %msg.id,
                urgency = %urgency.as_str(),
                payload_preview = %truncate(&body.payload, 200),
                "User message received via HTTP API"
            );
            emit_message_sent(&state.events, &msg);
            (StatusCode::CREATED, Json(msg)).into_response()
        }
        Err(response) => response,
    }
}

/// Validates, fulfills, and records a user's ask_user callback response.
async fn handle_callback_response(
    state: &AppState,
    user: &User,
    agent_id: &str,
    body: Option<&MessagePayload>,
    callback_id: &str,
    reservation_id: Option<String>,
) -> Response {
    let selected = if reservation_id.is_some() {
        db::get_reservable_callback(&state.pool, callback_id, agent_id, &user.id).await
    } else {
        db::get_callback(&state.pool, callback_id).await
    };
    let callback = match selected {
        Ok(Some(cb)) => cb,
        Ok(None) if reservation_id.is_some() => return reservations::invalid(),
        Ok(None) => {
            return error_response(
                StatusCode::NOT_FOUND,
                "callback_not_found",
                "Callback not found",
            )
        }
        Err(e) => return db_error(e),
    };

    // Must be user-facing (to_agent=NULL).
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

    // Asker must be the target agent; user/system-asker callbacks fulfill via send_message.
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

    // A targeted callback may only be answered by its target user.
    if let Some(ref target_id) = callback.target_user_id {
        if target_id != &user.id {
            return error_response(
                StatusCode::FORBIDDEN,
                "wrong_user",
                "This callback is addressed to a different user",
            );
        }
    }

    let credential_purpose = callback
        .purpose
        .as_deref()
        .and_then(CredentialPurpose::parse);
    let declined = body.is_none();
    if declined && credential_purpose.is_none() {
        return error_response(
            StatusCode::BAD_REQUEST,
            "invalid_callback",
            "This callback is not a credential request",
        );
    }
    let (payload, attachments) = body
        .map(|body| (body.payload.as_str(), body.attachments.as_slice()))
        .unwrap_or((db::DECLINED_CREDENTIAL_ANSWER, &[]));
    let public_purpose = if declined {
        None
    } else {
        callback.purpose.as_deref()
    };
    let public_answer = credential_purpose
        .filter(|_| !declined)
        .map(CredentialPurpose::agent_history_hint)
        .unwrap_or(payload);
    let sender = MessageSender::User(user.id.clone());
    let framed_payload = frame_ask_user_answer(
        callback.question.as_deref(),
        callback.options.as_deref(),
        callback.sub_questions.as_deref(),
        public_answer,
        public_purpose,
    );
    let atts = (!attachments.is_empty()).then_some(attachments);
    if public_purpose.is_none() {
        let delivery = db::CallbackInboxDelivery {
            sender: &sender,
            recipient: agent_id,
            payload: &framed_payload,
            workstream: None,
            attachments: atts,
        };
        let published = if let Some(message_id) = reservation_id {
            db::publish_reserved_callback_answer(
                &state.pool,
                callback_id,
                public_answer,
                delivery,
                &state.interrupt_map,
                message_id,
            )
            .await
            .map_err(reservations::delivery_error)
        } else {
            db::publish_callback_answer(
                &state.pool,
                callback_id,
                public_answer,
                Some(delivery),
                &state.interrupt_map,
                None,
            )
            .await
            .map_err(db_error)
        };
        return match published {
            Ok(Some(db::CallbackAnswerPublication::Inbox(message))) => {
                events::emit(
                    &state.events,
                    SystemEvent::CallbackFulfilled {
                        id: callback_id.to_string(),
                        response: public_answer.to_string(),
                        options: callback.options.clone().unwrap_or_default(),
                    },
                );
                tracing::info!(
                    target: "saturn::api",
                    agent_id = %agent_id,
                    message_id = %message.id,
                    callback_id = %callback_id,
                    payload_preview = %callback_payload_log_preview(None, payload),
                    "User callback response received via HTTP API"
                );
                emit_message_sent(&state.events, &message);
                (StatusCode::CREATED, Json(message)).into_response()
            }
            Ok(None) => error_response(
                StatusCode::CONFLICT,
                "callback_already_resolved",
                "Callback is already resolved",
            ),
            Ok(Some(
                db::CallbackAnswerPublication::RecipientGone
                | db::CallbackAnswerPublication::Direct,
            )) => error_response(
                StatusCode::NOT_FOUND,
                "not_found",
                "Agent is no longer active",
            ),
            Err(response) => response,
        };
    }
    // The guard spans hooks, not a SQLite or interrupt mutex.
    // A repo-grant approval by someone who may not grant is answered with
    // the refusal instead, decided before anything is written.
    let refusal = if callback.purpose.as_deref() == Some(crate::tools::request_github_repo::PURPOSE)
    {
        match github_grant::refused_approval(state, user, payload).await {
            Ok(refusal) => refusal,
            Err(resp) => return resp,
        }
    } else {
        None
    };
    let public_answer = refusal.unwrap_or(public_answer);
    let _publication = crate::callback_delivery::UserAnswerGuard::new(agent_id);
    let credential_outcome =
        if let Some(purpose @ (CredentialPurpose::Mcp | CredentialPurpose::Watcher)) =
            credential_purpose
        {
            credentials::handle_collected_env_credential(
                state, user, agent_id, &callback, purpose, payload,
            )
            .await
        } else {
            // First response wins before any integration or grant side effects.
            match db::fulfill_callback(&state.pool, callback_id).await {
                Ok(true) => {}
                Ok(false) => return callback_already_resolved(),
                Err(e) => return db_error(e),
            }
            if let Err(e) =
                db::set_callback_response_payload(&state.pool, callback_id, public_answer).await
            {
                let _ = db::reopen_callback(&state.pool, callback_id).await;
                return db_error(e);
            }
            emit_callback_fulfilled(state, &callback, public_answer);
            if credential_purpose == Some(CredentialPurpose::Integration) {
                credentials::handle_http_integration_credential(
                    state, user, agent_id, &callback, payload,
                )
                .await
            } else {
                Ok(())
            }
        };
    if let Err(resp) = credential_outcome {
        return resp;
    }

    // Non-credential hook (answer not redacted): records the per-agent GitHub repo grant.
    if callback.purpose.as_deref() == Some(crate::tools::request_github_repo::PURPOSE) {
        if let Err(resp) =
            github_grant::handle_github_repo_grant(state, agent_id, &callback, public_answer).await
        {
            return resp;
        }
    }

    // Same shape: records the per-agent private-host grant on approval.
    if callback.purpose.as_deref() == Some(crate::tools::request_private_host::PURPOSE) {
        if let Err(resp) =
            private_host_grant::handle_private_host_grant(state, agent_id, &callback, payload).await
        {
            return resp;
        }
    }

    // Frames with the original question so the agent can disambiguate a lost tool_call.
    let framed_payload = frame_ask_user_answer(
        callback.question.as_deref(),
        callback.options.as_deref(),
        callback.sub_questions.as_deref(),
        public_answer,
        callback.purpose.as_deref(),
    );
    let sender = MessageSender::User(user.id.clone());
    // Answers get priority treatment: wake a mid-turn asker. Signal BEFORE
    // creating the message (same dispatcher race as post_message_impl).
    crate::interrupt::signal(
        &state.interrupt_map,
        agent_id,
        crate::interrupt::InterruptCause::PriorityMessage,
    );
    match db::create_message(
        &state.pool,
        &sender,
        agent_id,
        MessageType::CallbackResponse,
        db::Urgency::Normal,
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
                payload_preview = %callback_payload_log_preview(callback.purpose.as_deref(), payload),
                "User callback response received via HTTP API"
            );
            emit_message_sent(&state.events, &msg);
            (StatusCode::CREATED, Json(msg)).into_response()
        }
        Err(e) => db_error(e),
    }
}

async fn delete_message(
    State(state): State<AppState>,
    Path((agent_id, msg_id)): Path<(String, String)>,
) -> Response {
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

/// Outcome of the inbox-delete cascade; shared by single- and bulk-delete.
#[derive(Debug, Default)]
struct InboxCascadeOutcome {
    callback_failed: bool,
    fork_terminated: bool,
}

/// Cascade after deleting a queued inbox message: a pending `CallbackRequest`
/// gets failed + `CallbackFailed` emitted, the asker notified (agent → inbox
/// msg; user → SSE; system → no-op), and any ephemeral fork auto-terminated. Best-effort.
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
    if !matches!(
        db::fail_callback(&state.pool, callback_id, "message_deleted").await,
        Ok(true)
    ) {
        return outcome;
    }
    outcome.callback_failed = true;
    events::emit(
        &state.events,
        SystemEvent::CallbackFailed {
            id: callback_id.to_string(),
            reason: "message_deleted".to_string(),
        },
    );
    // Notify asker: agent → inbox message; user → SSE (no inbox); system → nothing.
    match &cb.asker {
        crate::db::MessageSender::Agent(asker_agent) => {
            // Failure notices wake a mid-turn asker like priority; signal first.
            crate::interrupt::signal(
                &state.interrupt_map,
                asker_agent,
                crate::interrupt::InterruptCause::PriorityMessage,
            );
            let _ = db::create_message(
                &state.pool,
                &MessageSender::Agent(msg.to_agent.clone()),
                asker_agent,
                MessageType::CallbackFailed,
                db::Urgency::Normal,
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

/// Aggregate counters from `clear_inbox_inner`; shared by the per-agent
/// endpoint and canvas-wide clear-all.
#[derive(Debug, Default)]
pub(crate) struct InboxClearOutcome {
    pub deleted: u64,
    pub callbacks_failed: u64,
    pub auto_terminated_forks: u64,
}

/// Drains one agent's unprocessed inbox + runs the per-message cascade;
/// also used by the canvas-wide clear-all handler.
pub(crate) async fn clear_inbox_inner(
    state: &AppState,
    agent_id: &str,
) -> Result<InboxClearOutcome, sqlx::Error> {
    let mut outcome = InboxClearOutcome::default();
    let msgs = db::get_agent_inbox(&state.pool, agent_id, false).await?;
    for msg in &msgs {
        // Ok(false) = processed between fetch and delete (executor race); skip silently.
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
        // Unknown ≠ credential; new purposes update this fn + frame_ask_user_answer.
        assert_eq!(
            callback_payload_log_preview(Some("some_future_non_credential_purpose"), "hello"),
            "hello"
        );
    }

    #[test]
    fn callback_payload_log_preview_truncates_long_non_credential() {
        let long = "x".repeat(500);
        let preview = callback_payload_log_preview(None, &long);
        // Wrap shape is util::truncate's job; we just assert "shorter than input".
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
        assert!(out.contains("Which database?"));
        assert!(out.contains("Options: postgres, sqlite"));
        assert!(out.contains("Answer: postgres"));
        assert!(out.contains("Deploy now?"));
        assert!(out.contains("Answer: yes"));
        // A free-form sub-question shows no Options line.
        let deploy_block = out.split("Deploy now?").nth(1).unwrap();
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
        let db_block = out.split("Which database?").nth(1).unwrap();
        assert!(
            db_block.starts_with("\n\nOptions: postgres, sqlite\n\nAnswer: sqlite"),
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
        // Duplicate-text sub-questions must each render their own answer —
        // positional pairing prevents both collapsing onto the first entry.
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
        // Dismiss sends plain text, not JSON; declines every question, not "(no answer)".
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
        assert!(out.contains("Which database?"));
        assert!(out.contains("Deploy now?"));
    }

    #[test]
    fn frame_ask_user_answer_empty_sub_questions_uses_scalar_path() {
        // An empty sub_questions slice must not hijack the single-question path.
        let out = frame_ask_user_answer(Some("Q?"), None, Some(&[]), "A", None);
        assert_eq!(out, "Question:\n\nQ?\n\nAnswer: A");
    }

    // The client renders this text as markdown, so a label glued to the
    // question's first line would swallow its heading/list/fence.
    #[test]
    fn frame_ask_user_answer_starts_the_question_body_on_its_own_line() {
        let out = frame_ask_user_answer(
            Some("### Styling\n\nWhich one?"),
            Some(&["JSON".into(), "YAML".into()]),
            None,
            "YAML",
            None,
        );
        assert_eq!(
            out,
            "Question:\n\n### Styling\n\nWhich one?\n\nOptions: JSON, YAML\n\nAnswer: YAML"
        );
    }

    #[test]
    fn frame_batched_answer_separates_entries_with_a_blank_line() {
        let payload = serde_json::json!([
            { "question": "Which database?", "answer": "postgres" },
            { "question": "Deploy now?", "answer": "yes" },
        ])
        .to_string();
        let out = frame_batched_answer(&subs(), &payload);
        assert_eq!(
            out,
            "Question:\n\nWhich database?\n\nOptions: postgres, sqlite\n\nAnswer: postgres\n\n\
             Question:\n\nDeploy now?\n\nAnswer: yes\n"
        );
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

    /// Source-level check: the ordering race isn't behaviorally exercisable
    /// (idle → no-op; executing → receives either way). `interrupt::signal`
    /// MUST precede `db::create_message` in `post_message_impl` — creating first
    /// lets the dispatcher install the turn's channel before the signal fires, aborting it.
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

    /// Same signal-before-create invariant for ask_user answer delivery.
    #[test]
    fn callback_answer_signal_precedes_message_create() {
        let src = include_str!("messages.rs");
        let body = src
            .split("async fn handle_callback_response")
            .nth(1)
            .and_then(|s| s.split("\nasync fn ").next())
            .expect("handle_callback_response present in source");
        let signal_at = body
            .find("interrupt::signal(")
            .expect("handle_callback_response must signal the asker interrupt");
        let create_at = body
            .find("db::create_message(")
            .expect("handle_callback_response must create the message");
        assert!(
            signal_at < create_at,
            "interrupt::signal must precede db::create_message in handle_callback_response \
             (signal@{signal_at} vs create@{create_at})"
        );
    }

    /// Same signal-before-create invariant for the inbox-delete cascade.
    #[test]
    fn cascade_failure_signal_precedes_message_create() {
        let src = include_str!("messages.rs");
        let body = src
            .split("async fn apply_inbox_message_cascade")
            .nth(1)
            .and_then(|s| s.split("\nasync fn ").next())
            .expect("apply_inbox_message_cascade present in source");
        let signal_at = body
            .find("interrupt::signal(")
            .expect("apply_inbox_message_cascade must signal the asker interrupt");
        let create_at = body
            .find("db::create_message(")
            .expect("apply_inbox_message_cascade must create the message");
        assert!(
            signal_at < create_at,
            "interrupt::signal must precede db::create_message in apply_inbox_message_cascade \
             (signal@{signal_at} vs create@{create_at})"
        );
    }
}
