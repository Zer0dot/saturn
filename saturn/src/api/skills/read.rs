use super::crud::require_listed;
use super::{
    require_enabled, skill_not_found, skills_root, SkillAssociation, SkillDetail, SkillSummary,
    SupportingFileEntry,
};
use crate::api::{ApiError, AppState};
use crate::db;
use crate::skills;
use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use std::collections::HashMap;

/// Attachment rows grouped by skill name (only `only` when given), in
/// `agent_id` order.
async fn associations(
    state: &AppState,
    only: Option<&str>,
) -> Result<HashMap<String, Vec<SkillAssociation>>, ApiError> {
    let mut grouped: HashMap<String, Vec<SkillAssociation>> = HashMap::new();
    for (skill, agent_id, attached_by, attached_at, last_used_at, use_count) in
        db::list_skill_associations(&state.pool).await?
    {
        if only.is_some_and(|name| name != skill) {
            continue;
        }
        grouped.entry(skill).or_default().push(SkillAssociation {
            agent_id,
            attached_by,
            attached_at,
            last_used_at,
            use_count,
        });
    }
    Ok(grouped)
}

pub(super) async fn list_skills(
    State(state): State<AppState>,
) -> Result<Json<Vec<SkillSummary>>, ApiError> {
    require_enabled(&state)?;
    let skills = db::list_skills(&state.pool).await?;
    let mut associations = associations(&state, None).await?;
    let mut summaries = Vec::with_capacity(skills.len());
    for skill in &skills {
        let mut summary = SkillSummary::from(skill);
        summary.associations = associations.remove(&skill.name).unwrap_or_default();
        summaries.push(summary);
    }
    Ok(Json(summaries))
}

pub(super) async fn get_skill(
    State(state): State<AppState>,
    Path(name): Path<String>,
) -> Result<Json<SkillDetail>, ApiError> {
    require_enabled(&state)?;
    let row = db::get_skill(&state.pool, &name)
        .await?
        .ok_or_else(skill_not_found)?;
    let root = skills_root(&state);
    let raw = skills::storage::read_skill_md(&root, &name)?;
    let parsed = skills::parser::parse_skill_md(&raw).map_err(|e| {
        ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "parse_error",
            format!("SKILL.md unreadable: {}", e),
        )
    })?;
    let files = skills::storage::list_supporting_files(&root, &name)
        .unwrap_or_default()
        .into_iter()
        .map(|(path, size_bytes)| SupportingFileEntry { path, size_bytes })
        .collect();
    let frontmatter = serde_json::to_value(&parsed.frontmatter).unwrap_or(serde_json::Value::Null);
    let mut summary = SkillSummary::from(&row);
    summary.associations = associations(&state, Some(&name))
        .await?
        .remove(&name)
        .unwrap_or_default();
    Ok(Json(SkillDetail {
        summary,
        body: parsed.body,
        frontmatter,
        files,
    }))
}

pub(super) async fn export_skill(
    State(state): State<AppState>,
    Path(name): Path<String>,
) -> Result<Response, ApiError> {
    require_enabled(&state)?;
    require_listed(&state, &name).await?;
    let bytes = skills::storage::pack_tar_gz(&skills_root(&state), &name)?;
    let disposition = format!("attachment; filename=\"{}.tar.gz\"", name);
    Ok((
        [
            (header::CONTENT_TYPE, "application/gzip"),
            (header::CONTENT_DISPOSITION, &disposition),
        ],
        bytes,
    )
        .into_response())
}

pub(super) async fn get_supporting_file(
    State(state): State<AppState>,
    Path((name, file_path)): Path<(String, String)>,
) -> Result<Response, ApiError> {
    require_enabled(&state)?;
    skills::validate::validate_file_path(&file_path)
        .map_err(|e| ApiError::bad_request("invalid_file_path", e.to_string()))?;
    let bytes = skills::storage::read_supporting_file(&skills_root(&state), &name, &file_path)?;
    let content_type = mime_guess::from_path(&file_path)
        .first_or_octet_stream()
        .to_string();
    Ok(([(header::CONTENT_TYPE, content_type)], Body::from(bytes)).into_response())
}
