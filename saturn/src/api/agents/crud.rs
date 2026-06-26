use super::validate::{invalid_reasoning_effort_error, unknown_model_error};
use super::ListAgentsQuery;
use crate::api::{db_error, error_response, require_live_agent, AppState};
use crate::db::{self, AgentStatus};
use crate::events::{self, SystemEvent};
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use genai::chat::ChatMessage;

#[derive(serde::Deserialize)]
pub(super) struct CreateAgentRequest {
    title: String,
    role: Option<String>,
    idle_timeout_secs: Option<i64>,
    system_prompt: Option<String>,
    model: Option<String>,
    reasoning_effort: Option<String>,
}

#[derive(serde::Deserialize)]
pub(super) struct UpdateAgentRequest {
    title: Option<String>,
    role: Option<String>,
    idle_timeout_secs: Option<i64>,
    system_prompt: Option<String>,
    model: Option<String>,
    reasoning_effort: Option<String>,
}

pub(super) async fn create_agent_handler(
    State(state): State<AppState>,
    Json(body): Json<CreateAgentRequest>,
) -> Response {
    // Default to immortal (0) if not specified
    let idle_timeout_secs = Some(body.idle_timeout_secs.unwrap_or(0));

    // Validate title shape (length, control chars) + namespace availability
    // (no active non-fork agent collision, no user-display-name collision).
    if let Err(msg) = db::validate_agent_title(&body.title) {
        return error_response(StatusCode::BAD_REQUEST, "invalid_title", &msg);
    }
    if let Err(msg) = db::check_agent_name_available(&state.pool, &body.title).await {
        return error_response(StatusCode::CONFLICT, "name_collision", &msg);
    }

    if state.config.limits.enabled {
        match db::check_persistent_agent_cap(&state.pool, state.config.limits.max_persistent_agents)
            .await
        {
            Ok(()) => {}
            Err(db::AgentCapError::Database(e)) => return db_error(e),
            Err(e @ db::AgentCapError::Reached { .. }) => {
                return error_response(
                    StatusCode::TOO_MANY_REQUESTS,
                    "agent_cap_reached",
                    &e.to_string(),
                );
            }
        }
    }

    // The `model` field accepts the same value space as the tier endpoints:
    // built-in aliases (haiku/sonnet/opus/kimi), namespaced genai strings
    // (`adapter::model`), or operator `[models.*]` aliases. Stored verbatim;
    // the dispatcher applies `Config::resolve_model` at turn time so operator
    // edits to `[models.*]` flow through to existing agents.
    if let Some(m) = body.model.as_deref() {
        if !state.config.is_valid_model_value(m) {
            return unknown_model_error(m);
        }
    }

    if let Some(e) = body.reasoning_effort.as_deref() {
        if !crate::config::is_valid_reasoning_effort(e) {
            return invalid_reasoning_effort_error();
        }
    }

    let agent = match db::create_agent(
        &state.pool,
        &body.title,
        body.role.as_deref(),
        None,
        idle_timeout_secs,
        body.system_prompt.as_deref(),
        body.model.as_deref(),
        body.reasoning_effort.as_deref(),
        false,
    )
    .await
    {
        Ok(a) => a,
        Err(e) => return db_error(e),
    };

    // Create per-agent workspace directory if workspace isolation is enabled.
    // chown to the configured bash.user so the agent user can git worktree /
    // npm install / etc. in their own workspace without needing sudo.
    if state.config.workspace.enabled {
        let agent_dir = std::path::PathBuf::from(&state.config.workspace.root)
            .join("agents")
            .join(&agent.id);
        if let Err(e) = crate::workspace::ensure_agent_owned_dir(
            &agent_dir,
            state.config.tools.bash.user.as_deref(),
        ) {
            tracing::warn!("Failed to create workspace for agent {}: {}", agent.id, e);
        }
    }

    events::emit(
        &state.events,
        SystemEvent::AgentSpawned {
            id: agent.id.clone(),
            parent_id: None,
            title: agent.title.clone(),
            role: agent.role.clone(),
            ephemeral_parent_id: None,
        },
    );

    (StatusCode::CREATED, Json(agent)).into_response()
}

pub(super) async fn update_agent_handler(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<UpdateAgentRequest>,
) -> Response {
    let agent = match require_live_agent(&state.pool, &id, "Cannot update a terminated agent").await
    {
        Ok(a) => a,
        Err(resp) => return resp,
    };

    let old_title = agent.title.clone();
    let title_changing = body
        .title
        .as_ref()
        .map(|t| t != &old_title)
        .unwrap_or(false);

    // A per-agent system-prompt edit affects only this agent. `None` means the
    // field was omitted (no change); `Some` that differs from the stored value
    // is a real change. The agent's stored prompt is `Option`, so normalize both
    // sides to `&str` (absent == empty) before comparing.
    let system_prompt_changing = body
        .system_prompt
        .as_deref()
        .map(|new| new != agent.system_prompt.as_deref().unwrap_or(""))
        .unwrap_or(false);

    // Rename validation: shape + namespace availability. Only fires when the
    // title is actually changing — a no-op PUT with the same title shouldn't
    // collide with itself.
    if title_changing {
        let new_title = body.title.as_deref().unwrap();
        if let Err(msg) = db::validate_agent_title(new_title) {
            return error_response(StatusCode::BAD_REQUEST, "invalid_title", &msg);
        }
        if let Err(msg) = db::check_agent_name_available(&state.pool, new_title).await {
            return error_response(StatusCode::CONFLICT, "name_collision", &msg);
        }
    }

    // Model validation mirrors `create_agent_handler`'s — typos rejected
    // synchronously so the user doesn't watch the agent flip to errored on
    // its next dispatch.
    if let Some(m) = body.model.as_deref() {
        if !state.config.is_valid_model_value(m) {
            return unknown_model_error(m);
        }
    }

    if let Some(e) = body.reasoning_effort.as_deref() {
        if !crate::config::is_valid_reasoning_effort(e) {
            return invalid_reasoning_effort_error();
        }
    }

    let fields = db::UpdateAgentFields {
        title: body.title,
        role: body.role,
        idle_timeout_secs: body.idle_timeout_secs,
        system_prompt: body.system_prompt,
        model: body.model,
        reasoning_effort: body.reasoning_effort,
    };

    match db::update_agent(&state.pool, &id, &fields).await {
        Ok(Some(updated)) => {
            // If the agent was renamed, inject a system notice into history so the
            // LLM's attention is anchored to the new name on its next turn.
            if title_changing {
                let notice = format!(
                    "[SYSTEM NOTICE] Your name has been changed from \"{}\" to \"{}\". Use the new name going forward.",
                    old_title, updated.title,
                );
                let msg = ChatMessage::user(notice);
                if let Err(e) =
                    db::append_history_message(&state.pool, &updated.id, &msg, None, Some("system"))
                        .await
                {
                    tracing::warn!(agent_id = %updated.id, error = %e, "Failed to append rename notice to history");
                }
                let mut entry = serde_json::to_value(&msg).unwrap_or_default();
                if let Some(obj) = entry.as_object_mut() {
                    obj.insert(
                        "created_at".to_string(),
                        serde_json::json!(chrono::Utc::now().timestamp()),
                    );
                    obj.insert("from".to_string(), serde_json::json!("system"));
                }
                events::emit(
                    &state.events,
                    SystemEvent::AgentHistoryUpdated {
                        agent_id: updated.id.clone(),
                        entry,
                    },
                );
            }
            // A per-agent system-prompt change appends a passive history notice to
            // only the edited agent so it re-reads its prompt on its next turn —
            // no inbox message, so no dispatch is triggered. Skip ephemeral forks
            // (one-shot, inherited prompt) for parity with the global fan-out.
            if system_prompt_changing && updated.ephemeral_parent_id.is_none() {
                crate::api::settings::post_system_prompt_changed_notice(&state, &updated.id).await;
            }
            Json(updated).into_response()
        }
        Ok(None) => error_response(StatusCode::NOT_FOUND, "not_found", "Agent not found"),
        Err(e) => db_error(e),
    }
}

pub(super) async fn list_agents(
    State(state): State<AppState>,
    Query(query): Query<ListAgentsQuery>,
) -> Response {
    let status_filter = query
        .status
        .as_deref()
        .and_then(|s| s.parse::<AgentStatus>().ok());
    // If a specific status was requested but didn't parse, return 400
    if query.status.is_some() && status_filter.is_none() {
        return error_response(
            StatusCode::BAD_REQUEST,
            "invalid_status",
            "Invalid status filter. Use: idle, executing, terminated",
        );
    }

    let include_terminated = status_filter.is_some() || query.include_terminated;

    match db::list_agents(&state.pool, status_filter, include_terminated).await {
        Ok(agents) => Json(agents).into_response(),
        Err(e) => db_error(e),
    }
}

pub(super) async fn get_agent(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    match db::get_agent(&state.pool, &id).await {
        Ok(Some(agent)) => Json(agent).into_response(),
        Ok(None) => error_response(StatusCode::NOT_FOUND, "not_found", "Agent not found"),
        Err(e) => db_error(e),
    }
}

pub(super) async fn stop_agent_handler(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Response {
    match crate::lifecycle::stop_agent(
        &state.pool,
        &state.events,
        &state.config.workspace,
        &state.interrupt_map,
        &id,
    )
    .await
    {
        Ok(outcome) => Json(serde_json::json!({
            "stopped": true,
            "was_executing": outcome.was_executing,
            "obligations_failed": outcome.obligations_failed,
        }))
        .into_response(),
        Err(crate::lifecycle::StopError::NotFound) => {
            error_response(StatusCode::NOT_FOUND, "not_found", "Agent not found")
        }
        Err(crate::lifecycle::StopError::AlreadyTerminated) => error_response(
            StatusCode::CONFLICT,
            "already_terminated",
            "Agent is terminated and cannot be stopped",
        ),
        Err(crate::lifecycle::StopError::Db(e)) => db_error(e),
    }
}

/// Canvas-wide STOP ALL — fans `stop_agent` across every non-terminated agent.
/// Stops are best-effort per agent; a single per-agent error is logged and the
/// loop continues. Emits one `AgentsStoppedAll` event with the final count, in
/// addition to the per-agent `AgentStopped` events the underlying primitive
/// already emits.
pub(super) async fn stop_all_handler(State(state): State<AppState>) -> Response {
    let agents = match db::list_agents(&state.pool, None, false).await {
        Ok(a) => a,
        Err(e) => return db_error(e),
    };

    let mut stopped = 0usize;
    let mut obligations_failed_total = 0usize;
    for agent in &agents {
        match crate::lifecycle::stop_agent(
            &state.pool,
            &state.events,
            &state.config.workspace,
            &state.interrupt_map,
            &agent.id,
        )
        .await
        {
            Ok(outcome) => {
                stopped += 1;
                obligations_failed_total += outcome.obligations_failed;
            }
            Err(crate::lifecycle::StopError::AlreadyTerminated) => {
                // Race: agent terminated between list and stop. Treat as skip.
            }
            Err(e) => {
                tracing::warn!(agent_id = %agent.id, error = %e, "stop_all: per-agent stop failed");
            }
        }
    }

    events::emit(&state.events, SystemEvent::AgentsStoppedAll { stopped });

    Json(serde_json::json!({
        "stopped": stopped,
        "obligations_failed_total": obligations_failed_total,
    }))
    .into_response()
}

/// Canvas-wide drain — fans out across every non-terminated agent. Two-pass
/// ordering:
///
///   Pass 1: for each agent, `fail_outgoing_asks_and_emit` + `fail_user_callbacks_and_emit`.
///           These fail callback rows + (for outgoing asks) write
///           `callback_failed` cascade messages into responder inboxes as a
///           DB-op side-effect.
///   Pass 2: for each agent, `clear_inbox_inner` drains all unprocessed
///           messages — sweeps up Pass 1's cascade byproducts AND any
///           pre-existing queued work. The cascade-dedup guard in
///           `apply_inbox_message_cascade` ensures Pass 2 doesn't double-emit
///           events for callbacks Pass 1 already failed.
///
/// Pairs with `POST /dispatcher/pause` for the panic-button composition:
/// pause first so the dispatcher can't pick up agents between passes.
pub(super) async fn clear_all_handler(State(state): State<AppState>) -> Response {
    let agents = match db::list_agents(&state.pool, None, false).await {
        Ok(a) => a,
        Err(e) => return db_error(e),
    };

    let mut outbound_callbacks_failed: usize = 0;
    let mut awaiting_user_callbacks_failed: usize = 0;

    // Pass 1: cascade-fail every agent's outbound obligations.
    for agent in &agents {
        match crate::lifecycle::fail_outgoing_asks_and_emit(
            &state.pool,
            &state.events,
            &state.config.workspace,
            &state.interrupt_map,
            &agent.id,
        )
        .await
        {
            Ok(n) => outbound_callbacks_failed += n,
            Err(e) => tracing::warn!(
                agent_id = %agent.id,
                error = %e,
                "clear_all: fail_outgoing_asks_and_emit failed"
            ),
        }
        awaiting_user_callbacks_failed +=
            crate::lifecycle::fail_user_callbacks_and_emit(&state.pool, &state.events, &agent.id)
                .await;
    }

    // Pass 2: drain every inbox. Catches Pass 1's cascade byproducts +
    // any pre-existing queued work.
    let mut messages_deleted_total: u64 = 0;
    let mut inbound_callbacks_failed: u64 = 0;
    let mut auto_terminated_forks: u64 = 0;
    for agent in &agents {
        match crate::api::messages::clear_inbox_inner(&state, &agent.id).await {
            Ok(outcome) => {
                messages_deleted_total += outcome.deleted;
                inbound_callbacks_failed += outcome.callbacks_failed;
                auto_terminated_forks += outcome.auto_terminated_forks;
            }
            Err(e) => tracing::warn!(
                agent_id = %agent.id,
                error = %e,
                "clear_all: clear_inbox_inner failed"
            ),
        }
    }

    events::emit(
        &state.events,
        SystemEvent::AgentsInboxesCleared {
            agents_cleared: agents.len(),
            messages_deleted_total,
            outbound_callbacks_failed,
            awaiting_user_callbacks_failed,
            inbound_callbacks_failed,
            auto_terminated_forks,
        },
    );

    Json(serde_json::json!({
        "agents_cleared": agents.len(),
        "messages_deleted_total": messages_deleted_total,
        "outbound_callbacks_failed": outbound_callbacks_failed,
        "awaiting_user_callbacks_failed": awaiting_user_callbacks_failed,
        "inbound_callbacks_failed": inbound_callbacks_failed,
        "auto_terminated_forks": auto_terminated_forks,
    }))
    .into_response()
}

/// Clear an agent's `Errored` state so the dispatcher can pick it up again on
/// the next tick. The original un-processed message stays queued (the executor
/// errored before `mark_message_processed`), so the agent re-dispatches with
/// the same context — operator decides whether to retry the same prompt or
/// delete the message first via `DELETE /agents/:id/inbox/:msg_id`.
pub(super) async fn retry_agent_handler(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Response {
    let agent = match db::get_agent(&state.pool, &id).await {
        Ok(Some(a)) => a,
        Ok(None) => return error_response(StatusCode::NOT_FOUND, "not_found", "Agent not found"),
        Err(e) => return db_error(e),
    };

    if agent.status != AgentStatus::Errored {
        return error_response(
            StatusCode::CONFLICT,
            "not_errored",
            "Agent is not in the errored state; retry only applies to errored agents",
        );
    }

    match db::clear_agent_error(&state.pool, &id).await {
        Ok(true) => {
            events::emit(
                &state.events,
                SystemEvent::AgentStatusChanged {
                    id: id.clone(),
                    status: "idle".to_string(),
                },
            );
            Json(serde_json::json!({ "retried": true })).into_response()
        }
        Ok(false) => error_response(
            StatusCode::CONFLICT,
            "not_errored",
            "Agent left the errored state before retry could clear it",
        ),
        Err(e) => db_error(e),
    }
}

/// Bring a terminated persistent agent back to `idle`. Keeps the agent's id +
/// full history, but wakes it clean: any messages still queued when it died are
/// drained so it doesn't immediately re-dispatch on a stale backlog — it idles
/// until fresh input arrives. The workspace was deleted on termination, so a
/// fresh empty one is recreated — file state does not survive a restore.
///
/// Guards: missing → 404; ephemeral fork → 409 (forks answer one question and
/// die, by contract); not terminated → 409; name now taken by a live agent →
/// 409 name_collision; persistent-agent cap reached → 429.
pub(super) async fn restore_agent_handler(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Response {
    let agent = match db::get_agent(&state.pool, &id).await {
        Ok(Some(a)) => a,
        Ok(None) => return error_response(StatusCode::NOT_FOUND, "not_found", "Agent not found"),
        Err(e) => return db_error(e),
    };

    // Ephemeral forks are never revivable — they exist to answer one question
    // and die. `is_revivable` encodes that shape contract.
    match db::is_revivable(&state.pool, &id).await {
        Ok(true) => {}
        Ok(false) => {
            return error_response(
                StatusCode::CONFLICT,
                "not_revivable",
                "Agent cannot be restored (ephemeral forks are not revivable)",
            )
        }
        Err(e) => return db_error(e),
    }

    if agent.status != AgentStatus::Terminated {
        return error_response(
            StatusCode::CONFLICT,
            "not_terminated",
            "Agent is not terminated; restore only applies to terminated agents",
        );
    }

    // The partial unique index on active agent titles would reject the
    // status flip if a live agent now holds this name. Check first for a clean
    // 409 the visualizer can surface inline (mirrors create/rename).
    if let Err(msg) = db::check_agent_name_available(&state.pool, &agent.title).await {
        return error_response(StatusCode::CONFLICT, "name_collision", &msg);
    }

    // Restoring re-admits a persistent agent, so it counts against the cap just
    // like a fresh spawn.
    if state.config.limits.enabled {
        match db::check_persistent_agent_cap(&state.pool, state.config.limits.max_persistent_agents)
            .await
        {
            Ok(()) => {}
            Err(db::AgentCapError::Database(e)) => return db_error(e),
            Err(e @ db::AgentCapError::Reached { .. }) => {
                return error_response(
                    StatusCode::TOO_MANY_REQUESTS,
                    "agent_cap_reached",
                    &e.to_string(),
                );
            }
        }
    }

    // Drain whatever was queued when the agent died, BEFORE flipping it to
    // idle — otherwise the dispatcher would re-pick it up on a stale backlog
    // (old standard messages + `callback_failed` cascade notices) the moment it
    // goes idle. A restored agent wakes clean, waiting for fresh input. Clearing
    // while still terminated closes the dispatch race. The per-message cascade
    // is idempotent (terminate already failed this agent's obligations).
    if let Err(e) = crate::api::messages::clear_inbox_inner(&state, &id).await {
        return db_error(e);
    }

    match db::restore_agent(&state.pool, &id).await {
        Ok(true) => {}
        Ok(false) => {
            return error_response(
                StatusCode::CONFLICT,
                "not_terminated",
                "Agent left the terminated state before restore could complete",
            )
        }
        Err(e) => return db_error(e),
    }

    // Workspace was recursively removed on termination; give the restored agent
    // a fresh empty one so its file tools work on the next dispatch.
    if state.config.workspace.enabled {
        let agent_dir = std::path::PathBuf::from(&state.config.workspace.root)
            .join("agents")
            .join(&agent.id);
        if let Err(e) = crate::workspace::ensure_agent_owned_dir(
            &agent_dir,
            state.config.tools.bash.user.as_deref(),
        ) {
            tracing::warn!(
                "Failed to recreate workspace for restored agent {}: {}",
                agent.id,
                e
            );
        }
    }

    events::emit(
        &state.events,
        SystemEvent::AgentRestored {
            id: agent.id.clone(),
            title: agent.title.clone(),
            role: agent.role.clone(),
        },
    );
    // Mirror `retry`/`terminate`, which both pair their lifecycle event with an
    // `AgentStatusChanged` — so a consumer tracking liveness purely via
    // `status_changed` sees the terminated→idle flip. Emitted after
    // `AgentRestored` so a client adding the node from that event has it present
    // before the status update lands.
    events::emit(
        &state.events,
        SystemEvent::AgentStatusChanged {
            id: agent.id.clone(),
            status: AgentStatus::Idle.as_str().to_string(),
        },
    );

    Json(serde_json::json!({ "restored": true })).into_response()
}

#[derive(serde::Deserialize)]
pub(super) struct ContinueConversationRequest {
    /// Optional explicit name for the new agent. Omitted → auto-derived from
    /// the source agent's title (`"<title> (continued)"`, uniquified).
    #[serde(default)]
    title: Option<String>,
}

/// Build a `"<base><suffix>"` title that fits within `MAX_AGENT_TITLE_LEN`,
/// truncating `base` on a char boundary so a multibyte title can't be sliced
/// mid-codepoint.
fn continued_title(base: &str, suffix: &str) -> String {
    let budget = db::MAX_AGENT_TITLE_LEN.saturating_sub(suffix.len());
    let mut b = base;
    if b.len() > budget {
        let mut end = budget;
        while end > 0 && !b.is_char_boundary(end) {
            end -= 1;
        }
        b = &b[..end];
    }
    format!("{}{}", b.trim_end(), suffix)
}

/// `POST /agents/{fork_id}/continue` — fork an ephemeral ask into a brand-new
/// persistent agent that inherits the ask's full conversation (source history
/// up to the ask snapshot + the question and answer). The new agent is
/// independent: its own id, its own owned history, a fresh empty workspace, and
/// no auto-terminate. Lets the user keep a one-off ask going as a real agent.
///
/// Works on a terminated fork too (forks auto-terminate after answering — the
/// soft-deleted row keeps its snapshot + history). Guards: missing fork → 404;
/// target isn't an ephemeral ask → 400; name collision on an explicit title →
/// 409; persistent-agent cap reached → 429.
pub(super) async fn continue_conversation_handler(
    State(state): State<AppState>,
    Path(fork_id): Path<String>,
    Json(body): Json<ContinueConversationRequest>,
) -> Response {
    let fork = match db::get_agent(&state.pool, &fork_id).await {
        Ok(Some(a)) => a,
        Ok(None) => return error_response(StatusCode::NOT_FOUND, "not_found", "Ask not found"),
        Err(e) => return db_error(e),
    };

    // Only an ephemeral fork carries the snapshot to materialize from. A
    // persistent agent has no ask to continue — the chat tab already continues
    // it in place.
    if fork.ephemeral_parent_id.is_none() {
        return error_response(
            StatusCode::BAD_REQUEST,
            "not_a_fork",
            "Only an ephemeral ask can be continued into a new agent",
        );
    }

    // Resolve a unique title: caller-provided (validated) or auto-derived from
    // the source title with a `(continued [N])` suffix.
    let title = match body.title {
        Some(t) => {
            if let Err(msg) = db::validate_agent_title(&t) {
                return error_response(StatusCode::BAD_REQUEST, "invalid_title", &msg);
            }
            if let Err(msg) = db::check_agent_name_available(&state.pool, &t).await {
                return error_response(StatusCode::CONFLICT, "name_collision", &msg);
            }
            t
        }
        None => {
            let mut chosen: Option<String> = None;
            for n in 1..=99u32 {
                let suffix = if n == 1 {
                    " (continued)".to_string()
                } else {
                    format!(" (continued {n})")
                };
                let candidate = continued_title(&fork.title, &suffix);
                // Auto-derived names still go through shape validation — a
                // degenerate source title (e.g. one that trims to empty under
                // the suffix budget) must never persist an invalid title.
                if db::validate_agent_title(&candidate).is_err() {
                    continue;
                }
                // Distinguish "taken" (try next) from a real DB error (bail) —
                // `is_ok()` on the `Result<(), String>` variant would mask a
                // 500 as a 409 after looping.
                match db::is_agent_name_available(&state.pool, &candidate).await {
                    Ok(true) => {
                        chosen = Some(candidate);
                        break;
                    }
                    Ok(false) => continue,
                    Err(e) => return db_error(e),
                }
            }
            match chosen {
                Some(t) => t,
                // 99 continuations of one source already taken — absurd in
                // practice. Surface a clean conflict rather than looping wider.
                None => {
                    return error_response(
                        StatusCode::CONFLICT,
                        "name_collision",
                        "Could not derive a free name; pass an explicit title",
                    )
                }
            }
        }
    };

    // A continuation is a fresh persistent agent, so it counts against the cap.
    if state.config.limits.enabled {
        match db::check_persistent_agent_cap(&state.pool, state.config.limits.max_persistent_agents)
            .await
        {
            Ok(()) => {}
            Err(db::AgentCapError::Database(e)) => return db_error(e),
            Err(e @ db::AgentCapError::Reached { .. }) => {
                return error_response(
                    StatusCode::TOO_MANY_REQUESTS,
                    "agent_cap_reached",
                    &e.to_string(),
                );
            }
        }
    }

    let agent = match db::materialize_persistent_fork(&state.pool, &fork, &title).await {
        Ok(a) => a,
        Err(e) => return db_error(e),
    };

    // Fresh empty workspace, same as a normal spawn / restore — inherited
    // history may reference the source's files, which the new agent won't have.
    if state.config.workspace.enabled {
        let agent_dir = std::path::PathBuf::from(&state.config.workspace.root)
            .join("agents")
            .join(&agent.id);
        if let Err(e) = crate::workspace::ensure_agent_owned_dir(
            &agent_dir,
            state.config.tools.bash.user.as_deref(),
        ) {
            tracing::warn!(
                "Failed to create workspace for continued agent {}: {}",
                agent.id,
                e
            );
        }
    }

    events::emit(
        &state.events,
        SystemEvent::AgentSpawned {
            id: agent.id.clone(),
            parent_id: agent.parent_id.clone(),
            title: agent.title.clone(),
            role: agent.role.clone(),
            ephemeral_parent_id: None,
        },
    );

    (StatusCode::CREATED, Json(agent)).into_response()
}

pub(super) async fn terminate_agent(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Response {
    match db::get_agent(&state.pool, &id).await {
        Ok(Some(_)) => {}
        Ok(None) => return error_response(StatusCode::NOT_FOUND, "not_found", "Agent not found"),
        Err(e) => return db_error(e),
    };

    let outcome = match crate::lifecycle::terminate(
        &state.pool,
        &state.events,
        &state.config.workspace,
        &state.interrupt_map,
        &id,
        "forced",
    )
    .await
    {
        Ok(o) => o,
        Err(e) => return db_error(e),
    };

    if !outcome.transitioned {
        return error_response(
            StatusCode::CONFLICT,
            "already_terminated",
            "Agent is already terminated",
        );
    }

    Json(serde_json::json!({
        "terminated": true,
        "obligations_failed": outcome.obligations_failed,
    }))
    .into_response()
}
