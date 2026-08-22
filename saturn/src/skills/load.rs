//! Shared load-and-parse path for the skill agent tools.
//!
//! Reconciles "DB row exists but disk is missing/malformed": one place fetches
//! the index row, reads SKILL.md, and parses it. Callers map the typed
//! [`LoadError`] to their own agent-facing text so each tool's error surface
//! stays exactly what it was.

use super::{ownership, parser, storage};
use crate::db::{self, Skill};
use crate::skills::models::ParsedSkill;
use std::path::Path;

/// Distinct failure the load path can hit; callers render their own copy.
pub enum LoadError {
    NotFound,
    Db(sqlx::Error),
    Read(storage::StorageError),
    Malformed(parser::ParseError),
}

/// Fetch the index row, read + parse SKILL.md. Returns the row alongside the
/// parsed disk content so callers reconcile against both.
pub async fn load_parsed(
    pool: &db::SqlitePool,
    root: &Path,
    name: &str,
) -> Result<(Skill, ParsedSkill), LoadError> {
    let skill = match db::get_skill(pool, name).await {
        Ok(Some(s)) => s,
        Ok(None) => return Err(LoadError::NotFound),
        Err(e) => return Err(LoadError::Db(e)),
    };
    let parsed = read_and_parse(root, name)?;
    Ok((skill, parsed))
}

/// Read + parse SKILL.md from disk (the disk half of the load triple), for
/// callers that already hold the index row. Never yields `NotFound`/`Db`.
pub fn read_and_parse(root: &Path, name: &str) -> Result<ParsedSkill, LoadError> {
    let raw = storage::read_skill_md(root, name).map_err(LoadError::Read)?;
    parser::parse_skill_md(&raw).map_err(LoadError::Malformed)
}

/// Outcome of the owner gate shared by `update_skill`/`delete_skill`. `LookupDb`
/// (the fetch) and `OwnershipDb` (the ACL check) stay distinct so callers keep
/// their two separate DB-error strings.
pub enum OwnerGate {
    NotFound,
    LookupDb(sqlx::Error),
    OwnershipDb(sqlx::Error),
    Denied,
    Allowed(Box<Skill>),
}

/// Fetch the skill and apply the edit/delete ACL ([`ownership::can_edit`]).
/// Callers render the not-found / denied copy specific to their verb.
pub async fn load_owner_gated(pool: &db::SqlitePool, name: &str, caller_id: &str) -> OwnerGate {
    let existing = match db::get_skill(pool, name).await {
        Ok(Some(s)) => s,
        Ok(None) => return OwnerGate::NotFound,
        Err(e) => return OwnerGate::LookupDb(e),
    };
    match ownership::can_edit(pool, &existing, caller_id).await {
        Ok(true) => OwnerGate::Allowed(Box::new(existing)),
        Ok(false) => OwnerGate::Denied,
        Err(e) => OwnerGate::OwnershipDb(e),
    }
}

/// One supporting-file spec ({path, content}) validated + written together.
pub struct SupportingFile<'a> {
    pub path: &'a str,
    pub content: &'a str,
}

/// Error from writing supporting files; callers map to their own text.
pub enum SupportingFileError {
    /// A `files[]` entry was missing string `path`/`content`.
    MissingFields,
    Validation(super::validate::ValidationError),
    /// Filesystem write failed; carries the offending path + underlying error.
    Write {
        path: String,
        source: storage::StorageError,
    },
}

/// Validate (path + extension) then write each supporting file, in order.
/// `files` are the raw JSON entries; a non-object or missing-field entry
/// yields [`SupportingFileError::MissingFields`]. Stops at the first failure.
pub fn write_supporting_files(
    root: &Path,
    name: &str,
    files: &[serde_json::Value],
    allowed_extensions: &[String],
) -> Result<(), SupportingFileError> {
    for f in files {
        let path = f.get("path").and_then(|v| v.as_str());
        let content = f.get("content").and_then(|v| v.as_str());
        let (Some(path), Some(content)) = (path, content) else {
            return Err(SupportingFileError::MissingFields);
        };
        super::validate::validate_file_path(path).map_err(SupportingFileError::Validation)?;
        super::validate::validate_file_extension(path, allowed_extensions)
            .map_err(SupportingFileError::Validation)?;
        storage::write_supporting_file(root, name, path, content.as_bytes()).map_err(|source| {
            SupportingFileError::Write {
                path: path.to_string(),
                source,
            }
        })?;
    }
    Ok(())
}
