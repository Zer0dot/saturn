//! Per-agent skill attachments (the loadout) — the user-facing surface.
//!
//! Attach/detach here writes `attached_by = 'user'`; those rows are the only
//! ones agents and scouts cannot detach. Changes surface to the agent as a
//! notice now and in its SKILLS prompt section at next compaction.

use super::{post_notice, AppState};
use crate::api::skills::enforce_enabled;
use crate::api::{ensure_agent_exists, require_live_persistent_agent, ApiError};
use crate::db;
use crate::events::{self, SystemEvent};
use crate::prefix::notice::{quoted, quoted_name};
use crate::prefix::NoticeKind;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;

pub(super) async fn list_agent_skills(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, ApiError> {
    ensure_agent_exists(&state, &id).await?;
    let attached = db::list_attached_skills(&state.pool, &id).await?;
    Ok(Json(serde_json::json!({ "skills": attached })))
}

pub(super) async fn attach_agent_skill(
    State(state): State<AppState>,
    Path((id, name)): Path<(String, String)>,
) -> Result<Response, ApiError> {
    if let Some(resp) = enforce_enabled(&state) {
        return Ok(resp);
    }
    if let Err(resp) = require_live_persistent_agent(
        &state.pool,
        &id,
        "agent",
        "Agent not found",
        "Cannot attach a skill to a terminated agent",
        "Cannot attach a skill to an ephemeral fork — pick a persistent agent",
    )
    .await
    {
        return Ok(resp);
    }
    let skill = db::get_skill(&state.pool, &name)
        .await?
        .ok_or_else(|| ApiError::not_found("not_found", "Skill not found"))?;

    let now = chrono::Utc::now().timestamp();
    if !db::attach_skill(&state.pool, &id, &name, db::AttachedBy::User, now).await? {
        let body = serde_json::json!({ "status": "already_attached", "skill": name });
        return Ok(Json(body).into_response());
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
        quoted_name(&name),
        quoted(&skill.description, 1024)
    );
    post_notice(&state, &id, NoticeKind::Skill, &note).await;

    let body = serde_json::json!({ "status": "attached", "skill": name });
    Ok((StatusCode::CREATED, Json(body)).into_response())
}

pub(super) async fn detach_agent_skill(
    State(state): State<AppState>,
    Path((id, name)): Path<(String, String)>,
) -> Result<Response, ApiError> {
    if let Some(resp) = enforce_enabled(&state) {
        return Ok(resp);
    }
    if !db::detach_skill(&state.pool, &id, &name).await? {
        return Err(ApiError::not_found("not_attached", "Skill is not attached"));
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
        quoted_name(&name)
    );
    post_notice(&state, &id, NoticeKind::Skill, &note).await;

    let body = serde_json::json!({ "status": "detached", "skill": name });
    Ok(Json(body).into_response())
}
