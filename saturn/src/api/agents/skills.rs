//! Per-agent skill attachments (the loadout) — the user-facing surface.
//!
//! Attach/detach here writes `attached_by = 'user'`; those rows are the only
//! ones agents and scouts cannot detach. Changes surface to the agent as a
//! system history row now and in its SKILLS prompt section at next compaction.

use super::AppState;
use crate::api::{db_error, error_response, require_live_persistent_agent};
use crate::db;
use crate::events::{self, SystemEvent};
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use genai::chat::{ChatMessage, ChatRole, MessageContent};

pub(super) async fn list_agent_skills(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Response {
    match db::get_agent(&state.pool, &id).await {
        Ok(Some(_)) => {}
        Ok(None) => return error_response(StatusCode::NOT_FOUND, "not_found", "Agent not found"),
        Err(e) => return db_error(e),
    }
    match db::list_attached_skills(&state.pool, &id).await {
        Ok(attached) => Json(serde_json::json!({ "skills": attached })).into_response(),
        Err(e) => db_error(e),
    }
}

pub(super) async fn attach_agent_skill(
    State(state): State<AppState>,
    Path((id, name)): Path<(String, String)>,
) -> Response {
    if let Some(resp) = enforce_enabled(&state) {
        return resp;
    }
    if let Err(resp) = require_attach_target(&state, &id).await {
        return resp;
    }
    let skill = match db::get_skill(&state.pool, &name).await {
        Ok(Some(s)) => s,
        Ok(None) => return error_response(StatusCode::NOT_FOUND, "not_found", "Skill not found"),
        Err(e) => return db_error(e),
    };

    let now = chrono::Utc::now().timestamp();
    match db::attach_skill(&state.pool, &id, &name, db::AttachedBy::User, now).await {
        Ok(true) => {}
        Ok(false) => {
            return (
                StatusCode::OK,
                Json(serde_json::json!({ "status": "already_attached", "skill": name })),
            )
                .into_response();
        }
        Err(e) => return db_error(e),
    }

    events::emit(
        &state.events,
        SystemEvent::SkillAttached {
            agent_id: id.clone(),
            skill_name: name.clone(),
            attached_by: "user".into(),
        },
    );
    let note = format!(
        "The user attached the skill `{}` to your loadout — {}. It shows in your SKILLS section \
         after your next compaction; `use_skill` works now.",
        name, skill.description
    );
    append_notice(&state, &id, &note).await;

    (
        StatusCode::CREATED,
        Json(serde_json::json!({ "status": "attached", "skill": name })),
    )
        .into_response()
}

pub(super) async fn detach_agent_skill(
    State(state): State<AppState>,
    Path((id, name)): Path<(String, String)>,
) -> Response {
    if let Some(resp) = enforce_enabled(&state) {
        return resp;
    }
    match db::detach_skill(&state.pool, &id, &name).await {
        Ok(true) => {}
        Ok(false) => {
            return error_response(
                StatusCode::NOT_FOUND,
                "not_attached",
                "Skill is not attached",
            )
        }
        Err(e) => return db_error(e),
    }

    events::emit(
        &state.events,
        SystemEvent::SkillDetached {
            agent_id: id.clone(),
            skill_name: name.clone(),
            detached_by: "user".into(),
        },
    );
    let note = format!(
        "The user removed the skill `{}` from your loadout. It stays in the canvas catalog \
         (`browse_skills`) and remains invocable by name.",
        name
    );
    append_notice(&state, &id, &note).await;

    (
        StatusCode::OK,
        Json(serde_json::json!({ "status": "detached", "skill": name })),
    )
        .into_response()
}

fn enforce_enabled(state: &AppState) -> Option<Response> {
    if !state.config.skills.enabled {
        return Some(error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "skills_disabled",
            "Skill system is disabled (config.skills.enabled=false)",
        ));
    }
    None
}

async fn require_attach_target(state: &AppState, id: &str) -> Result<(), Response> {
    require_live_persistent_agent(
        &state.pool,
        id,
        "agent",
        "Agent not found",
        "Cannot attach a skill to a terminated agent",
        "Cannot attach a skill to an ephemeral fork — pick a persistent agent",
    )
    .await
    .map(|_| ())
}

/// System-notice history row + SSE, so the agent (and its card) learn of the
/// change immediately even though the prompt updates only at compaction.
async fn append_notice(state: &AppState, agent_id: &str, note: &str) {
    let msg = ChatMessage {
        role: ChatRole::System,
        content: MessageContent::from_text(note),
        options: None,
    };
    match db::append_history_message(&state.pool, agent_id, &msg, None, Some("system")).await {
        Ok(row) => {
            if let Some(entry) = events::history_entry_json(&msg, "system", &row) {
                events::emit(
                    &state.events,
                    SystemEvent::AgentHistoryUpdated {
                        agent_id: agent_id.to_string(),
                        entry,
                    },
                );
            }
        }
        Err(e) => {
            tracing::warn!(agent_id = %agent_id, error = %e, "loadout notice append failed")
        }
    }
}
