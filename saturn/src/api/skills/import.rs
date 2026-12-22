use super::crud::{claim_and_write, skill_name_taken};
use super::{
    check_file, check_size, invalid_frontmatter, require_enabled, skills_root, SkillSummary,
};
use crate::api::{ApiError, AppState};
use crate::db;
use crate::skills::{self, models::SaturnSidecar, storage::StorageError};
use axum::extract::{Multipart, State};
use axum::http::StatusCode;
use axum::Json;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

type Files = Vec<(PathBuf, Vec<u8>)>;

struct PreparedImport {
    name: String,
    frontmatter: skills::models::Frontmatter,
    sidecar: SaturnSidecar,
    files: Files,
}

fn parse_imported(skill_md: &[u8]) -> Result<skills::models::ParsedSkill, ApiError> {
    skills::parser::parse_skill_md(&String::from_utf8_lossy(skill_md))
        .map_err(|e| ApiError::bad_request("parse_error", format!("SKILL.md parse failed: {e}")))
}

/// The skill name and files of an import sent as separate file parts.
fn files_from_parts(mut parts: Vec<(String, Vec<u8>)>) -> Result<(String, Files), ApiError> {
    let skill_md = parts
        .iter()
        .position(|(name, _)| name.eq_ignore_ascii_case("SKILL.md"))
        .ok_or_else(|| {
            ApiError::bad_request(
                "missing_skill_md",
                "Multipart import requires a SKILL.md part",
            )
        })?;
    let (_, skill_md) = parts.remove(skill_md);
    let name = parse_imported(&skill_md)?.frontmatter.name;
    let now = chrono::Utc::now().timestamp();
    let sidecar = SaturnSidecar {
        created_by_agent_id: None,
        created_at: now,
        updated_at: now,
        ..Default::default()
    };
    let sidecar_yaml = serde_norway::to_string(&sidecar).map_err(StorageError::from)?;
    let mut files = vec![
        (PathBuf::from("SKILL.md"), skill_md),
        (PathBuf::from("_saturn.yaml"), sidecar_yaml.into_bytes()),
    ];
    files.extend(
        parts
            .into_iter()
            .map(|(path, content)| (PathBuf::from(path), content)),
    );
    Ok((name.unwrap_or_default(), files))
}

fn prepare_import(
    state: &AppState,
    name: String,
    files: Files,
) -> Result<PreparedImport, ApiError> {
    skills::validate::validate_skill_name(&name)
        .map_err(|e| ApiError::bad_request("invalid_name", e.to_string()))?;
    let find = |wanted: &str| {
        files
            .iter()
            .rev()
            .find(|(path, _)| path == Path::new(wanted))
            .map(|(_, content)| content)
    };
    let skill_md = find("SKILL.md").ok_or_else(|| {
        ApiError::bad_request("missing_skill_md", "Import requires a SKILL.md file")
    })?;
    let parsed = parse_imported(skill_md)?;
    skills::validate::validate_frontmatter(&parsed.frontmatter, Some(&name))
        .map_err(invalid_frontmatter)?;
    for (path, _) in &files {
        if path != Path::new("SKILL.md") && path != Path::new("_saturn.yaml") {
            check_file(
                state,
                &path.to_string_lossy(),
                skills::validate::validate_file_path,
            )?;
        }
    }
    let sidecar = find("_saturn.yaml")
        .and_then(|content| serde_norway::from_slice(content).ok())
        .unwrap_or_default();
    Ok(PreparedImport {
        name,
        frontmatter: parsed.frontmatter,
        sidecar,
        files,
    })
}

pub(super) async fn import_skill(
    State(state): State<AppState>,
    mut multipart: Multipart,
) -> Result<(StatusCode, Json<SkillSummary>), ApiError> {
    require_enabled(&state)?;
    let root = skills_root(&state);
    skills::storage::ensure_root(&root)?;

    let mut archive: Option<(String, Vec<u8>)> = None;
    let mut parts: Vec<(String, Vec<u8>)> = Vec::new();
    while let Some(field) = multipart.next_field().await.map_err(|error| {
        ApiError::bad_request(
            "multipart_error",
            format!("Failed to parse multipart: {error}"),
        )
    })? {
        let field_name = field.name().unwrap_or("").to_string();
        let filename = field.file_name().unwrap_or("").to_string();
        let bytes = field
            .bytes()
            .await
            .map_err(|error| {
                ApiError::bad_request(
                    "read_error",
                    format!("Failed to read field {field_name}: {error}"),
                )
            })?
            .to_vec();
        if field_name == "archive" || filename.ends_with(".tar.gz") || filename.ends_with(".tgz") {
            archive = Some((filename, bytes));
        } else {
            let name = if filename.is_empty() {
                field_name
            } else {
                filename
            };
            parts.push((name, bytes));
        }
    }

    let (name, files) = if let Some((filename, bytes)) = archive {
        if filename.ends_with(".zip") {
            return Err(ApiError::new(
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "zip_not_supported",
                ".zip imports not supported yet; package as .tar.gz instead",
            ));
        }
        let archive =
            skills::storage::prepare_tar_gz(&bytes, state.config.skills.max_skill_size_bytes)?;
        (archive.name, archive.files)
    } else if !parts.is_empty() {
        files_from_parts(parts)?
    } else {
        return Err(ApiError::bad_request(
            "no_input",
            "Import requires either an `archive` field (.tar.gz) or one or more file parts including SKILL.md",
        ));
    };

    let lock = skills::storage::skill_lock(&root, &name);
    let _guard = lock.lock().await;
    let prepared = prepare_import(&state, name, files)?;
    let final_files: BTreeMap<_, _> = prepared.files.iter().map(|(p, c)| (p, c)).collect();
    let total = final_files.values().fold(0_u64, |total, content| {
        total.saturating_add(content.len() as u64)
    });
    check_size(&state, &prepared.name, total)?;
    if db::get_skill(&state.pool, &prepared.name).await?.is_some() {
        return Err(skill_name_taken());
    }
    let row = skills::index::skill_row_from_parts(
        &prepared.name,
        &prepared.frontmatter,
        &prepared.sidecar,
        &prepared.name,
        chrono::Utc::now().timestamp(),
    );
    claim_and_write(&state, &root, &row, &prepared.files).await?;
    Ok((StatusCode::CREATED, Json(SkillSummary::from(&row))))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_parts_keep_every_file_and_take_the_name_from_skill_md() {
        let skill_md = b"---\nname: demo\ndescription: d\n---\nbody\n";
        let part = |name: &str, content: &[u8]| (name.to_string(), content.to_vec());
        let (name, files) = files_from_parts(vec![
            part("a.md", b"first"),
            part("skill.md", skill_md),
            part("scripts/b.py", b"second"),
        ])
        .unwrap();
        assert_eq!(name, "demo");
        let mut files: BTreeMap<_, _> = files.into_iter().collect();
        assert!(files.remove(Path::new("_saturn.yaml")).is_some());
        let expected = [
            ("SKILL.md", skill_md.as_slice()),
            ("a.md", b"first"),
            ("scripts/b.py", b"second"),
        ];
        let expected = expected.map(|(path, content)| (PathBuf::from(path), content.to_vec()));
        assert_eq!(files, BTreeMap::from(expected));

        for (parts, code) in [
            (vec![part("a.md", b"x")], "missing_skill_md"),
            (vec![part("SKILL.md", b"no frontmatter")], "parse_error"),
        ] {
            assert_eq!(files_from_parts(parts).unwrap_err().code, code);
        }
    }
}
