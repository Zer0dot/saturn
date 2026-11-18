use super::{db_error, enforce_enabled, skills_root, storage_error, SkillSummary};
use crate::api::{error_response, AppState};
use crate::events::{self, SystemEvent};
use crate::skills::fork::{self, ForkError, ForkRequest};
use crate::skills::validate::ValidationError;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Deserialize;

#[derive(Deserialize)]
pub(super) struct ForkSkillRequest {
    name: String,
}

/// Copy `{name}` under a new name. The copy is operator-owned, like any
/// REST-created skill.
pub(super) async fn fork_skill(
    State(state): State<AppState>,
    Path(source): Path<String>,
    Json(req): Json<ForkSkillRequest>,
) -> Response {
    if let Some(r) = enforce_enabled(&state) {
        return r;
    }
    let skills = &state.config.skills;
    let request = ForkRequest {
        source: &source,
        name: &req.name,
        owner: None,
        canvas_id: &skills.canvas_id,
        allowed_extensions: &skills.allowed_file_extensions,
        max_size_bytes: skills.max_skill_size_bytes,
    };
    match fork::fork_skill(&state.pool, &skills_root(&state), &request).await {
        Ok(row) => {
            events::emit(
                &state.events,
                SystemEvent::SkillCreated {
                    agent_id: None,
                    skill_name: row.name.clone(),
                },
            );
            (StatusCode::CREATED, Json(SkillSummary::from(&row))).into_response()
        }
        Err(error) => fork_error(error),
    }
}

fn fork_error(error: ForkError) -> Response {
    let message = error.to_string();
    let (status, code) = match error {
        ForkError::InvalidName(_) => (StatusCode::BAD_REQUEST, "invalid_name"),
        ForkError::SourceNotFound(_) => (StatusCode::NOT_FOUND, "not_found"),
        ForkError::SourceMalformed { .. } => (StatusCode::INTERNAL_SERVER_ERROR, "parse_error"),
        ForkError::Invalid(ValidationError::FileExtensionDenied { .. }) => {
            (StatusCode::BAD_REQUEST, "file_extension_denied")
        }
        ForkError::Invalid(
            ValidationError::PathTraversal { .. } | ValidationError::ReservedFile { .. },
        ) => (StatusCode::BAD_REQUEST, "invalid_file_path"),
        ForkError::Invalid(_) => (StatusCode::BAD_REQUEST, "invalid_frontmatter"),
        ForkError::TooLarge { .. } => (StatusCode::PAYLOAD_TOO_LARGE, "skill_too_large"),
        ForkError::NameTaken(_) => (StatusCode::CONFLICT, "skill_exists"),
        ForkError::Db(error) => return db_error(error),
        ForkError::Storage {
            error,
            release: None,
        } => return storage_error(error),
        ForkError::Storage { .. } => (StatusCode::INTERNAL_SERVER_ERROR, "storage_error"),
    };
    error_response(status, code, &message)
}
