use crate::api::auth::CurrentUser;
use crate::api::{db_error, error_response, require_live_persistent_agent, AppState};
use crate::db::{self, MessageSender, MessageType};
use crate::events::{self, SystemEvent};
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use genai::chat::{ChatMessage, ChatRole, MessageContent};

/// Fork-guidance marker text, shared with `ask_agent` so user-asked forks
/// produce an identical fork shape to agent-asked ones.
const USER_ASK_FORK_GUIDANCE: &str = crate::fork_guidance::ASK_FORK_GUIDANCE;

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

/// `POST /agents/{id}/ask` — mirrors the `ask_agent` tool but roots the
/// callback chain at `MessageSender::User(...)`.
pub(super) async fn ask_agent_as_user(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    Path(target_id): Path<String>,
    Json(body): Json<AskAgentRequest>,
) -> Response {
    // Target must exist, live, and be persistent — forks are answer-only.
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

    // Snapshot pre-inflight so the fork starts from the target's last settled turn.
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

    // On failure below, the fork is terminated to roll back this setup.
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
            None,
        )
        .await
        .map_err(|e| format!("Failed to create callback: {}", e))?;

        db::set_agent_spawn_callback_id(&state.pool, &fork.id, &callback.id)
            .await
            .map_err(|e| format!("Failed to pin spawn callback: {}", e))?;

        let msg = db::create_message(
            &state.pool,
            &MessageSender::User(user.id.clone()),
            &fork.id,
            MessageType::CallbackRequest,
            db::Urgency::Normal,
            target.workstream.as_deref(),
            &body.question,
            Some(&callback.id),
            None,
        )
        .await
        .map_err(|e| format!("Failed to enqueue question: {}", e))?;

        Ok::<_, String>((callback, msg))
    }
    .await;

    let (callback, msg) = match setup {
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
            avatar_path: None,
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
    crate::api::messages::emit_message_sent(&state.events, &msg);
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

    // 202: fork created sync; answer arrives async (SSE + `response_payload`).
    // Location points at the callback for polling `GET /callbacks/{id}`.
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
    /// "contextual" (default) | "isolated" — "inline" needs a caller turn.
    mode: Option<String>,
}

/// `POST /agents/{id}/use_skill` — user invokes a skill hosted on agent `{id}`.
/// Legitimate channel for `disable-model-invocation` skills (agent tool refuses them).
/// Result returns via the callback's user-asker path (`response_payload` + SSE).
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

    let mode = body.mode.as_deref().unwrap_or("contextual");
    match mode {
        "contextual" | "isolated" => {}
        "inline" => {
            return error_response(
                StatusCode::BAD_REQUEST,
                "invalid_mode",
                "inline mode is agent-only (it runs in the caller's own turn). Use contextual or isolated.",
            );
        }
        other => {
            return error_response(
                StatusCode::BAD_REQUEST,
                "invalid_mode",
                &format!(
                    "Invalid mode '{}'. Use \"contextual\" (default) or \"isolated\".",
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

    // Honors user_invocable, not disable_model_invocation — that's the point.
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
    // Hint from the parsed file, not the DB row — same source as the body,
    // so an out-of-band SKILL.md edit can't make gate and render disagree.
    let hint = parsed.frontmatter.argument_hint.as_deref();
    if crate::skills::invoke::skill_takes_args(hint, &parsed.body)
        && crate::skills::invoke::inputs_are_empty(&body.inputs)
    {
        let msg = crate::skills::invoke::missing_inputs_error(&body.name, hint, &parsed.body);
        return error_response(StatusCode::BAD_REQUEST, "missing_inputs", &msg);
    }
    if let Some(msg) =
        crate::skills::invoke::unmatched_inputs_error(&body.name, &parsed.body, &body.inputs)
    {
        return error_response(StatusCode::BAD_REQUEST, "unmatched_inputs", &msg);
    }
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
        // Start from host's last settled turn, excluding any in-flight turn.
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
