use super::{db_error, enforce_enabled, skills_root, storage_error, SkillSummary};
use crate::api::{error_response, AppState};
use crate::db;
use crate::events::{self, SystemEvent};
use crate::skills::{self, models::SaturnSidecar};
use axum::extract::{Multipart, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use std::collections::BTreeMap;
use std::path::PathBuf;

struct PreparedImport {
    name: String,
    frontmatter: skills::models::Frontmatter,
    sidecar: SaturnSidecar,
    files: Vec<(PathBuf, Vec<u8>)>,
}

#[allow(clippy::result_large_err)]
fn validate_import_files(state: &AppState, files: &[(PathBuf, Vec<u8>)]) -> Result<(), Response> {
    for (path, _) in files {
        if path == std::path::Path::new("SKILL.md") || path == std::path::Path::new("_saturn.yaml")
        {
            continue;
        }
        let path = path.to_string_lossy();
        if let Err(e) = skills::validate::validate_file_path(&path) {
            return Err(error_response(
                StatusCode::BAD_REQUEST,
                "invalid_file_path",
                &e.to_string(),
            ));
        }
        if let Err(e) = skills::validate::validate_file_extension(
            &path,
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

#[allow(clippy::result_large_err)]
fn prepare_import(
    state: &AppState,
    name: String,
    files: Vec<(PathBuf, Vec<u8>)>,
) -> Result<PreparedImport, Response> {
    if let Err(e) = skills::validate::validate_skill_name(&name) {
        return Err(error_response(
            StatusCode::BAD_REQUEST,
            "invalid_name",
            &e.to_string(),
        ));
    }
    let skill_md = files
        .iter()
        .rev()
        .find(|(path, _)| path == std::path::Path::new("SKILL.md"))
        .map(|(_, content)| content)
        .ok_or_else(|| {
            error_response(
                StatusCode::BAD_REQUEST,
                "missing_skill_md",
                "Import requires a SKILL.md file",
            )
        })?;
    let skill_md = String::from_utf8_lossy(skill_md);
    let parsed = skills::parser::parse_skill_md(&skill_md).map_err(|e| {
        error_response(
            StatusCode::BAD_REQUEST,
            "parse_error",
            &format!("SKILL.md parse failed: {e}"),
        )
    })?;
    if let Err(e) = skills::validate::validate_frontmatter(&parsed.frontmatter, Some(&name)) {
        return Err(error_response(
            StatusCode::BAD_REQUEST,
            "invalid_frontmatter",
            &e.to_string(),
        ));
    }
    validate_import_files(state, &files)?;
    let sidecar = files
        .iter()
        .rev()
        .find(|(path, _)| path == std::path::Path::new("_saturn.yaml"))
        .and_then(|(_, content)| serde_norway::from_slice(content).ok())
        .unwrap_or_default();
    Ok(PreparedImport {
        name,
        frontmatter: parsed.frontmatter,
        sidecar,
        files,
    })
}

#[allow(clippy::result_large_err)]
fn enforce_prepared_size_cap(state: &AppState, import: &PreparedImport) -> Result<(), Response> {
    let mut final_files = BTreeMap::new();
    for (path, content) in &import.files {
        final_files.insert(path, content);
    }
    let actual: u64 = final_files.values().fold(0_u64, |total, content| {
        total.saturating_add(content.len() as u64)
    });
    let cap = state.config.skills.max_skill_size_bytes;
    if actual > cap {
        return Err(error_response(
            StatusCode::PAYLOAD_TOO_LARGE,
            "skill_too_large",
            &format!(
                "Skill `{}` is {actual} bytes, exceeds max_skill_size_bytes={cap}",
                import.name
            ),
        ));
    }
    Ok(())
}

fn multipart_error(message: impl std::fmt::Display) -> Response {
    error_response(
        StatusCode::BAD_REQUEST,
        "multipart_error",
        &message.to_string(),
    )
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

    let mut archive: Option<(String, Vec<u8>)> = None;
    let mut parts: Vec<(String, Vec<u8>)> = Vec::new();
    while let Some(field) = match multipart.next_field().await {
        Ok(field) => field,
        Err(error) => return multipart_error(format!("Failed to parse multipart: {error}")),
    } {
        let field_name = field.name().unwrap_or("").to_string();
        let filename = field.file_name().unwrap_or("").to_string();
        let bytes = match field.bytes().await {
            Ok(bytes) => bytes.to_vec(),
            Err(error) => {
                return error_response(
                    StatusCode::BAD_REQUEST,
                    "read_error",
                    &format!("Failed to read field {field_name}: {error}"),
                )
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

    let (name, files) = if let Some((filename, bytes)) = archive {
        if filename.ends_with(".zip") {
            return error_response(
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "zip_not_supported",
                ".zip imports not supported yet; package as .tar.gz instead",
            );
        }
        let archive =
            match skills::storage::prepare_tar_gz(&bytes, state.config.skills.max_skill_size_bytes)
            {
                Ok(archive) => archive,
                Err(error) => return storage_error(error),
            };
        (archive.name, archive.files)
    } else if !parts.is_empty() {
        let skill_md = match parts
            .iter()
            .position(|(name, _)| name.eq_ignore_ascii_case("SKILL.md"))
        {
            Some(index) => index,
            None => {
                return error_response(
                    StatusCode::BAD_REQUEST,
                    "missing_skill_md",
                    "Multipart import requires a SKILL.md part",
                )
            }
        };
        let parsed =
            match skills::parser::parse_skill_md(&String::from_utf8_lossy(&parts[skill_md].1)) {
                Ok(parsed) => parsed,
                Err(error) => {
                    return error_response(
                        StatusCode::BAD_REQUEST,
                        "parse_error",
                        &format!("SKILL.md parse failed: {error}"),
                    )
                }
            };
        let name = parsed.frontmatter.name.clone().unwrap_or_default();
        let now = chrono::Utc::now().timestamp();
        let sidecar = SaturnSidecar {
            created_by_agent_id: None,
            created_at: now,
            updated_at: now,
            ..Default::default()
        };
        let mut files = vec![
            (PathBuf::from("SKILL.md"), parts[skill_md].1.clone()),
            (
                PathBuf::from("_saturn.yaml"),
                match serde_norway::to_string(&sidecar) {
                    Ok(serialized) => serialized.into_bytes(),
                    Err(error) => return storage_error(error.into()),
                },
            ),
        ];
        files.extend(
            parts
                .into_iter()
                .enumerate()
                .filter(|(index, _)| *index != skill_md)
                .map(|(_, (path, content))| (PathBuf::from(path), content)),
        );
        (name, files)
    } else {
        return error_response(
            StatusCode::BAD_REQUEST,
            "no_input",
            "Import requires either an `archive` field (.tar.gz) or one or more file parts including SKILL.md",
        );
    };

    let lock = skills::storage::skill_lock(&root, &name);
    let _guard = lock.lock().await;
    let prepared = match prepare_import(&state, name, files) {
        Ok(prepared) => prepared,
        Err(response) => return response,
    };
    if let Err(response) = enforce_prepared_size_cap(&state, &prepared) {
        return response;
    }

    match db::get_skill(&state.pool, &prepared.name).await {
        Ok(Some(_)) => return super::crud::skill_name_taken(),
        Ok(None) => {}
        Err(error) => return db_error(error),
    }
    let now = chrono::Utc::now().timestamp();
    let row = skills::index::skill_row_from_parts(
        &prepared.name,
        &prepared.frontmatter,
        &prepared.sidecar,
        &prepared.name,
        now,
    );
    // Claim the catalog name before writing the (possibly shared) skills dir.
    let canvas = &state.config.skills.canvas_id;
    match db::claim_skill(&state.pool, &row, canvas).await {
        Ok(true) => {}
        Ok(false) => return super::crud::skill_name_taken(),
        Err(error) => return db_error(error),
    }
    if let Err(error) =
        skills::storage::write_new_skill_files_atomically(&root, &prepared.name, &prepared.files)
    {
        if let Err(release) = db::release_skill_claim(&state.pool, &row, canvas).await {
            tracing::warn!(skill = %prepared.name, error = %release, "failed to release skill claim");
        }
        return storage_error(error);
    }
    events::emit(
        &state.events,
        SystemEvent::SkillCreated {
            agent_id: None,
            skill_name: prepared.name,
        },
    );
    (StatusCode::CREATED, Json(SkillSummary::from(&row))).into_response()
}
