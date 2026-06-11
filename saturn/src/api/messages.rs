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

/// Frame a user's ask_user answer with the original question + options so the
/// agent sees the full Q&A unit on wake. Pass-through when the callback has no
/// question (agent-to-agent callbacks).
fn frame_ask_user_answer(
    question: Option<&str>,
    options: Option<&[String]>,
    answer: &str,
    purpose: Option<&str>,
) -> String {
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

/// Recover the env var name from a `create_mcp_integration`-issued callback
/// question. The question is shaped as:
///   "Agent '<title>' wants to register MCP integration '<name>'. Provide the
///    value for environment variable `<ENV_VAR>`: <user-supplied prompt>"
/// We pluck out the value between the first pair of backticks. Returns None
/// if the question doesn't match the expected shape — caller logs and 500s.
fn extract_mcp_env_var_name(question: &str) -> Option<String> {
    let start = question.find('`')? + 1;
    let rest = question.get(start..)?;
    let end = rest.find('`')?;
    Some(rest[..end].to_string())
}

/// Steps 1-5 of every credential-callback arm: validate `purpose_ref`, optionally
/// parse the env-var marker out of the question text (`name_prefix == "integration"`
/// skips parsing — HTTP integrations are single-credential), encrypt the user's
/// plaintext, build the deterministic credential name (`<prefix>:<id>` for HTTP,
/// `<prefix>:<id>:<var>` for MCP/watcher), and persist. Returns
/// `(integration_id, env_var_opt, credential)`; error codes preserved exactly
/// (`callback_missing_purpose_ref`, `callback_question_unparseable`).
async fn persist_credential_from_callback(
    state: &AppState,
    user: &User,
    callback: &db::Callback,
    plaintext: &str,
    name_prefix: &str,
) -> Result<(String, Option<String>, db::Credential), Response> {
    let integration_id = callback.purpose_ref.as_deref().ok_or_else(|| {
        error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "callback_missing_purpose_ref",
            "Credential callback has no integration id",
        )
    })?;

    // HTTP integrations are single-credential and don't encode an env var in
    // the question; MCP/watcher do. Drive the divergence off the prefix.
    let needs_env_var = name_prefix != "integration";
    let env_var_opt = if needs_env_var {
        Some(
            callback
                .question
                .as_deref()
                .and_then(extract_mcp_env_var_name)
                .ok_or_else(|| {
                    error_response(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "callback_question_unparseable",
                        "Credential callback question doesn't carry an env-var marker",
                    )
                })?,
        )
    } else {
        None
    };

    let cred_name = match env_var_opt.as_deref() {
        Some(var) => format!("{}:{}:{}", name_prefix, integration_id, var),
        None => format!("{}:{}", name_prefix, integration_id),
    };

    let encrypted = crate::credentials::encrypt(&state.credential_key, plaintext);
    let credential = db::create_credential(&state.pool, &user.id, &cred_name, encrypted)
        .await
        .map_err(db_error)?;

    Ok((integration_id.to_string(), env_var_opt, credential))
}

/// Upgrade any HTTP integrations that reference this credential by
/// `credential_lookup_name` (catalog-install pattern). Per integration,
/// flip `config.credential_status` from `"missing"` to `"set"` and emit
/// `IntegrationUpdated` so the visualizer's "credential missing" badge
/// clears without a refetch. Best-effort: DB errors logged but not fatal —
/// the credential is persisted regardless, so the runtime request path
/// resolves successfully. Only the cosmetic status field is at stake.
async fn upgrade_companion_http_integrations(
    state: &AppState,
    agent_id: &str,
    user: &User,
    credential_name: &str,
) {
    match db::upgrade_http_integrations_for_credential_lookup(&state.pool, credential_name).await {
        Ok(upgraded) => {
            for http_id in upgraded {
                events::emit(
                    &state.events,
                    SystemEvent::IntegrationUpdated {
                        id: http_id,
                        agent_id: agent_id.to_string(),
                        kind: "http".to_string(),
                        fields_changed: vec!["credential_status".to_string()],
                        by: crate::events::IntegrationActor::User(user.id.clone()),
                    },
                );
            }
        }
        Err(e) => {
            tracing::warn!(
                credential_name,
                error = %e,
                "post-credential companion HTTP integration upgrade failed; \
                 runtime request path will still resolve the credential by name"
            );
        }
    }
}

/// Register an MCP integration with the supervisor after every required
/// credential has been collected. Pulls all stored credentials for the
/// integration, decrypts them, builds the env, and calls
/// `supervisor.register(spec)`. Status mirroring is the supervisor's job.
async fn register_mcp_after_last_credential(
    state: &AppState,
    user: &User,
    agent_id: &str,
    integration_id: &str,
) -> Result<(), Response> {
    let integration = match db::get_integration(&state.pool, integration_id).await {
        Ok(Some(i)) => i,
        Ok(None) => {
            return Err(error_response(
                StatusCode::NOT_FOUND,
                "integration_not_found",
                "MCP integration row vanished before register",
            ));
        }
        Err(e) => return Err(db_error(e)),
    };
    let command = match integration.config.get("command").and_then(|v| v.as_str()) {
        Some(c) if !c.is_empty() => c.to_string(),
        _ => {
            return Err(error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "mcp_config_invalid",
                "MCP integration is missing `command` in config",
            ));
        }
    };
    let args: Vec<String> = integration
        .config
        .get("args")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();

    // Helper assembles the env map; we map its variants back to the
    // distinct error responses this endpoint has always returned (db_error
    // for list failures, `credential_decrypt_failed` for decrypt failures).
    let env = match crate::mcp::build_mcp_env_from_credentials(
        &state.pool,
        &state.credential_key,
        integration_id,
    )
    .await
    {
        Ok(e) => e,
        Err(crate::mcp::McpError::CredentialList { source, .. }) => return Err(db_error(source)),
        Err(crate::mcp::McpError::CredentialDecrypt { source, .. }) => {
            return Err(error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "credential_decrypt_failed",
                &format!("MCP credential decrypt failed: {}", source),
            ));
        }
        Err(e) => {
            return Err(error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "mcp_env_build_failed",
                &format!("MCP env build failed: {}", e),
            ));
        }
    };

    let spec = crate::mcp::McpServerSpec {
        integration_id: integration_id.to_string(),
        command,
        args,
        env,
    };

    // Best-effort emit of IntegrationUpdated regardless of register outcome —
    // the visualizer learns the status changed and refetches.
    let emit_updated = || {
        events::emit(
            &state.events,
            SystemEvent::IntegrationUpdated {
                id: integration_id.to_string(),
                agent_id: agent_id.to_string(),
                kind: "mcp".to_string(),
                fields_changed: vec!["status".to_string()],
                by: crate::events::IntegrationActor::User(user.id.clone()),
            },
        );
    };

    match state.mcp.register(spec).await {
        Ok(_tools) => {
            emit_updated();
            Ok(())
        }
        Err(e) => {
            // Status row already says `error` (set inside supervisor.register).
            // We don't 500 the HTTP response — the user's credential was
            // accepted; the failure is between Saturn and the MCP server.
            // Surface in tracing; the agent will see the integration's
            // status next turn.
            tracing::warn!(
                integration_id,
                error = %e,
                "mcp register failed after last credential collected; status=error"
            );
            emit_updated();
            Ok(())
        }
    }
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

    // Persist the response on the callback row so future
    // GET /agents/{id}/asked-questions can backfill SSE-missed answers.
    // Mirrors the agent-asker + system-asker paths in send_message::exec.
    if let Err(e) = db::set_callback_response_payload(&state.pool, callback_id, &body.payload).await
    {
        return db_error(e);
    }
    // Fulfill the callback
    if let Err(e) = db::fulfill_callback(&state.pool, callback_id).await {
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

    // When the callback was created by `create_http_integration` for
    // credential collection, encrypt + persist the user's answer against
    // the integration row before we frame the agent-facing message (which
    // redacts the plaintext below). The integration's `credential_id` FK
    // and its embedded `credential_status` flip atomically inside
    // `set_integration_credential`.
    if callback.purpose.as_deref() == Some(CredentialPurpose::Integration.as_str()) {
        let (integration_id, _env_var, credential) = match persist_credential_from_callback(
            state,
            user,
            &callback,
            &body.payload,
            "integration",
        )
        .await
        {
            Ok(t) => t,
            Err(resp) => return resp,
        };
        // HTTP-only: flip the integration's credential FK + embedded
        // `credential_status` atomically. MCP/watcher don't have this column;
        // their status is derived (supervisor-driven for MCP, per-poll for
        // watcher) so this step lives in the arm tail rather than the helper.
        if let Err(e) =
            db::set_integration_credential(&state.pool, &integration_id, &credential.id).await
        {
            return db_error(e);
        }
        // Visualizer reactivity: emit IntegrationUpdated so the credential
        // status flip is observable without a refetch.
        events::emit(
            &state.events,
            SystemEvent::IntegrationUpdated {
                id: integration_id,
                agent_id: agent_id.to_string(),
                kind: "http".to_string(),
                fields_changed: vec!["credential_status".to_string()],
                by: crate::events::IntegrationActor::User(user.id.clone()),
            },
        );
    }

    // MCP credential collection. Each `mcp_credential` callback's
    // `purpose_ref` is the integration_id; the question text encodes the env
    // var name (set in `create_mcp_integration`). Per-integration there are
    // N callbacks, one per env var. We encrypt + store this one's answer,
    // then count remaining pending callbacks for the same integration. When
    // the count hits zero (this is the last) we decrypt every stored
    // credential, build the env, and call `supervisor.register()`. The
    // supervisor's status mirroring (`connecting` → `connected` | `error`)
    // takes care of the integration row.
    //
    // The env var name is recovered from the question text (`...environment
    // variable \`<name>\`...`). This is fragile-feeling but the question
    // text is itself written by `create_mcp_integration`, so the format is
    // controlled. Future hardening: store the env var name in
    // `callbacks.purpose_ref_aux` or extend the schema. For now,
    // `extract_mcp_env_var_name` parses the marker.
    if callback.purpose.as_deref() == Some(CredentialPurpose::Mcp.as_str()) {
        let (integration_id_owned, _env_var, credential) =
            match persist_credential_from_callback(state, user, &callback, &body.payload, "mcp")
                .await
            {
                Ok(t) => t,
                Err(resp) => return resp,
            };
        let integration_id = integration_id_owned.as_str();

        // Catalog-install case: a companion HTTP integration may reference
        // this credential by `credential_lookup_name` and still carry
        // `credential_status: "missing"`. Flip it now that the credential
        // exists so the visualizer's "credential missing" badge clears.
        upgrade_companion_http_integrations(state, agent_id, user, &credential.name).await;

        // Count remaining pending mcp_credential callbacks for this
        // integration. Zero = this was the last credential; trigger register.
        let remaining =
            match db::count_pending_mcp_credential_callbacks(&state.pool, integration_id).await {
                Ok(n) => n,
                Err(e) => return db_error(e),
            };

        if remaining == 0 {
            // Last credential collected. Build the env, register against
            // the supervisor. Status mirroring (connecting/connected/error)
            // is handled inside `supervisor.register()`.
            // Note: `register_mcp_after_last_credential` emits its own
            // IntegrationUpdated, so we deliberately skip a duplicate emit
            // in this branch.
            match register_mcp_after_last_credential(state, user, agent_id, integration_id).await {
                Ok(()) => {}
                Err(register_err_resp) => return register_err_resp,
            }
            // Catalog hook: any watcher with credential_refs pointing
            // at this MCP integration's credentials may have been
            // waiting on this exact credential to land. Scan + seed
            // every dependent watcher whose refs all now resolve.
            // Watchers without all their refs ready stay parked.
            match crate::watcher::watchers_dependent_on_mcp(&state.pool, integration_id).await {
                Ok(deps) => {
                    for w_id in deps {
                        if let Err(e) =
                            crate::watcher::seed_if_credentials_ready(&state.pool, &w_id).await
                        {
                            tracing::warn!(
                                watcher_id = %w_id,
                                error = %e,
                                "post-mcp-credential watcher seed failed"
                            );
                        }
                    }
                }
                Err(e) => tracing::warn!(error = %e, "watchers_dependent_on_mcp lookup failed"),
            }
        } else {
            // Not the last — emit IntegrationUpdated so the visualizer can
            // tick down the pending count without a refetch.
            events::emit(
                &state.events,
                SystemEvent::IntegrationUpdated {
                    id: integration_id.to_string(),
                    agent_id: agent_id.to_string(),
                    kind: "mcp".to_string(),
                    fields_changed: vec!["credential_status".to_string()],
                    by: crate::events::IntegrationActor::User(user.id.clone()),
                },
            );
        }
    }

    // Watcher credential collection. Same pattern as the MCP branch
    // above — encrypt the answer, store under the deterministic
    // `watcher:<integration_id>:<env_var>` key, append to the watcher's
    // `credential_refs`, count remaining pending watcher_credential
    // callbacks. Last answer seeds the watcher's `next_fire_at = now()`
    // so the runtime starts polling. Skipping the seed for non-last
    // callbacks keeps the runtime out of a half-credentialed state.
    if callback.purpose.as_deref() == Some(CredentialPurpose::Watcher.as_str()) {
        let (integration_id_owned, env_var, credential) = match persist_credential_from_callback(
            state,
            user,
            &callback,
            &body.payload,
            "watcher",
        )
        .await
        {
            Ok(t) => t,
            Err(resp) => return resp,
        };
        let integration_id = integration_id_owned.as_str();

        // Catalog-install case (e.g. telegram): the companion HTTP integration
        // was set up with `credential_lookup_name = "watcher:<id>:<var>"` and
        // `credential_status: "missing"`. Flip it to "set" now.
        upgrade_companion_http_integrations(state, agent_id, user, &credential.name).await;
        // Helper guarantees Some(env_var) for non-"integration" prefixes.
        let env_var_name = env_var.as_deref().unwrap_or("");
        let cred_name = credential.name.as_str();

        // Append the new credential to the watcher's `credential_refs`
        // so `run_watcher_poll` knows to decrypt and inject it. Single
        // SQL UPDATE via json_set(json_array_append) so the partial
        // update is atomic. Carry the stable id so resolution and refcount
        // follow the credential by id, not by its integration-id-embedding
        // name (the name stays as the fallback).
        let new_ref = serde_json::json!({
            "name": env_var_name,
            "source_credential_id": credential.id,
            "source_credential_name": cred_name,
        });
        if let Err(e) = sqlx::query(
            "UPDATE integrations \
             SET config = json_set(config, '$.credential_refs', \
                 json_insert(COALESCE(json_extract(config, '$.credential_refs'), json('[]')), \
                             '$[#]', json(?))), \
                 updated_at = ? \
             WHERE id = ?",
        )
        .bind(new_ref.to_string())
        .bind(chrono::Utc::now().timestamp())
        .bind(integration_id)
        .execute(&state.pool)
        .await
        {
            return db_error(e);
        }

        let remaining =
            match db::count_pending_watcher_credential_callbacks(&state.pool, integration_id).await
            {
                Ok(n) => n,
                Err(e) => return db_error(e),
            };

        if remaining == 0 {
            // Last own-credential collected — but don't blindly seed.
            // The watcher may also have reuse-from-MCP refs pointing at
            // credentials still in collection. `seed_if_credentials_ready`
            // checks every credential_ref before seeding so a watcher
            // that depends on BOTH to_collect (now done) AND
            // reuse-from-pending-MCP doesn't fire-and-fail prematurely.
            if let Err(e) =
                crate::watcher::seed_if_credentials_ready(&state.pool, integration_id).await
            {
                return db_error(e);
            }
        }

        events::emit(
            &state.events,
            SystemEvent::IntegrationUpdated {
                id: integration_id.to_string(),
                agent_id: agent_id.to_string(),
                kind: "watcher".to_string(),
                fields_changed: vec!["credential_status".to_string()],
                by: crate::events::IntegrationActor::User(user.id.clone()),
            },
        );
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
