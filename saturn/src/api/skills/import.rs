use super::{
    db_error, enforce_enabled, enforce_size_cap, skills_root, storage_error, SkillSummary,
};
use crate::api::{error_response, AppState};
use crate::db;
use crate::events::{self, SystemEvent};
use crate::skills::{self, models::SaturnSidecar};
use axum::extract::{Multipart, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;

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

pub(super) async fn import_skill(
    State(state): State<AppState>,
    mut multipart: Multipart,
) -> Response {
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
