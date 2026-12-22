//! Copy a catalog skill under a new name: same SKILL.md body and supporting
//! files, fresh provenance, and the name claimed in the catalog before the
//! copy is published.

use super::models::SaturnSidecar;
use super::storage::{self, SkillSnapshot, StorageError};
use super::{index, parser, validate};
use crate::db::{self, Skill, SqlitePool};
use std::path::{Path, PathBuf};
use thiserror::Error;

/// One copy of `source` as `name`.
pub struct ForkRequest<'a> {
    pub source: &'a str,
    pub name: &'a str,
    /// Agent recorded as the copy's owner; `None` is an operator copy.
    pub owner: Option<&'a str>,
    /// Canvas the copy's catalog row is stamped with.
    pub canvas_id: &'a str,
    pub allowed_extensions: &'a [String],
    pub max_size_bytes: u64,
}

#[derive(Debug, Error)]
pub enum ForkError {
    #[error(transparent)]
    InvalidName(validate::ValidationError),
    #[error("skill `{0}` not found")]
    SourceNotFound(String),
    #[error("skill `{name}` is malformed: {error}")]
    SourceMalformed {
        name: String,
        error: parser::ParseError,
    },
    /// The copy breaks this canvas's skill rules (frontmatter, file paths or
    /// extensions), which may be stricter than the source's canvas.
    #[error(transparent)]
    Invalid(validate::ValidationError),
    #[error("skill is {actual} bytes, exceeds max_skill_size_bytes={cap}")]
    TooLarge { actual: u64, cap: u64 },
    #[error("skill name `{0}` already exists")]
    NameTaken(String),
    #[error("database error: {0}")]
    Db(#[from] sqlx::Error),
    #[error("storage error: {error}{}", release_failure(.release))]
    Storage {
        error: StorageError,
        /// Set when giving back the claimed name also failed.
        release: Option<sqlx::Error>,
    },
}

fn release_failure(release: &Option<sqlx::Error>) -> String {
    release
        .as_ref()
        .map(|e| format!("; additionally failed to release its name: {e}"))
        .unwrap_or_default()
}

impl From<StorageError> for ForkError {
    fn from(error: StorageError) -> Self {
        Self::Storage {
            error,
            release: None,
        }
    }
}

/// Copy `request.source` to `request.name` and index it. Nothing is published
/// unless the name is claimed; a failed write gives the claim back.
pub async fn fork_skill(
    pool: &SqlitePool,
    root: &Path,
    request: &ForkRequest<'_>,
) -> Result<Skill, ForkError> {
    validate::validate_skill_name(request.name).map_err(ForkError::InvalidName)?;
    if validate::validate_skill_name(request.source).is_err() {
        return Err(ForkError::SourceNotFound(request.source.to_string()));
    }
    storage::ensure_root(root)?;
    let files = read_source(pool, root, request.source).await?;

    let mut skill_md = None;
    let mut supporting = Vec::new();
    for (path, content) in files {
        if path == Path::new("SKILL.md") {
            skill_md = Some(content);
        } else if path != Path::new("_saturn.yaml") {
            supporting.push((path, content));
        }
    }
    let skill_md = skill_md.ok_or_else(|| ForkError::SourceNotFound(request.source.to_string()))?;
    let mut parsed =
        parser::parse_skill_md(&String::from_utf8_lossy(&skill_md)).map_err(|error| {
            ForkError::SourceMalformed {
                name: request.source.to_string(),
                error,
            }
        })?;
    parsed.frontmatter.name = Some(request.name.to_string());
    validate::validate_frontmatter(&parsed.frontmatter, Some(request.name))
        .map_err(ForkError::Invalid)?;
    for (path, _) in &supporting {
        let path = path.to_string_lossy();
        validate::validate_supporting_file_path(&path).map_err(ForkError::Invalid)?;
        validate::validate_file_extension(&path, request.allowed_extensions)
            .map_err(ForkError::Invalid)?;
    }

    let now = chrono::Utc::now().timestamp();
    let sidecar = SaturnSidecar {
        created_by_agent_id: request.owner.map(str::to_string),
        created_at: now,
        updated_at: now,
        forked_from: Some(request.source.to_string()),
    };
    let mut files = vec![
        (
            PathBuf::from("SKILL.md"),
            storage::render_skill_md(&parsed.frontmatter, &parsed.body)?.into_bytes(),
        ),
        (
            PathBuf::from("_saturn.yaml"),
            serde_norway::to_string(&sidecar)
                .map_err(StorageError::from)?
                .into_bytes(),
        ),
    ];
    files.extend(supporting);
    let actual = files
        .iter()
        .map(|(_, content)| content.len() as u64)
        .fold(0, u64::saturating_add);
    if actual > request.max_size_bytes {
        return Err(ForkError::TooLarge {
            actual,
            cap: request.max_size_bytes,
        });
    }

    let lock = storage::skill_lock(root, request.name);
    let _guard = lock.lock().await;
    let row = index::skill_row_from_parts(
        request.name,
        &parsed.frontmatter,
        &sidecar,
        request.name,
        now,
    );
    if !db::claim_skill(pool, &row, request.canvas_id).await? {
        return Err(ForkError::NameTaken(request.name.to_string()));
    }
    if let Err(error) = storage::write_new_skill_files_atomically(root, request.name, &files) {
        let release = db::release_skill_claim(pool, &row, request.canvas_id)
            .await
            .err();
        return Err(match (error, release) {
            (StorageError::AlreadyExists { .. }, None) => {
                ForkError::NameTaken(request.name.to_string())
            }
            (error, release) => ForkError::Storage { error, release },
        });
    }
    Ok(row)
}

/// Every file of an indexed skill, read under its lock. The lock is released
/// before the copy takes its own, so opposing forks cannot deadlock.
async fn read_source(
    pool: &SqlitePool,
    root: &Path,
    source: &str,
) -> Result<Vec<(PathBuf, Vec<u8>)>, ForkError> {
    let lock = storage::skill_lock(root, source);
    let _guard = lock.lock().await;
    if db::get_skill(pool, source).await?.is_none() {
        return Err(ForkError::SourceNotFound(source.to_string()));
    }
    match SkillSnapshot::capture(root, source) {
        Ok(snapshot) => Ok(snapshot.into_files()),
        // An index row whose directory is gone has nothing to copy.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            Err(ForkError::SourceNotFound(source.to_string()))
        }
        Err(error) => Err(StorageError::from(error).into()),
    }
}
