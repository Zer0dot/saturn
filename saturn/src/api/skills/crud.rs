use super::{
    db_error, enforce_enabled, enforce_size_cap, skills_root, storage_error, SkillSummary,
};
use crate::api::{error_response, AppState};
use crate::db;
use crate::events::{self, SystemEvent};
use crate::skills::{self, models::SaturnSidecar, storage::SkillSnapshot};
use axum::extract::{Multipart, Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use base64::Engine;
use serde::Deserialize;
use std::path::{Path as FsPath, PathBuf};

#[derive(Deserialize)]
pub(super) struct CreateSkillRequest {
    name: String,
    description: String,
    body: String,
    #[serde(default)]
    when_to_use: Option<String>,
    #[serde(default)]
    argument_hint: Option<String>,
    #[serde(default)]
    allowed_tools: Option<Vec<String>>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    effort: Option<String>,
    #[serde(default)]
    disable_model_invocation: Option<bool>,
    #[serde(default)]
    user_invocable: Option<bool>,
    /// Optional supporting files; size + extension validated per `config.skills`.
    #[serde(default)]
    files: Vec<CreateSkillFile>,
}

#[derive(Deserialize)]
pub(super) struct CreateSkillFile {
    path: String,
    /// Base64-encoded content (avoids JSON-escaping issues for binary files).
    content_base64: String,
}

pub(super) async fn create_skill(
    State(state): State<AppState>,
    Json(req): Json<CreateSkillRequest>,
) -> Response {
    if let Some(r) = enforce_enabled(&state) {
        return r;
    }
    // Validate name + frontmatter before touching disk.
    if let Err(e) = skills::validate::validate_skill_name(&req.name) {
        return error_response(StatusCode::BAD_REQUEST, "invalid_name", &e.to_string());
    }

    let mut fm = skills::models::Frontmatter {
        name: Some(req.name.clone()),
        description: Some(req.description.clone()),
        when_to_use: req.when_to_use.clone(),
        argument_hint: req.argument_hint.clone(),
        model: req.model.clone(),
        effort: req.effort.clone(),
        disable_model_invocation: req.disable_model_invocation,
        user_invocable: req.user_invocable,
        ..Default::default()
    };
    if let Some(tools) = req.allowed_tools.as_ref() {
        if !tools.is_empty() {
            fm.allowed_tools = Some(serde_norway::Value::Sequence(
                tools
                    .iter()
                    .map(|t| serde_norway::Value::String(t.clone()))
                    .collect(),
            ));
        }
    }
    if let Err(e) = skills::validate::validate_frontmatter(&fm, Some(&req.name)) {
        return error_response(
            StatusCode::BAD_REQUEST,
            "invalid_frontmatter",
            &e.to_string(),
        );
    }

    let root = skills_root(&state);
    if let Err(e) = skills::storage::ensure_root(&root) {
        return storage_error(e);
    }
    let lock = skills::storage::skill_lock(&root, &req.name);
    let _guard = lock.lock().await;

    match db::get_skill(&state.pool, &req.name).await {
        Ok(Some(_)) => return skill_name_taken(),
        Ok(None) => {}
        Err(e) => return db_error(e),
    }

    let now = chrono::Utc::now().timestamp();
    let sidecar = SaturnSidecar {
        created_by_agent_id: None, // REST creators are operators, not agents
        created_at: now,
        updated_at: now,
        ..Default::default()
    };

    let skill_md = match skills::storage::render_skill_md(&fm, &req.body) {
        Ok(text) => text,
        Err(e) => return storage_error(e),
    };
    let sidecar_yaml = match serde_norway::to_string(&sidecar) {
        Ok(text) => text,
        Err(e) => return storage_error(e.into()),
    };
    let mut files = std::collections::BTreeMap::from([
        (PathBuf::from("SKILL.md"), skill_md.into_bytes()),
        (PathBuf::from("_saturn.yaml"), sidecar_yaml.into_bytes()),
    ]);
    for file in &req.files {
        if let Err(e) = skills::validate::validate_supporting_file_path(&file.path) {
            return error_response(StatusCode::BAD_REQUEST, "invalid_file_path", &e.to_string());
        }
        if let Err(e) = skills::validate::validate_file_extension(
            &file.path,
            &state.config.skills.allowed_file_extensions,
        ) {
            return error_response(
                StatusCode::BAD_REQUEST,
                "file_extension_denied",
                &e.to_string(),
            );
        }
        let content = match base64::engine::general_purpose::STANDARD.decode(&file.content_base64) {
            Ok(content) => content,
            Err(e) => {
                return error_response(
                    StatusCode::BAD_REQUEST,
                    "invalid_base64",
                    &format!("file {}: {}", file.path, e),
                )
            }
        };
        let path = FsPath::new(&file.path)
            .components()
            .filter(|component| !matches!(component, std::path::Component::CurDir))
            .collect::<PathBuf>();
        files.insert(path, content);
    }
    let total = files.values().fold(0u64, |total, content| {
        total.saturating_add(content.len() as u64)
    });
    if let Some(resp) = check_size_cap(&state, total) {
        return resp;
    }
    let files: Vec<_> = files.into_iter().collect();
    // Claim the catalog name first: it is unique across every canvas sharing
    // the user store, so the loser must not touch the shared skills dir.
    let skill_row = skills::index::skill_row_from_parts(&req.name, &fm, &sidecar, &req.name, now);
    let canvas = &state.config.skills.canvas_id;
    match db::claim_skill(&state.pool, &skill_row, canvas).await {
        Ok(true) => {}
        Ok(false) => return skill_name_taken(),
        Err(e) => return db_error(e),
    }
    if let Err(e) = skills::storage::write_new_skill_files_atomically(&root, &req.name, &files) {
        if let Err(release) = db::release_skill_claim(&state.pool, &skill_row, canvas).await {
            tracing::warn!(skill = %req.name, error = %release, "failed to release skill claim");
        }
        return storage_error(e);
    }

    events::emit(
        &state.events,
        SystemEvent::SkillCreated {
            agent_id: None,
            skill_name: req.name.clone(),
        },
    );

    let summary = SkillSummary::from(&skill_row);
    (StatusCode::CREATED, Json(summary)).into_response()
}

/// 409 for a create whose name is already in the catalog (on any canvas).
pub(super) fn skill_name_taken() -> Response {
    error_response(
        StatusCode::CONFLICT,
        "skill_exists",
        "skill name already exists; use PUT /skills/{name} to update",
    )
}

#[derive(Deserialize)]
pub(super) struct UpdateSkillRequest {
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    when_to_use: Option<Option<String>>, // double-Option: `null` clears, missing = keep
    #[serde(default)]
    argument_hint: Option<Option<String>>,
    #[serde(default)]
    allowed_tools: Option<Vec<String>>,
    #[serde(default)]
    model: Option<Option<String>>,
    #[serde(default)]
    effort: Option<Option<String>>,
    #[serde(default)]
    disable_model_invocation: Option<bool>,
    #[serde(default)]
    user_invocable: Option<bool>,
}

pub(super) async fn update_skill(
    State(state): State<AppState>,
    Path(name): Path<String>,
    Json(req): Json<UpdateSkillRequest>,
) -> Response {
    if let Some(r) = enforce_enabled(&state) {
        return r;
    }
    let root = skills_root(&state);
    let lock = skills::storage::skill_lock(&root, &name);
    let _guard = lock.lock().await;
    let existing_row = match db::get_skill(&state.pool, &name).await {
        Ok(Some(s)) => s,
        Ok(None) => return error_response(StatusCode::NOT_FOUND, "not_found", "Skill not found"),
        Err(e) => return db_error(e),
    };

    let raw = match skills::storage::read_skill_md(&root, &name) {
        Ok(s) => s,
        Err(e) => return storage_error(e),
    };
    let mut parsed = match skills::parser::parse_skill_md(&raw) {
        Ok(p) => p,
        Err(e) => {
            return error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "parse_error",
                &format!("Existing SKILL.md unreadable: {}", e),
            );
        }
    };

    if let Some(desc) = req.description {
        parsed.frontmatter.description = Some(desc);
    }
    if let Some(wtu) = req.when_to_use {
        parsed.frontmatter.when_to_use = wtu;
    }
    if let Some(ah) = req.argument_hint {
        parsed.frontmatter.argument_hint = ah;
    }
    if let Some(model) = req.model {
        parsed.frontmatter.model = model;
    }
    if let Some(effort) = req.effort {
        parsed.frontmatter.effort = effort;
    }
    if let Some(dmi) = req.disable_model_invocation {
        parsed.frontmatter.disable_model_invocation = Some(dmi);
    }
    if let Some(ui) = req.user_invocable {
        parsed.frontmatter.user_invocable = Some(ui);
    }
    if let Some(tools) = req.allowed_tools.as_ref() {
        parsed.frontmatter.allowed_tools = if tools.is_empty() {
            None
        } else {
            Some(serde_norway::Value::Sequence(
                tools
                    .iter()
                    .map(|t| serde_norway::Value::String(t.clone()))
                    .collect(),
            ))
        };
    }
    if let Some(body) = req.body {
        parsed.body = body;
    }

    if let Err(e) = skills::validate::validate_frontmatter(&parsed.frontmatter, Some(&name)) {
        return error_response(
            StatusCode::BAD_REQUEST,
            "invalid_frontmatter",
            &e.to_string(),
        );
    }

    let mut sidecar = skills::storage::read_sidecar(&root, &name)
        .ok()
        .flatten()
        .unwrap_or(SaturnSidecar {
            created_by_agent_id: existing_row.created_by_agent_id.clone(),
            created_at: existing_row.created_at,
            updated_at: existing_row.updated_at,
            ..Default::default()
        });
    sidecar.updated_at = chrono::Utc::now().timestamp();

    let skill_md = match skills::storage::render_skill_md(&parsed.frontmatter, &parsed.body) {
        Ok(text) => text,
        Err(e) => return storage_error(e),
    };
    let sidecar_yaml = match serde_norway::to_string(&sidecar) {
        Ok(text) => text,
        Err(e) => return storage_error(e.into()),
    };
    let total = match skills::storage::skill_total_size_after_update(
        &root,
        &name,
        &skill_md,
        &sidecar_yaml,
        &[],
    ) {
        Ok(total) => total,
        Err(e) => return storage_error(e),
    };
    if let Some(resp) = check_size_cap(&state, total) {
        return resp;
    }
    let snapshot = match SkillSnapshot::capture(&root, &name) {
        Ok(snapshot) => snapshot,
        Err(e) => return storage_error(e.into()),
    };

    if let Err(e) = skills::storage::write_skill(
        &root,
        &name,
        &parsed.frontmatter,
        &parsed.body,
        &sidecar,
        true,
    ) {
        return rollback_response(&root, &name, &snapshot, storage_error(e));
    }

    if let Err(resp) = enforce_size_cap(&state, &name).await {
        return rollback_response(&root, &name, &snapshot, resp);
    }

    let updated = skills::index::skill_row_from_parts(
        &name,
        &parsed.frontmatter,
        &sidecar,
        &name,
        sidecar.updated_at,
    );
    if let Err(e) = db::upsert_skill(&state.pool, &updated).await {
        return rollback_response(&root, &name, &snapshot, db_error(e));
    }

    events::emit(
        &state.events,
        SystemEvent::SkillUpdated {
            agent_id: None,
            skill_name: name.clone(),
        },
    );

    (StatusCode::OK, Json(SkillSummary::from(&updated))).into_response()
}

pub(super) async fn delete_skill(
    State(state): State<AppState>,
    Path(name): Path<String>,
) -> Response {
    if let Some(r) = enforce_enabled(&state) {
        return r;
    }
    let root = skills_root(&state);
    let lock = skills::storage::skill_lock(&root, &name);
    let _guard = lock.lock().await;
    if db::get_skill(&state.pool, &name)
        .await
        .ok()
        .flatten()
        .is_none()
    {
        return error_response(StatusCode::NOT_FOUND, "not_found", "Skill not found");
    }
    // Dir must move to _archived/ BEFORE the DB row drops so "in DB implies
    // exists on disk" holds throughout; ghost rows (disk lost out-of-band)
    // have nothing to archive and must still be deletable.
    let archived = match skills::storage::soft_delete_skill_if_present(&root, &name) {
        Ok(p) => p,
        Err(e) => return storage_error(e),
    };
    if let Err(e) = db::delete_skill(&state.pool, &name).await {
        // No auto-restore from _archived/ — surface; operator can move it back.
        let moved = archived.map_or("<no files on disk>".to_string(), |p| {
            p.display().to_string()
        });
        return error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "delete_index_failed",
            &format!("Filesystem moved to {} but DB delete failed: {}", moved, e),
        );
    }
    events::emit(
        &state.events,
        SystemEvent::SkillDeleted {
            agent_id: None,
            skill_name: name,
        },
    );
    StatusCode::NO_CONTENT.into_response()
}

pub(super) async fn add_supporting_file(
    State(state): State<AppState>,
    Path(name): Path<String>,
    mut multipart: Multipart,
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
    let mut rel_path: Option<String> = None;
    let mut content: Option<Vec<u8>> = None;

    while let Some(field) = match multipart.next_field().await {
        Ok(f) => f,
        Err(e) => {
            return error_response(
                StatusCode::BAD_REQUEST,
                "multipart_error",
                &format!("Failed to parse multipart: {}", e),
            );
        }
    } {
        let fname = field.name().unwrap_or("").to_string();
        match fname.as_str() {
            "path" => {
                if let Ok(t) = field.text().await {
                    rel_path = Some(t);
                }
            }
            "content" => {
                let filename = field.file_name().map(|s| s.to_string());
                if rel_path.is_none() {
                    if let Some(f) = filename {
                        rel_path = Some(f);
                    }
                }
                if let Ok(b) = field.bytes().await {
                    content = Some(b.to_vec());
                }
            }
            _ => {}
        }
    }

    let rel_path = match rel_path {
        Some(p) => p,
        None => {
            return error_response(
                StatusCode::BAD_REQUEST,
                "missing_path",
                "Multipart requires either a `path` field or a `content` field with a filename",
            );
        }
    };
    let content = match content {
        Some(c) => c,
        None => {
            return error_response(
                StatusCode::BAD_REQUEST,
                "missing_content",
                "Multipart requires a `content` field",
            );
        }
    };

    if let Err(e) = skills::validate::validate_supporting_file_path(&rel_path) {
        return error_response(StatusCode::BAD_REQUEST, "invalid_file_path", &e.to_string());
    }
    if let Err(e) = skills::validate::validate_file_extension(
        &rel_path,
        &state.config.skills.allowed_file_extensions,
    ) {
        return error_response(
            StatusCode::BAD_REQUEST,
            "file_extension_denied",
            &e.to_string(),
        );
    }

    let root = skills_root(&state);
    let lock = skills::storage::skill_lock(&root, &name);
    let _guard = lock.lock().await;
    if db::get_skill(&state.pool, &name)
        .await
        .ok()
        .flatten()
        .is_none()
    {
        return error_response(StatusCode::NOT_FOUND, "not_found", "Skill not found");
    }
    let total = match skills::storage::skill_total_size_after_replacements(
        &root,
        &name,
        &[(&rel_path, &content)],
    ) {
        Ok(total) => total,
        Err(e) => return storage_error(e),
    };
    if let Some(resp) = check_size_cap(&state, total) {
        return resp;
    }
    let snapshot = match SkillSnapshot::capture(&root, &name) {
        Ok(snapshot) => snapshot,
        Err(e) => return storage_error(e.into()),
    };
    if let Err(e) = skills::storage::write_supporting_file(&root, &name, &rel_path, &content) {
        return rollback_response(&root, &name, &snapshot, storage_error(e));
    }
    if let Err(resp) = enforce_size_cap(&state, &name).await {
        return rollback_response(&root, &name, &snapshot, resp);
    }

    StatusCode::CREATED.into_response()
}

pub(super) async fn delete_supporting_file(
    State(state): State<AppState>,
    Path((name, file_path)): Path<(String, String)>,
) -> Response {
    if let Some(r) = enforce_enabled(&state) {
        return r;
    }
    if let Err(e) = skills::validate::validate_supporting_file_path(&file_path) {
        return error_response(StatusCode::BAD_REQUEST, "invalid_file_path", &e.to_string());
    }
    let root = skills_root(&state);
    let lock = skills::storage::skill_lock(&root, &name);
    let _guard = lock.lock().await;
    match skills::storage::delete_supporting_file(&root, &name, &file_path) {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => storage_error(e),
    }
}

fn check_size_cap(state: &AppState, total: u64) -> Option<Response> {
    let cap = state.config.skills.max_skill_size_bytes;
    if total > cap {
        return Some(error_response(
            StatusCode::PAYLOAD_TOO_LARGE,
            "skill_too_large",
            &format!("Skill is {total} bytes, exceeds max_skill_size_bytes={cap}"),
        ));
    }
    None
}

fn rollback_response(
    root: &FsPath,
    name: &str,
    snapshot: &SkillSnapshot,
    response: Response,
) -> Response {
    match snapshot.restore(root, name) {
        Ok(()) => response,
        Err(error) => error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "rollback_failed",
            &format!(
                "Mutation failed ({}); failed to restore skill: {error}",
                response.status()
            ),
        ),
    }
}
