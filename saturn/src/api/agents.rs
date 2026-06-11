use super::auth::CurrentUser;
use super::{db_error, error_response, require_live_agent, AppState};
use crate::db::{self, AgentStatus, MessageSender, MessageType};
use crate::events::{self, SystemEvent};
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::Json;
use genai::chat::{ChatMessage, ChatRole, MessageContent};

#[derive(serde::Deserialize)]
pub struct ListAgentsQuery {
    status: Option<String>,
    #[serde(default)]
    include_terminated: bool,
}

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route("/agents", get(list_agents).post(create_agent_handler))
        .route("/agents/{id}", get(get_agent).put(update_agent_handler))
        .route("/agents/{id}/terminate", post(terminate_agent))
        .route("/agents/{id}/stop", post(stop_agent_handler))
        .route("/agents/stop-all", post(stop_all_handler))
        .route("/agents/clear-all", post(clear_all_handler))
        .route("/agents/{id}/retry", post(retry_agent_handler))
        .route("/agents/{id}/ask", post(ask_agent_as_user))
        .route("/agents/{id}/use_skill", post(use_skill_as_user))
}

/// Fork-specific guidance injected into the fork's history at creation time.
/// Kept in sync with `ask_agent`'s FORK_GUIDANCE — the user-asker path
/// produces an identical fork shape so the LLM sees the same context
/// regardless of who asked. See `(private notes)`.
const USER_ASK_FORK_GUIDANCE: &str = "You are an ephemeral fork answering one question via callback. Answer directly from what you know. You will terminate after responding; any agents you spawn cascade-terminate with you. Only spawn or ask helpers if you genuinely can't answer alone.";

#[derive(serde::Deserialize)]
struct AskAgentRequest {
    question: String,
    #[serde(default)]
    options: Vec<String>,
    expected_wait_secs: Option<u64>,
}

#[derive(serde::Serialize)]
struct AskAgentResponse {
    fork_id: String,
    callback_id: String,
}

/// `POST /agents/{id}/ask` — user-asks-agent endpoint. Mirrors the
/// `ask_agent` tool's `exec` but constructs the callback with
/// `MessageSender::User(...)` so the callback chain is rooted at the user.
async fn ask_agent_as_user(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    Path(target_id): Path<String>,
    Json(body): Json<AskAgentRequest>,
) -> Response {
    // Validate target: must exist, not be terminated, and not itself be a
    // fork (forks are answer-only; rejecting ephemeral targets at the
    // boundary mirrors the agent-side `ask_agent` tool).
    let target = match db::get_agent(&state.pool, &target_id).await {
        Ok(Some(t)) => t,
        Ok(None) => {
            return error_response(
                StatusCode::NOT_FOUND,
                "target_not_found",
                &format!("Target agent '{}' not found", target_id),
            );
        }
        Err(e) => return db_error(e),
    };
    if target.status == AgentStatus::Terminated {
        return error_response(
            StatusCode::BAD_REQUEST,
            "target_terminated",
            "Target agent is terminated and cannot be asked",
        );
    }
    if target.ephemeral_parent_id.is_some() {
        return error_response(
            StatusCode::BAD_REQUEST,
            "target_is_ephemeral_fork",
            "Cannot ask an ephemeral fork — forks are answer-only. Ask the persistent target instead.",
        );
    }

    // Snapshot just before the target's in-flight turn so a fork created while
    // the target is mid-reply starts from its last settled turn, not the
    // half-finished one.
    let snapshot_rowid = match db::get_pre_inflight_snapshot_rowid(&state.pool, &target_id).await {
        Ok(r) => r,
        Err(e) => return db_error(e),
    };

    let fork = match db::create_ephemeral_agent(
        &state.pool,
        &target.title,
        target.role.as_deref(),
        target.parent_id.as_deref(),
        target.system_prompt.as_deref(),
        target.model.as_deref(),
        target.reasoning_effort.as_deref(),
        target.workstream.as_deref(),
        &target_id,
        snapshot_rowid,
    )
    .await
    {
        Ok(f) => f,
        Err(e) => return db_error(e),
    };

    // Post-creation setup: marker row, callback, pin, queued question. On
    // any failure, terminate the fork to roll back (matches ask_agent tool's
    // cleanup contract — no immortal orphans with partial state).
    let setup = async {
        let marker = ChatMessage {
            role: ChatRole::System,
            content: MessageContent::from_text(USER_ASK_FORK_GUIDANCE),
            options: None,
        };
        db::append_history_message(&state.pool, &fork.id, &marker, None, Some("system"))
            .await
            .map_err(|e| format!("Failed to insert fork system marker: {}", e))?;

        let expected_wait = body
            .expected_wait_secs
            .unwrap_or(state.config.tools.callback_ping_interval_secs)
            .max(state.config.tools.callback_ping_interval_secs);
        let opts_ref: Option<&[String]> = if body.options.is_empty() {
            None
        } else {
            Some(&body.options)
        };

        let callback = db::create_callback(
            &state.pool,
            &MessageSender::User(user.id.clone()),
            Some(&fork.id),
            expected_wait,
            None,
            Some(&body.question),
            opts_ref,
            None,
            None,
        )
        .await
        .map_err(|e| format!("Failed to create callback: {}", e))?;

        db::set_agent_spawn_callback_id(&state.pool, &fork.id, &callback.id)
            .await
            .map_err(|e| format!("Failed to pin spawn callback: {}", e))?;

        let sender = MessageSender::User(user.id.clone());
        let msg = db::create_message(
            &state.pool,
            &sender,
            &fork.id,
            MessageType::CallbackRequest,
            target.workstream.as_deref(),
            &body.question,
            Some(&callback.id),
            None,
        )
        .await
        .map_err(|e| format!("Failed to enqueue question: {}", e))?;

        Ok::<_, String>((callback, msg, sender))
    }
    .await;

    let (callback, msg, sender) = match setup {
        Ok(t) => t,
        Err(err) => {
            // Best-effort rollback.
            if let Err(e) = crate::lifecycle::terminate(
                &state.pool,
                &state.events,
                &state.config.workspace,
                &state.interrupt_map,
                &fork.id,
                "ephemeral_setup_failed",
            )
            .await
            {
                tracing::warn!(fork_id = %fork.id, cleanup_error = %e, "user-ask setup cleanup failed");
            }
            return error_response(StatusCode::INTERNAL_SERVER_ERROR, "setup_failed", &err);
        }
    };

    events::emit(
        &state.events,
        SystemEvent::AgentSpawned {
            id: fork.id.clone(),
            parent_id: fork.parent_id.clone(),
            title: fork.title.clone(),
            role: fork.role.clone(),
            ephemeral_parent_id: fork.ephemeral_parent_id.clone(),
        },
    );
    events::emit(
        &state.events,
        SystemEvent::CallbackCreated {
            id: callback.id.clone(),
            from: format!("user:{}", user.id),
            to: fork.id.clone(),
        },
    );
    events::emit(
        &state.events,
        SystemEvent::MessageSent {
            id: msg.id.clone(),
            sender: sender.clone(),
            to: fork.id.clone(),
            workstream: target.workstream.clone(),
            msg_type: MessageType::CallbackRequest.as_str().to_string(),
            payload: body.question.clone(),
            created_at: msg.created_at,
            attachments: Vec::new(),
        },
    );
    events::emit(
        &state.events,
        SystemEvent::UserAskAgent {
            user_id: user.id.clone(),
            target_id: target_id.clone(),
            fork_id: fork.id.clone(),
            callback_id: callback.id.clone(),
            question: body.question.clone(),
            options: body.options.clone(),
        },
    );

    // 202 Accepted: the fork is created synchronously, but its answer arrives
    // asynchronously (SSE + persisted `response_payload`). `Location` points at
    // the callback so a client can poll `GET /callbacks/{id}` for the result.
    let location = format!("/api/v1/callbacks/{}", callback.id);
    (
        StatusCode::ACCEPTED,
        [(axum::http::header::LOCATION, location)],
        Json(AskAgentResponse {
            fork_id: fork.id,
            callback_id: callback.id,
        }),
    )
        .into_response()
}

#[derive(serde::Deserialize)]
struct UseSkillRequest {
    name: String,
    #[serde(default)]
    inputs: serde_json::Value,
    /// "isolated" (default) | "contextual". "inline" is rejected — there's no
    /// user turn to run a procedure inline in.
    mode: Option<String>,
}

/// `POST /agents/{id}/use_skill` — user invokes a skill, hosted on agent
/// `{id}`. This is the legitimate channel for skills marked
/// `disable-model-invocation` (which the agent-side `use_skill` tool refuses):
/// the human is the actor, not the model. The host agent supplies the fork's
/// lineage + model default and, in `contextual` mode, the inherited history.
/// The result returns to the user via the callback's user-asker fulfillment
/// path (`response_payload` + `UserCallbackFulfilled` SSE).
async fn use_skill_as_user(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    Path(host_id): Path<String>,
    Json(body): Json<UseSkillRequest>,
) -> Response {
    if !state.config.skills.enabled {
        return error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "skills_disabled",
            "Skill system is disabled on this canvas",
        );
    }

    let mode = body.mode.as_deref().unwrap_or("isolated");
    match mode {
        "isolated" | "contextual" => {}
        "inline" => {
            return error_response(
                StatusCode::BAD_REQUEST,
                "invalid_mode",
                "inline mode is agent-only (it runs in the caller's own turn). Use isolated or contextual.",
            );
        }
        other => {
            return error_response(
                StatusCode::BAD_REQUEST,
                "invalid_mode",
                &format!(
                    "Invalid mode '{}'. Use \"isolated\" (default) or \"contextual\".",
                    other
                ),
            );
        }
    }

    // Host agent: must exist, not terminated, not itself a fork.
    let host = match db::get_agent(&state.pool, &host_id).await {
        Ok(Some(a)) => a,
        Ok(None) => {
            return error_response(
                StatusCode::NOT_FOUND,
                "host_not_found",
                "Host agent not found",
            )
        }
        Err(e) => return db_error(e),
    };
    if host.status == AgentStatus::Terminated {
        return error_response(
            StatusCode::BAD_REQUEST,
            "host_terminated",
            "Host agent is terminated",
        );
    }
    if host.ephemeral_parent_id.is_some() {
        return error_response(
            StatusCode::BAD_REQUEST,
            "host_is_ephemeral_fork",
            "Cannot host a skill on an ephemeral fork — pick a persistent agent",
        );
    }

    // Resolve the skill. User invocation honors `user_invocable` (the inverse
    // of the agent gate) but NOT `disable_model_invocation` — that's the whole
    // point of this endpoint.
    let skill = match db::get_skill(&state.pool, &body.name).await {
        Ok(Some(s)) => s,
        Ok(None) => {
            return error_response(StatusCode::NOT_FOUND, "skill_not_found", "Skill not found")
        }
        Err(e) => return db_error(e),
    };
    if !skill.user_invocable {
        return error_response(
            StatusCode::FORBIDDEN,
            "user_invocation_disabled",
            "This skill is marked user-invocable=false (model-only).",
        );
    }

    let root = std::path::Path::new(&state.config.skills.dir);
    let raw = match crate::skills::storage::read_skill_md(root, &body.name) {
        Ok(s) => s,
        Err(e) => {
            return error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "read_failed",
                &e.to_string(),
            )
        }
    };
    let parsed = match crate::skills::parser::parse_skill_md(&raw) {
        Ok(p) => p,
        Err(e) => {
            return error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "parse_failed",
                &e.to_string(),
            )
        }
    };
    let rendered = crate::skills::invoke::render_body(&parsed.body, &body.inputs);
    let allowed = crate::skills::invoke::allowed_tools(&parsed.frontmatter);

    // Model: skill effort → tier → resolved; else inherit the host's model.
    let model: Option<String> = match crate::skills::invoke::effort_to_tier(skill.effort.as_deref())
    {
        Some(tier) => state
            .tiers
            .read()
            .ok()
            .and_then(|t| t.resolve(Some(tier)).ok())
            .or_else(|| host.model.clone()),
        None => host.model.clone(),
    };

    let snapshot = if mode == "contextual" {
        // Start from the host's last settled turn — exclude any turn it's
        // currently mid-way through processing.
        match db::get_pre_inflight_snapshot_rowid(&state.pool, &host_id).await {
            Ok(r) => r,
            Err(e) => return db_error(e),
        }
    } else {
        None
    };

    let params = crate::skills::run::SkillForkParams {
        skill_name: &body.name,
        rendered_body: &rendered,
        allowed_tools: &allowed,
        asker: MessageSender::User(user.id.clone()),
        caller_label: format!("user:{}", user.id),
        parent_agent_id: &host_id,
        snapshot,
        model: model.as_deref(),
        workstream: host.workstream.as_deref(),
        callback_ping_interval: state.config.tools.callback_ping_interval_secs,
        skills_dir: &state.config.skills.dir,
        workspace_root: if state.config.workspace.enabled {
            Some(state.config.workspace.root.as_str())
        } else {
            None
        },
        bash_user: state.config.tools.bash.user.as_deref(),
    };

    match crate::skills::run::spawn_skill_fork(&state.pool, &state.events, params).await {
        Ok((fork, callback)) => (
            StatusCode::CREATED,
            Json(AskAgentResponse {
                fork_id: fork.id,
                callback_id: callback.id,
            }),
        )
            .into_response(),
        Err(crate::skills::run::SkillForkError::Create(m)) => {
            error_response(StatusCode::INTERNAL_SERVER_ERROR, "fork_create_failed", &m)
        }
        Err(crate::skills::run::SkillForkError::Setup { fork_id, msg }) => {
            if let Err(e) = crate::lifecycle::terminate(
                &state.pool,
                &state.events,
                &state.config.workspace,
                &state.interrupt_map,
                &fork_id,
                "skill_setup_failed",
            )
            .await
            {
                tracing::warn!(fork_id = %fork_id, cleanup_error = %e, "user use_skill setup cleanup failed");
            }
            error_response(StatusCode::INTERNAL_SERVER_ERROR, "setup_failed", &msg)
        }
    }
}

#[derive(serde::Deserialize)]
struct CreateAgentRequest {
    title: String,
    role: Option<String>,
    idle_timeout_secs: Option<i64>,
    system_prompt: Option<String>,
    model: Option<String>,
    reasoning_effort: Option<String>,
}

#[derive(serde::Deserialize)]
struct UpdateAgentRequest {
    title: Option<String>,
    role: Option<String>,
    idle_timeout_secs: Option<i64>,
    system_prompt: Option<String>,
    model: Option<String>,
    reasoning_effort: Option<String>,
}

async fn create_agent_handler(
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
            return error_response(
                StatusCode::BAD_REQUEST,
                "unknown_model",
                &format!(
                    "Model `{}` does not match any known alias or namespaced \
                     genai model name. Use a built-in (haiku/sonnet/opus/kimi), \
                     a `[models.*]` alias, or an `adapter::model` string.",
                    m
                ),
            );
        }
    }

    if let Some(e) = body.reasoning_effort.as_deref() {
        if !crate::config::is_valid_reasoning_effort(e) {
            return error_response(
                StatusCode::BAD_REQUEST,
                "invalid_reasoning_effort",
                "`reasoning_effort` must be one of: off, low, medium, high.",
            );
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

async fn update_agent_handler(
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
            return error_response(
                StatusCode::BAD_REQUEST,
                "unknown_model",
                &format!(
                    "Model `{}` does not match any known alias or namespaced \
                     genai model name. Use a built-in (haiku/sonnet/opus/kimi), \
                     a `[models.*]` alias, or an `adapter::model` string.",
                    m
                ),
            );
        }
    }

    if let Some(e) = body.reasoning_effort.as_deref() {
        if !crate::config::is_valid_reasoning_effort(e) {
            return error_response(
                StatusCode::BAD_REQUEST,
                "invalid_reasoning_effort",
                "`reasoning_effort` must be one of: off, low, medium, high.",
            );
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
            Json(updated).into_response()
        }
        Ok(None) => error_response(StatusCode::NOT_FOUND, "not_found", "Agent not found"),
        Err(e) => db_error(e),
    }
}

async fn list_agents(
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

async fn get_agent(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    match db::get_agent(&state.pool, &id).await {
        Ok(Some(agent)) => Json(agent).into_response(),
        Ok(None) => error_response(StatusCode::NOT_FOUND, "not_found", "Agent not found"),
        Err(e) => db_error(e),
    }
}

async fn stop_agent_handler(State(state): State<AppState>, Path(id): Path<String>) -> Response {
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
async fn stop_all_handler(State(state): State<AppState>) -> Response {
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
async fn clear_all_handler(State(state): State<AppState>) -> Response {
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
        match super::messages::clear_inbox_inner(&state, &agent.id).await {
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
async fn retry_agent_handler(State(state): State<AppState>, Path(id): Path<String>) -> Response {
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

async fn terminate_agent(State(state): State<AppState>, Path(id): Path<String>) -> Response {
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
