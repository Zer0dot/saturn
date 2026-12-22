use crate::api::auth::CurrentUser;
use crate::api::{require_live_persistent_agent, ApiError, AppState};
use crate::db::{self, MessageSender};
use crate::skills::invoke;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;

#[derive(serde::Serialize)]
struct AskAgentResponse {
    fork_id: String,
    callback_id: String,
}

#[derive(serde::Deserialize)]
pub(super) struct UseSkillRequest {
    name: String,
    #[serde(default)]
    inputs: serde_json::Value,
    /// "contextual" (default) | "isolated" — "inline" needs a caller turn.
    mode: Option<String>,
}

/// `POST /agents/{id}/use_skill`: a user invokes a skill hosted on agent `{id}`.
/// The channel for `disable-model-invocation` skills (the agent tool refuses them).
pub(super) async fn use_skill_as_user(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    Path(host_id): Path<String>,
    Json(body): Json<UseSkillRequest>,
) -> Result<Response, ApiError> {
    let internal = |code: &str, message: String| {
        ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, code, message)
    };
    if !state.config.skills.enabled {
        return Err(ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "skills_disabled",
            "Skill system is disabled on this canvas",
        ));
    }

    let mode = body.mode.as_deref().unwrap_or("contextual");
    match mode {
        "contextual" | "isolated" => {}
        "inline" => {
            return Err(ApiError::bad_request(
                "invalid_mode",
                "inline mode is agent-only (it runs in the caller's own turn). Use contextual or isolated.",
            ));
        }
        other => {
            return Err(ApiError::bad_request(
                "invalid_mode",
                format!("Invalid mode '{other}'. Use \"contextual\" (default) or \"isolated\"."),
            ));
        }
    }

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
        Err(resp) => return Ok(resp),
    };

    // The gate is user_invocable, not disable_model_invocation.
    let skill = db::get_skill(&state.pool, &body.name)
        .await?
        .ok_or_else(|| ApiError::not_found("skill_not_found", "Skill not found"))?;
    if !skill.user_invocable {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "user_invocation_disabled",
            "This skill is marked user-invocable=false (model-only).",
        ));
    }

    let root = std::path::Path::new(&state.config.skills.dir);
    let raw = crate::skills::storage::read_skill_md(root, &body.name)
        .map_err(|e| internal("read_failed", e.to_string()))?;
    let parsed = crate::skills::parser::parse_skill_md(&raw)
        .map_err(|e| internal("parse_failed", e.to_string()))?;
    // Hint from the parsed file, not the DB row, so gate and render agree.
    let hint = parsed.frontmatter.argument_hint.as_deref();
    if invoke::skill_takes_args(hint, &parsed.body) && invoke::inputs_are_empty(&body.inputs) {
        let msg = invoke::missing_inputs_error(&body.name, hint, &parsed.body);
        return Err(ApiError::bad_request("missing_inputs", msg));
    }
    if let Some(msg) = invoke::unmatched_inputs_error(&body.name, &parsed.body, &body.inputs) {
        return Err(ApiError::bad_request("unmatched_inputs", msg));
    }
    let rendered = invoke::render_body(&parsed.body, &body.inputs);
    let allowed = invoke::allowed_tools(&parsed.frontmatter);

    // Skill effort picks a tier model; otherwise the host's own binding.
    let tier = invoke::effort_to_tier(skill.effort.as_deref());
    let model = match tier {
        Some(tier) => state
            .tiers
            .read()
            .ok()
            .and_then(|t| t.resolve(Some(tier)).ok())
            .or_else(|| host.model.clone()),
        None => host.model.clone(),
    };

    let snapshot = if mode == "contextual" {
        db::get_pre_inflight_snapshot_rowid(&state.pool, &host_id).await?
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
        model_tier: if tier.is_none() {
            host.model_tier.as_deref()
        } else {
            None
        },
        workstream: host.workstream.as_deref(),
        callback_ping_interval: state.config.tools.callback_ping_interval_secs,
        skills_dir: &state.config.skills.dir,
        workspace_root: state
            .config
            .workspace
            .enabled
            .then_some(state.config.workspace.root.as_str()),
        bash_user: state.config.tools.bash.user.as_deref(),
    };

    match crate::skills::run::spawn_skill_fork(&state.pool, &state.events, params).await {
        Ok((fork, callback)) => Ok((
            StatusCode::CREATED,
            Json(AskAgentResponse {
                fork_id: fork.id,
                callback_id: callback.id,
            }),
        )
            .into_response()),
        Err(crate::skills::run::SkillForkError::Create(m)) => {
            Err(internal("fork_create_failed", m))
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
            Err(internal("setup_failed", msg))
        }
    }
}
