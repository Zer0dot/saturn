use crate::api::auth::CurrentUser;
use crate::api::{db_error, error_response, require_live_persistent_agent, AppState};
use crate::db::{self, MessageSender, MessageType};
use crate::events::{self, SystemEvent};
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use genai::chat::{ChatMessage, ChatRole, MessageContent};

/// Fork-specific guidance injected into the fork's history at creation time.
/// Kept in sync with `ask_agent`'s FORK_GUIDANCE — the user-asker path
/// produces an identical fork shape so the LLM sees the same context
/// regardless of who asked. See `(private notes)`.
const USER_ASK_FORK_GUIDANCE: &str = "You are an ephemeral fork answering one question via callback. Answer directly from what you know. You will terminate after responding; any agents you spawn cascade-terminate with you. Only spawn or ask helpers if you genuinely can't answer alone.";

#[derive(serde::Deserialize)]
pub(super) struct AskAgentRequest {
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
pub(super) async fn ask_agent_as_user(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    Path(target_id): Path<String>,
    Json(body): Json<AskAgentRequest>,
) -> Response {
    // Validate target: must exist, not be terminated, and not itself be a
    // fork (forks are answer-only; rejecting ephemeral targets at the
    // boundary mirrors the agent-side `ask_agent` tool).
    let target = match require_live_persistent_agent(
        &state.pool,
        &target_id,
        "target",
        &format!("Target agent '{}' not found", target_id),
        "Target agent is terminated and cannot be asked",
        "Cannot ask an ephemeral fork — forks are answer-only. Ask the persistent target instead.",
    )
    .await
    {
        Ok(t) => t,
        Err(resp) => return resp,
    };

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
pub(super) struct UseSkillRequest {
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
pub(super) async fn use_skill_as_user(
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
    let host = match require_live_persistent_agent(
        &state.pool,
        &host_id,
        "host",
        "Host agent not found",
        "Host agent is terminated",
        "Cannot host a skill on an ephemeral fork — pick a persistent agent",
    )
    .await
    {
        Ok(a) => a,
        Err(resp) => return resp,
    };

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
