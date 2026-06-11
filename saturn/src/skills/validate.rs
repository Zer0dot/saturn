//! Validation for skill names, frontmatter, and file paths. Mirrors the
//! constraints in Anthropic's `quick_validate.py` (described in
//! `(private notes)`):
//!
//! - Skill name: lowercase kebab-case, ≤ 64 chars.
//! - Description: required, ≤ 1024 chars, no angle brackets (Anthropic
//!   considers `<` / `>` an XSS-shape risk for downstream rendering).
//! - Combined description + when_to_use ≤ 1536 chars (Claude's
//!   discovery-context budget).
//! - Supporting file extensions: allowlist.

use super::models::Frontmatter;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ValidationError {
    #[error("skill name `{name}` is invalid: must match ^[a-z][a-z0-9-]{{0,63}}$ (lowercase kebab-case, ≤64 chars)")]
    BadName { name: String },
    #[error("frontmatter missing required field: {field}")]
    MissingField { field: &'static str },
    #[error("description must be ≤ 1024 chars (got {len})")]
    DescriptionTooLong { len: usize },
    #[error("description contains angle brackets — Anthropic's validator rejects these")]
    DescriptionAngleBrackets,
    #[error("combined description + when_to_use must be ≤ 1536 chars (got {len})")]
    CombinedTooLong { len: usize },
    #[error("supporting file extension `{ext}` not in allowlist {allowed:?}")]
    FileExtensionDenied { ext: String, allowed: Vec<String> },
    #[error("file path `{path}` rejected: must not contain `..`, absolute root, or null byte")]
    PathTraversal { path: String },
    #[error("frontmatter `name` `{frontmatter_name}` does not match directory `{dir_name}`")]
    NameMismatch {
        frontmatter_name: String,
        dir_name: String,
    },
}

/// Skill name regex check: lowercase kebab-case, ≤ 64 chars. Matches
/// Claude's command-name convention.
pub fn validate_skill_name(name: &str) -> Result<(), ValidationError> {
    if name.is_empty() || name.len() > 64 {
        return Err(ValidationError::BadName {
            name: name.to_string(),
        });
    }
    let mut chars = name.chars();
    let first = chars.next().unwrap();
    if !first.is_ascii_lowercase() {
        return Err(ValidationError::BadName {
            name: name.to_string(),
        });
    }
    for c in chars {
        let ok = c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-';
        if !ok {
            return Err(ValidationError::BadName {
                name: name.to_string(),
            });
        }
    }
    Ok(())
}

/// Validate parsed frontmatter against the Saturn constraints (which match
/// Anthropic's). Caller may also pass an expected directory name to enforce
/// directory==frontmatter equality (rule locked 2026-05-27 in the stream).
pub fn validate_frontmatter(
    fm: &Frontmatter,
    expected_dir_name: Option<&str>,
) -> Result<(), ValidationError> {
    let name = fm
        .name
        .as_deref()
        .ok_or(ValidationError::MissingField { field: "name" })?;
    validate_skill_name(name)?;

    if let Some(dir) = expected_dir_name {
        if name != dir {
            return Err(ValidationError::NameMismatch {
                frontmatter_name: name.to_string(),
                dir_name: dir.to_string(),
            });
        }
    }

    let desc = fm
        .description
        .as_deref()
        .ok_or(ValidationError::MissingField {
            field: "description",
        })?;

    if desc.len() > 1024 {
        return Err(ValidationError::DescriptionTooLong { len: desc.len() });
    }
    if desc.contains('<') || desc.contains('>') {
        return Err(ValidationError::DescriptionAngleBrackets);
    }

    let combined_len = desc.len() + fm.when_to_use.as_deref().map(|s| s.len()).unwrap_or(0);
    if combined_len > 1536 {
        return Err(ValidationError::CombinedTooLong { len: combined_len });
    }

    Ok(())
}

/// Validate that a supporting-file extension is in the allowlist. Strips the
/// leading `.` if present. `path` is the filename or relative path; we look
/// at its final extension.
pub fn validate_file_extension(path: &str, allowed: &[String]) -> Result<(), ValidationError> {
    let ext = path
        .rsplit('.')
        .next()
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    // No extension is rejected (treated as a sentinel that won't match the
    // allowlist) — posture is "explicit or no go".
    if ext.is_empty() || !allowed.iter().any(|a| a == &ext) {
        return Err(ValidationError::FileExtensionDenied {
            ext,
            allowed: allowed.to_vec(),
        });
    }
    Ok(())
}

/// Reject path-traversal shapes. Caller still canonicalizes downstream;
/// this is the early-rejection gate at the API boundary so invalid paths
/// never reach the filesystem layer.
pub fn validate_file_path(path: &str) -> Result<(), ValidationError> {
    if path.is_empty()
        || path.contains("..")
        || path.starts_with('/')
        || path.starts_with('\\')
        || path.contains('\0')
    {
        return Err(ValidationError::PathTraversal {
            path: path.to_string(),
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn name_accepts_lowercase_kebab() {
        assert!(validate_skill_name("release-notes").is_ok());
        assert!(validate_skill_name("a").is_ok());
        assert!(validate_skill_name("a1-b2-c3").is_ok());
    }

    #[test]
    fn name_rejects_uppercase_underscore_leading_digit_too_long() {
        assert!(validate_skill_name("Release-Notes").is_err());
        assert!(validate_skill_name("release_notes").is_err());
        assert!(validate_skill_name("1-leading-digit").is_err());
        assert!(validate_skill_name("").is_err());
        let too_long = "a".repeat(65);
        assert!(validate_skill_name(&too_long).is_err());
    }

    #[test]
    fn frontmatter_requires_name_and_description() {
        let mut fm = Frontmatter::default();
        assert!(validate_frontmatter(&fm, None).is_err());
        fm.name = Some("foo".to_string());
        assert!(matches!(
            validate_frontmatter(&fm, None),
            Err(ValidationError::MissingField {
                field: "description"
            })
        ));
        fm.description = Some("ok".to_string());
        assert!(validate_frontmatter(&fm, None).is_ok());
    }

    #[test]
    fn frontmatter_rejects_long_or_bracket_description() {
        let mut fm = Frontmatter {
            name: Some("foo".to_string()),
            description: Some("a".repeat(1025)),
            ..Default::default()
        };
        assert!(matches!(
            validate_frontmatter(&fm, None),
            Err(ValidationError::DescriptionTooLong { .. })
        ));
        fm.description = Some("has <script>".to_string());
        assert!(matches!(
            validate_frontmatter(&fm, None),
            Err(ValidationError::DescriptionAngleBrackets)
        ));
    }

    #[test]
    fn frontmatter_enforces_directory_equality() {
        let fm = Frontmatter {
            name: Some("foo".to_string()),
            description: Some("d".to_string()),
            ..Default::default()
        };
        assert!(validate_frontmatter(&fm, Some("foo")).is_ok());
        assert!(matches!(
            validate_frontmatter(&fm, Some("bar")),
            Err(ValidationError::NameMismatch { .. })
        ));
    }

    #[test]
    fn file_extension_allowlist() {
        let allowed = vec!["md".to_string(), "json".to_string()];
        assert!(validate_file_extension("notes.md", &allowed).is_ok());
        assert!(validate_file_extension("data.JSON", &allowed).is_ok()); // case-insensitive
        assert!(validate_file_extension("script.sh", &allowed).is_err());
        assert!(validate_file_extension("no-extension", &allowed).is_err());
    }

    #[test]
    fn path_traversal_rejected() {
        assert!(validate_file_path("examples/a.md").is_ok());
        assert!(validate_file_path("../etc/passwd").is_err());
        assert!(validate_file_path("/absolute").is_err());
        assert!(validate_file_path("with/../parent").is_err());
        assert!(validate_file_path("with\0null").is_err());
        assert!(validate_file_path("").is_err());
    }
}
