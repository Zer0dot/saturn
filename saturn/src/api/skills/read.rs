use super::{
    db_error, enforce_enabled, skills_root, storage_error, SkillAssociation, SkillDetail,
    SkillSummary, SupportingFileEntry,
};
use crate::api::{error_response, AppState};
use crate::db;
use crate::skills;
use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;

pub(super) async fn list_skills(State(state): State<AppState>) -> Response {
    if let Some(r) = enforce_enabled(&state) {
        return r;
    }
    let skills = match db::list_skills(&state.pool).await {
        Ok(s) => s,
        Err(e) => return db_error(e),
    };
    let associations = match db::list_skill_associations(&state.pool).await {
        Ok(rows) => rows,
        Err(error) => return db_error(error),
    };
    let summaries: Vec<SkillSummary> = skills
        .iter()
        .map(|skill| {
            let mut summary = SkillSummary::from(skill);
            summary.associations = associations
                .iter()
                .filter(|row| row.0 == skill.name)
                .map(|row| SkillAssociation {
                    agent_id: row.1.clone(),
                    attached_by: row.2.clone(),
                    attached_at: row.3,
                    last_used_at: row.4,
                    use_count: row.5,
                })
                .collect();
            summary
        })
        .collect();
    (StatusCode::OK, Json(summaries)).into_response()
}

pub(super) async fn get_skill(State(state): State<AppState>, Path(name): Path<String>) -> Response {
    if let Some(r) = enforce_enabled(&state) {
        return r;
    }
    let row = match db::get_skill(&state.pool, &name).await {
        Ok(Some(s)) => s,
        Ok(None) => return error_response(StatusCode::NOT_FOUND, "not_found", "Skill not found"),
        Err(e) => return db_error(e),
    };
    let root = skills_root(&state);
    let raw = match skills::storage::read_skill_md(&root, &name) {
        Ok(s) => s,
        Err(e) => return storage_error(e),
    };
    let parsed = match skills::parser::parse_skill_md(&raw) {
        Ok(p) => p,
        Err(e) => {
            return error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "parse_error",
                &format!("SKILL.md unreadable: {}", e),
            );
        }
    };
    let files = match skills::storage::list_supporting_files(&root, &name) {
        Ok(f) => f
            .into_iter()
            .map(|(path, size_bytes)| SupportingFileEntry { path, size_bytes })
            .collect::<Vec<_>>(),
        Err(_) => Vec::new(),
    };
    let frontmatter = serde_json::to_value(&parsed.frontmatter).unwrap_or(serde_json::Value::Null);
    let mut summary = SkillSummary::from(&row);
    summary.associations = match db::list_skill_associations(&state.pool).await {
        Ok(rows) => rows
            .into_iter()
            .filter(|a| a.0 == name)
            .map(|a| SkillAssociation {
                agent_id: a.1,
                attached_by: a.2,
                attached_at: a.3,
                last_used_at: a.4,
                use_count: a.5,
            })
            .collect(),
        Err(error) => return db_error(error),
    };
    let detail = SkillDetail {
        summary,
        body: parsed.body,
        frontmatter,
        files,
    };
    (StatusCode::OK, Json(detail)).into_response()
}

pub(super) async fn export_skill(
    State(state): State<AppState>,
    Path(name): Path<String>,
) -> Response {
    if let Some(r) = enforce_enabled(&state) {
        return r;
    }
    if db::get_skill(&state.pool, &name)
        .await
        .ok()
        .flatten()
        .is_none()
    {
        return error_response(StatusCode::NOT_FOUND, "not_found", "Skill not found");
    }
    let root = skills_root(&state);
    let bytes = match skills::storage::pack_tar_gz(&root, &name) {
        Ok(b) => b,
        Err(e) => return storage_error(e),
    };
    let filename = format!("{}.tar.gz", name);
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "application/gzip"),
            (
                header::CONTENT_DISPOSITION,
                &format!("attachment; filename=\"{}\"", filename),
            ),
        ],
        bytes,
    )
        .into_response()
}

pub(super) async fn get_supporting_file(
    State(state): State<AppState>,
    Path((name, file_path)): Path<(String, String)>,
) -> Response {
    if let Some(r) = enforce_enabled(&state) {
        return r;
    }
    if let Err(e) = skills::validate::validate_file_path(&file_path) {
        return error_response(StatusCode::BAD_REQUEST, "invalid_file_path", &e.to_string());
    }
    let root = skills_root(&state);
    let bytes = match skills::storage::read_supporting_file(&root, &name, &file_path) {
        Ok(b) => b,
        Err(e) => return storage_error(e),
    };
    let content_type = mime_guess::from_path(&file_path)
        .first_or_octet_stream()
        .to_string();
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, content_type.as_str())],
        Body::from(bytes),
    )
        .into_response()
}
