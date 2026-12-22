//! REST endpoints for the skill system.
//!
//! All routes session-gated. Skills are global on the canvas — any
//! authenticated user can read/write any skill; no per-agent ACL yet.

mod crud;
mod fork;
mod import;
mod read;

use super::{ApiError, AppState};
use crate::db::Skill;
use crate::skills;
use crate::skills::storage::StorageError;
use crate::skills::validate::ValidationError;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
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

pub(super) fn enforce_enabled(state: &AppState) -> Option<Response> {
    require_enabled(state)
        .err()
        .map(IntoResponse::into_response)
}

fn require_enabled(state: &AppState) -> Result<(), ApiError> {
    if state.config.skills.enabled {
        return Ok(());
    }
    Err(ApiError::new(
        StatusCode::SERVICE_UNAVAILABLE,
        "skills_disabled",
        "Skill system is disabled (config.skills.enabled=false)",
    ))
}

fn skill_not_found() -> ApiError {
    ApiError::not_found("not_found", "Skill not found")
}

fn invalid_frontmatter(e: impl ToString) -> ApiError {
    ApiError::bad_request("invalid_frontmatter", e.to_string())
}

/// Validates a supporting-file path with `validate`, then its extension.
fn check_file(
    state: &AppState,
    path: &str,
    validate: fn(&str) -> Result<(), ValidationError>,
) -> Result<(), ApiError> {
    validate(path).map_err(|e| ApiError::bad_request("invalid_file_path", e.to_string()))?;
    skills::validate::validate_file_extension(path, &state.config.skills.allowed_file_extensions)
        .map_err(|e| ApiError::bad_request("file_extension_denied", e.to_string()))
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

/// 413 when `actual` bytes exceed the per-skill cap.
fn check_size(state: &AppState, name: &str, actual: u64) -> Result<(), ApiError> {
    let cap = state.config.skills.max_skill_size_bytes;
    if actual <= cap {
        return Ok(());
    }
    Err(ApiError::new(
        StatusCode::PAYLOAD_TOO_LARGE,
        "skill_too_large",
        format!("Skill `{name}` is {actual} bytes, exceeds max_skill_size_bytes={cap}"),
    ))
}

/// [`check_size`] over the skill as written to disk.
fn check_size_on_disk(state: &AppState, name: &str) -> Result<(), ApiError> {
    let actual = skills::storage::skill_total_size(&skills_root(state), name)?;
    check_size(state, name, actual)
}

impl From<StorageError> for ApiError {
    fn from(e: StorageError) -> Self {
        let (status, code) = match &e {
            StorageError::NotFound { .. } => (StatusCode::NOT_FOUND, "not_found"),
            StorageError::AlreadyExists { .. } => (StatusCode::CONFLICT, "already_exists"),
            StorageError::EscapedRoot { .. } => (StatusCode::BAD_REQUEST, "escaped_root"),
            StorageError::ArchiveParse(_) => (StatusCode::BAD_REQUEST, "archive_parse"),
            StorageError::SkillTooLarge { .. } => {
                (StatusCode::PAYLOAD_TOO_LARGE, "skill_too_large")
            }
            StorageError::Yaml(_) | StorageError::Io(_) => {
                (StatusCode::INTERNAL_SERVER_ERROR, "storage_error")
            }
        };
        ApiError::new(status, code, e.to_string())
    }
}
