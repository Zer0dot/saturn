//! REST endpoints for the skill system.
//!
//! All routes session-gated. Skills are global on the canvas — any
//! authenticated user can read/write any skill; no per-agent ACL yet.

mod crud;
mod fork;
mod import;
mod read;

use super::{error_response, AppState};
use crate::db::Skill;
use crate::skills;
use axum::http::StatusCode;
use axum::response::Response;
use axum::routing::{get, post};
use axum::Router;
use crud::{add_supporting_file, create_skill, delete_skill, delete_supporting_file, update_skill};
use fork::fork_skill;
use import::import_skill;
use read::{export_skill, get_skill, get_supporting_file, list_skills};
use std::path::PathBuf;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/skills", get(list_skills).post(create_skill))
        .route("/skills/import", post(import_skill))
        .route(
            "/skills/{name}",
            get(get_skill).put(update_skill).delete(delete_skill),
        )
        .route("/skills/{name}/export", get(export_skill))
        .route("/skills/{name}/fork", post(fork_skill))
        .route("/skills/{name}/files", post(add_supporting_file))
        .route(
            "/skills/{name}/files/{*path}",
            get(get_supporting_file).delete(delete_supporting_file),
        )
}

fn skills_root(state: &AppState) -> PathBuf {
    PathBuf::from(&state.config.skills.dir)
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

#[derive(serde::Serialize)]
struct SkillSummary {
    name: String,
    description: String,
    when_to_use: Option<String>,
    argument_hint: Option<String>,
    disable_model_invocation: bool,
    user_invocable: bool,
    model: Option<String>,
    effort: Option<String>,
    created_by_agent_id: Option<String>,
    created_at: i64,
    updated_at: i64,
    last_used_at: Option<i64>,
    associations: Vec<SkillAssociation>,
}

impl From<&Skill> for SkillSummary {
    fn from(s: &Skill) -> Self {
        Self {
            name: s.name.clone(),
            description: s.description.clone(),
            when_to_use: s.when_to_use.clone(),
            argument_hint: s.argument_hint.clone(),
            disable_model_invocation: s.disable_model_invocation,
            user_invocable: s.user_invocable,
            model: s.model.clone(),
            effort: s.effort.clone(),
            created_by_agent_id: s.created_by_agent_id.clone(),
            created_at: s.created_at,
            updated_at: s.updated_at,
            last_used_at: s.last_used_at,
            associations: Vec::new(),
        }
    }
}

#[derive(serde::Serialize)]
struct SkillAssociation {
    agent_id: String,
    attached_by: String,
    attached_at: i64,
    last_used_at: Option<i64>,
    use_count: i64,
}

#[derive(serde::Serialize)]
struct SupportingFileEntry {
    path: String,
    size_bytes: u64,
}

#[derive(serde::Serialize)]
struct SkillDetail {
    #[serde(flatten)]
    summary: SkillSummary,
    body: String,
    frontmatter: serde_json::Value,
    files: Vec<SupportingFileEntry>,
}

async fn enforce_size_cap(state: &AppState, name: &str) -> Result<(), Response> {
    let root = skills_root(state);
    let cap = state.config.skills.max_skill_size_bytes;
    let actual = match skills::storage::skill_total_size(&root, name) {
        Ok(s) => s,
        Err(e) => return Err(storage_error(e)),
    };
    if actual > cap {
        return Err(error_response(
            StatusCode::PAYLOAD_TOO_LARGE,
            "skill_too_large",
            &format!(
                "Skill `{}` is {} bytes, exceeds max_skill_size_bytes={}",
                name, actual, cap
            ),
        ));
    }
    Ok(())
}

fn db_error(e: sqlx::Error) -> Response {
    error_response(
        StatusCode::INTERNAL_SERVER_ERROR,
        "db_error",
        &format!("Database error: {}", e),
    )
}

fn storage_error(e: skills::storage::StorageError) -> Response {
    let (status, code) = match &e {
        skills::storage::StorageError::NotFound { .. } => (StatusCode::NOT_FOUND, "not_found"),
        skills::storage::StorageError::AlreadyExists { .. } => {
            (StatusCode::CONFLICT, "already_exists")
        }
        skills::storage::StorageError::EscapedRoot { .. } => {
            (StatusCode::BAD_REQUEST, "escaped_root")
        }
        skills::storage::StorageError::ArchiveParse(_) => {
            (StatusCode::BAD_REQUEST, "archive_parse")
        }
        skills::storage::StorageError::SkillTooLarge { .. } => {
            (StatusCode::PAYLOAD_TOO_LARGE, "skill_too_large")
        }
        skills::storage::StorageError::Yaml(_) | skills::storage::StorageError::Io(_) => {
            (StatusCode::INTERNAL_SERVER_ERROR, "storage_error")
        }
    };
    error_response(status, code, &e.to_string())
}
