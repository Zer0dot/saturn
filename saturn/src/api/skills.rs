//! REST endpoints for the skill system. Phase 1 — storage + scaffolding;
//! agent tools (`use_skill`, `create_skill`, …) ship in Phase 2.
//!
//! All routes session-gated by the parent router. Skills are global on the
//! canvas — any authenticated user can read/write any skill (operator
//! override). Per-agent ACL enforcement comes in Phase 3 with the agent
//! tools; the REST surface is intentionally operator-omnipotent.

use super::{error_response, AppState};
use crate::db::{self, Skill};
use crate::events::{self, SystemEvent};
use crate::skills::{self, models::SaturnSidecar};
use axum::body::Body;
use axum::extract::{Multipart, Path, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::Engine;
use serde::Deserialize;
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
        }
    }
}

async fn list_skills(State(state): State<AppState>) -> Response {
    if let Some(r) = enforce_enabled(&state) {
        return r;
    }
    let skills = match db::list_skills(&state.pool).await {
        Ok(s) => s,
        Err(e) => return db_error(e),
    };
    let summaries: Vec<SkillSummary> = skills.iter().map(SkillSummary::from).collect();
    (StatusCode::OK, Json(summaries)).into_response()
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

async fn get_skill(State(state): State<AppState>, Path(name): Path<String>) -> Response {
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
    let detail = SkillDetail {
        summary: SkillSummary::from(&row),
        body: parsed.body,
        frontmatter,
        files,
    };
    (StatusCode::OK, Json(detail)).into_response()
}

#[derive(Deserialize)]
struct CreateSkillRequest {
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
    /// Optional supporting files (path + base64 content). Per-file size +
    /// extension validated against `config.skills`.
    #[serde(default)]
    files: Vec<CreateSkillFile>,
}

#[derive(Deserialize)]
struct CreateSkillFile {
    path: String,
    /// Base64-encoded content. Avoids JSON-escaping issues for binary or
    /// markdown-with-frontmatter supporting files.
    content_base64: String,
}

async fn create_skill(
    State(state): State<AppState>,
    Json(req): Json<CreateSkillRequest>,
) -> Response {
    if let Some(r) = enforce_enabled(&state) {
        return r;
    }
    // Validate name and frontmatter shape up front so we never touch disk
    // with bad input.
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

    // Refuse pre-existing name (use PUT for update).
    if db::get_skill(&state.pool, &req.name)
        .await
        .ok()
        .flatten()
        .is_some()
    {
        return error_response(
            StatusCode::CONFLICT,
            "skill_exists",
            "Skill with this name already exists; use PUT /skills/{name} to update",
        );
    }

    let now = chrono::Utc::now().timestamp();
    let sidecar = SaturnSidecar {
        created_by_agent_id: None, // REST creators are operators, not agents
        created_at: now,
        updated_at: now,
    };

    if let Err(e) = skills::storage::write_skill(&root, &req.name, &fm, &req.body, &sidecar, false)
    {
        return storage_error(e);
    }

    // Write supporting files (each validated for extension + path safety).
    for f in &req.files {
        if let Err(e) = skills::validate::validate_file_path(&f.path) {
            let _ = skills::storage::soft_delete_skill(&root, &req.name);
            return error_response(StatusCode::BAD_REQUEST, "invalid_file_path", &e.to_string());
        }
        if let Err(e) = skills::validate::validate_file_extension(
            &f.path,
            &state.config.skills.allowed_file_extensions,
        ) {
            let _ = skills::storage::soft_delete_skill(&root, &req.name);
            return error_response(
                StatusCode::BAD_REQUEST,
                "file_extension_denied",
                &e.to_string(),
            );
        }
        let content = match base64::engine::general_purpose::STANDARD.decode(&f.content_base64) {
            Ok(b) => b,
            Err(e) => {
                let _ = skills::storage::soft_delete_skill(&root, &req.name);
                return error_response(
                    StatusCode::BAD_REQUEST,
                    "invalid_base64",
                    &format!("file {}: {}", f.path, e),
                );
            }
        };
        if let Err(e) = skills::storage::write_supporting_file(&root, &req.name, &f.path, &content)
        {
            let _ = skills::storage::soft_delete_skill(&root, &req.name);
            return storage_error(e);
        }
    }

    // Size cap.
    if let Err(resp) = enforce_size_cap(&state, &req.name).await {
        let _ = skills::storage::soft_delete_skill(&root, &req.name);
        return resp;
    }

    let skill_row = skills::index::skill_row_from_parts(&req.name, &fm, &sidecar, &req.name, now);
    if let Err(e) = db::upsert_skill(&state.pool, &skill_row).await {
        let _ = skills::storage::soft_delete_skill(&root, &req.name);
        return db_error(e);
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

#[derive(Deserialize)]
struct UpdateSkillRequest {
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

async fn update_skill(
    State(state): State<AppState>,
    Path(name): Path<String>,
    Json(req): Json<UpdateSkillRequest>,
) -> Response {
    if let Some(r) = enforce_enabled(&state) {
        return r;
    }
    let existing_row = match db::get_skill(&state.pool, &name).await {
        Ok(Some(s)) => s,
        Ok(None) => return error_response(StatusCode::NOT_FOUND, "not_found", "Skill not found"),
        Err(e) => return db_error(e),
    };

    let root = skills_root(&state);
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
        });
    sidecar.updated_at = chrono::Utc::now().timestamp();

    if let Err(e) = skills::storage::write_skill(
        &root,
        &name,
        &parsed.frontmatter,
        &parsed.body,
        &sidecar,
        true,
    ) {
        return storage_error(e);
    }

    if let Err(resp) = enforce_size_cap(&state, &name).await {
        return resp;
    }

    let updated = skills::index::skill_row_from_parts(
        &name,
        &parsed.frontmatter,
        &sidecar,
        &name,
        sidecar.updated_at,
    );
    if let Err(e) = db::upsert_skill(&state.pool, &updated).await {
        return db_error(e);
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

async fn delete_skill(State(state): State<AppState>, Path(name): Path<String>) -> Response {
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
    // Soft-delete moves to _archived/ — directory must move BEFORE the
    // DB row drops so the "if it's in the DB, it exists on disk" invariant
    // holds throughout.
    let archived = match skills::storage::soft_delete_skill(&root, &name) {
        Ok(p) => p,
        Err(e) => return storage_error(e),
    };
    if let Err(e) = db::delete_skill(&state.pool, &name).await {
        // DB drop failed; best-effort restore from _archived/ would leave us
        // in an awkward partial state. Log and surface — operator can
        // manually move the dir back if needed.
        return error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "delete_index_failed",
            &format!(
                "Filesystem moved to {} but DB delete failed: {}",
                archived.display(),
                e
            ),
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

async fn export_skill(State(state): State<AppState>, Path(name): Path<String>) -> Response {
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

/// Validate a just-unpacked skill the same way the multipart import + POST
/// paths do — `unpack_tar_gz` enforces structure only. Returns the error
/// Response to send; the caller soft-deletes the unpacked dir on `Err`.
///
/// `Err` is `Response` (heavy because it carries a `Body`) — boxing it would
/// cost an alloc per error path without removing the underlying Response
/// weight; the API-layer pattern is consistent across the module.
#[allow(clippy::result_large_err)]
fn validate_unpacked_skill(
    state: &AppState,
    root: &std::path::Path,
    name: &str,
) -> Result<(), Response> {
    if let Err(e) = skills::validate::validate_skill_name(name) {
        return Err(error_response(
            StatusCode::BAD_REQUEST,
            "invalid_name",
            &e.to_string(),
        ));
    }
    let raw = skills::storage::read_skill_md(root, name).map_err(storage_error)?;
    let parsed = skills::parser::parse_skill_md(&raw).map_err(|e| {
        error_response(
            StatusCode::BAD_REQUEST,
            "parse_error",
            &format!("SKILL.md parse failed: {}", e),
        )
    })?;
    if let Err(e) = skills::validate::validate_frontmatter(&parsed.frontmatter, Some(name)) {
        return Err(error_response(
            StatusCode::BAD_REQUEST,
            "invalid_frontmatter",
            &e.to_string(),
        ));
    }
    let files = skills::storage::list_supporting_files(root, name).map_err(storage_error)?;
    for (rel, _) in &files {
        if let Err(e) = skills::validate::validate_file_extension(
            rel,
            &state.config.skills.allowed_file_extensions,
        ) {
            return Err(error_response(
                StatusCode::BAD_REQUEST,
                "file_extension_denied",
                &e.to_string(),
            ));
        }
    }
    Ok(())
}

async fn import_skill(State(state): State<AppState>, mut multipart: Multipart) -> Response {
    if let Some(r) = enforce_enabled(&state) {
        return r;
    }
    let root = skills_root(&state);
    if let Err(e) = skills::storage::ensure_root(&root) {
        return storage_error(e);
    }

    // Read all parts. Caller can send either a single `archive` field
    // containing .tar.gz / .zip, OR multiple file fields (SKILL.md + others)
    // where one is named SKILL.md / SKILL.MD case-insensitively.
    let mut archive: Option<(String, Vec<u8>)> = None;
    let mut parts: Vec<(String, Vec<u8>)> = Vec::new();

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
        let field_name = field.name().unwrap_or("").to_string();
        let filename = field.file_name().unwrap_or("").to_string();
        let bytes = match field.bytes().await {
            Ok(b) => b.to_vec(),
            Err(e) => {
                return error_response(
                    StatusCode::BAD_REQUEST,
                    "read_error",
                    &format!("Failed to read field {}: {}", field_name, e),
                );
            }
        };
        if field_name == "archive" || filename.ends_with(".tar.gz") || filename.ends_with(".tgz") {
            archive = Some((filename, bytes));
        } else {
            parts.push((
                if filename.is_empty() {
                    field_name
                } else {
                    filename
                },
                bytes,
            ));
        }
    }

    let skill_name = if let Some((fname, bytes)) = archive {
        if fname.ends_with(".zip") {
            // v1: zip imports out of scope — only .tar.gz today
            // (Anthropic ships skills as directories; tarballing is the
            // natural shape). Wire up zip in a follow-up phase if browser
            // packagers actually produce .zip in the wild.
            return error_response(
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "zip_not_supported",
                ".zip imports not supported yet; package as .tar.gz instead",
            );
        }
        // `unpack_tar_gz` checks STRUCTURE only (single top dir, SKILL.md
        // present, no traversal, size budget, file/dir entries). Run the same
        // name / frontmatter / extension gauntlet the multipart path enforces —
        // otherwise a crafted tarball lands a skill with an invalid name, a
        // name≠dir mismatch, an oversized/angle-bracket description, or a
        // disallowed file type. Roll the unpacked dir back on any failure.
        match skills::storage::unpack_tar_gz(
            &root,
            &bytes,
            state.config.skills.max_skill_size_bytes,
        ) {
            Ok(n) => {
                if let Err(resp) = validate_unpacked_skill(&state, &root, &n) {
                    let _ = skills::storage::soft_delete_skill(&root, &n);
                    return resp;
                }
                n
            }
            Err(e) => return storage_error(e),
        }
    } else if !parts.is_empty() {
        // Multi-part path: locate SKILL.md, derive name from frontmatter.
        let skill_md_idx = parts.iter().position(|(n, _)| {
            n.eq_ignore_ascii_case("SKILL.md") || n.eq_ignore_ascii_case("skill.md")
        });
        let skill_md_idx = match skill_md_idx {
            Some(i) => i,
            None => {
                return error_response(
                    StatusCode::BAD_REQUEST,
                    "missing_skill_md",
                    "Multipart import requires a SKILL.md part",
                );
            }
        };
        let (_, skill_md_bytes) = &parts[skill_md_idx];
        let md_str = String::from_utf8_lossy(skill_md_bytes).to_string();
        let parsed = match skills::parser::parse_skill_md(&md_str) {
            Ok(p) => p,
            Err(e) => {
                return error_response(
                    StatusCode::BAD_REQUEST,
                    "parse_error",
                    &format!("SKILL.md parse failed: {}", e),
                );
            }
        };
        let name = parsed.frontmatter.name.clone().unwrap_or_default();
        if let Err(e) = skills::validate::validate_skill_name(&name) {
            return error_response(StatusCode::BAD_REQUEST, "invalid_name", &e.to_string());
        }
        if let Err(e) = skills::validate::validate_frontmatter(&parsed.frontmatter, Some(&name)) {
            return error_response(
                StatusCode::BAD_REQUEST,
                "invalid_frontmatter",
                &e.to_string(),
            );
        }

        // Write SKILL.md + sidecar.
        let now = chrono::Utc::now().timestamp();
        let sidecar = SaturnSidecar {
            created_by_agent_id: None,
            created_at: now,
            updated_at: now,
        };
        if let Err(e) = skills::storage::write_skill(
            &root,
            &name,
            &parsed.frontmatter,
            &parsed.body,
            &sidecar,
            false,
        ) {
            return storage_error(e);
        }
        // Write supporting files.
        for (idx, (fname, bytes)) in parts.iter().enumerate() {
            if idx == skill_md_idx {
                continue;
            }
            if let Err(e) = skills::validate::validate_file_path(fname) {
                let _ = skills::storage::soft_delete_skill(&root, &name);
                return error_response(
                    StatusCode::BAD_REQUEST,
                    "invalid_file_path",
                    &e.to_string(),
                );
            }
            if let Err(e) = skills::validate::validate_file_extension(
                fname,
                &state.config.skills.allowed_file_extensions,
            ) {
                let _ = skills::storage::soft_delete_skill(&root, &name);
                return error_response(
                    StatusCode::BAD_REQUEST,
                    "file_extension_denied",
                    &e.to_string(),
                );
            }
            if let Err(e) = skills::storage::write_supporting_file(&root, &name, fname, bytes) {
                let _ = skills::storage::soft_delete_skill(&root, &name);
                return storage_error(e);
            }
        }
        name
    } else {
        return error_response(
            StatusCode::BAD_REQUEST,
            "no_input",
            "Import requires either an `archive` field (.tar.gz) or one or more file parts including SKILL.md",
        );
    };

    if let Err(resp) = enforce_size_cap(&state, &skill_name).await {
        let _ = skills::storage::soft_delete_skill(&root, &skill_name);
        return resp;
    }

    // Index the new skill.
    let raw = match skills::storage::read_skill_md(&root, &skill_name) {
        Ok(s) => s,
        Err(e) => return storage_error(e),
    };
    let parsed = match skills::parser::parse_skill_md(&raw) {
        Ok(p) => p,
        Err(e) => {
            return error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "parse_error",
                &format!("Post-write SKILL.md parse failed: {}", e),
            );
        }
    };
    let sidecar = skills::storage::read_sidecar(&root, &skill_name)
        .ok()
        .flatten()
        .unwrap_or_default();
    let row = skills::index::skill_row_from_parts(
        &skill_name,
        &parsed.frontmatter,
        &sidecar,
        &skill_name,
        chrono::Utc::now().timestamp(),
    );
    if let Err(e) = db::upsert_skill(&state.pool, &row).await {
        return db_error(e);
    }
    events::emit(
        &state.events,
        SystemEvent::SkillCreated {
            agent_id: None,
            skill_name: skill_name.clone(),
        },
    );
    (StatusCode::CREATED, Json(SkillSummary::from(&row))).into_response()
}

async fn add_supporting_file(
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

    if let Err(e) = skills::validate::validate_file_path(&rel_path) {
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
    if let Err(e) = skills::storage::write_supporting_file(&root, &name, &rel_path, &content) {
        return storage_error(e);
    }

    if let Err(resp) = enforce_size_cap(&state, &name).await {
        let _ = skills::storage::delete_supporting_file(&root, &name, &rel_path);
        return resp;
    }

    StatusCode::CREATED.into_response()
}

async fn get_supporting_file(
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

async fn delete_supporting_file(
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
    match skills::storage::delete_supporting_file(&root, &name, &file_path) {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => storage_error(e),
    }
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
