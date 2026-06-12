//! Filesystem layout, atomic writes, archive pack/unpack for skills.
//!
//! Layout under `{config.skills.dir}`:
//! ```text
//! release-notes/
//!   SKILL.md
//!   examples/notes.md
//!   _saturn.yaml
//! _archived/
//!   release-notes-2026-05-26-uuid/
//! ```
//!
//! Path scoping: every read/write path is canonicalized AND verified to be
//! a descendant of `{config.skills.dir}` before touching the filesystem.
//! Defense in depth: validation (`validate::validate_file_path`) catches
//! the obvious shapes early; this layer catches symlink-out shenanigans.

use super::models::{Frontmatter, SaturnSidecar};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum StorageError {
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),
    #[error("YAML serialization: {0}")]
    Yaml(#[from] serde_norway::Error),
    #[error("path `{path}` is outside the skills root")]
    EscapedRoot { path: String },
    #[error("skill `{name}` not found")]
    NotFound { name: String },
    #[error("skill `{name}` already exists")]
    AlreadyExists { name: String },
    #[error("skill directory exceeded max_skill_size_bytes ({cap}): {actual} bytes")]
    SkillTooLarge { actual: u64, cap: u64 },
    #[error("archive parse error: {0}")]
    ArchiveParse(String),
}

/// Resolve a path under the skills root, refusing anything that escapes via
/// symlinks or `..` components. Used by every read/write entry point.
fn resolve_under_root(root: &Path, candidate: &Path) -> Result<PathBuf, StorageError> {
    let joined = root.join(candidate);
    // canonicalize() requires the path exists; for write-paths we resolve
    // the parent and re-attach the filename. Read-paths must already exist
    // so canonicalize() works directly.
    let resolved = if joined.exists() {
        joined.canonicalize()?
    } else if let Some(parent) = joined.parent() {
        if parent.exists() {
            let canon_parent = parent.canonicalize()?;
            canon_parent.join(joined.file_name().unwrap_or_default())
        } else {
            return Err(StorageError::Io(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("parent dir missing for {}", joined.display()),
            )));
        }
    } else {
        joined.clone()
    };
    let canon_root = root.canonicalize()?;
    if !resolved.starts_with(&canon_root) {
        return Err(StorageError::EscapedRoot {
            path: candidate.display().to_string(),
        });
    }
    Ok(resolved)
}

/// Compose a SKILL.md from frontmatter + body. Round-trip helper used by
/// `POST /skills` and `PUT /skills/{name}` so the on-disk format matches
/// what the parser expects.
pub fn render_skill_md(fm: &Frontmatter, body: &str) -> Result<String, StorageError> {
    let fm_yaml = serde_norway::to_string(fm)?;
    let mut out = String::with_capacity(fm_yaml.len() + body.len() + 16);
    out.push_str("---\n");
    out.push_str(&fm_yaml);
    if !fm_yaml.ends_with('\n') {
        out.push('\n');
    }
    out.push_str("---\n");
    out.push_str(body);
    Ok(out)
}

/// Initialize the skills root directory + `_archived/` subdirectory. Safe
/// to call repeatedly — used at startup and by tests with a tempdir root.
pub fn ensure_root(root: &Path) -> Result<(), StorageError> {
    fs::create_dir_all(root)?;
    fs::create_dir_all(root.join("_archived"))?;
    Ok(())
}

/// Path to a skill's directory.
pub fn skill_dir(root: &Path, name: &str) -> PathBuf {
    root.join(name)
}

/// Path to SKILL.md.
pub fn skill_md_path(root: &Path, name: &str) -> PathBuf {
    skill_dir(root, name).join("SKILL.md")
}

/// Path to the Saturn provenance sidecar.
pub fn sidecar_path(root: &Path, name: &str) -> PathBuf {
    skill_dir(root, name).join("_saturn.yaml")
}

/// Write a skill (SKILL.md + sidecar) to disk. Creates the directory if
/// missing. Returns error if the skill already exists when `overwrite=false`.
pub fn write_skill(
    root: &Path,
    name: &str,
    fm: &Frontmatter,
    body: &str,
    sidecar: &SaturnSidecar,
    overwrite: bool,
) -> Result<(), StorageError> {
    let dir = skill_dir(root, name);
    if dir.exists() && !overwrite {
        return Err(StorageError::AlreadyExists {
            name: name.to_string(),
        });
    }
    fs::create_dir_all(&dir)?;
    fs::write(skill_md_path(root, name), render_skill_md(fm, body)?)?;
    fs::write(sidecar_path(root, name), serde_norway::to_string(sidecar)?)?;
    Ok(())
}

/// Read SKILL.md content. Caller passes to `parser::parse_skill_md`.
pub fn read_skill_md(root: &Path, name: &str) -> Result<String, StorageError> {
    let path = skill_md_path(root, name);
    if !path.exists() {
        return Err(StorageError::NotFound {
            name: name.to_string(),
        });
    }
    Ok(fs::read_to_string(path)?)
}

/// Read the Saturn sidecar if present; `Ok(None)` when the file doesn't
/// exist (Anthropic-imported skills won't have one).
pub fn read_sidecar(root: &Path, name: &str) -> Result<Option<SaturnSidecar>, StorageError> {
    let path = sidecar_path(root, name);
    if !path.exists() {
        return Ok(None);
    }
    let text = fs::read_to_string(path)?;
    let sidecar: SaturnSidecar = serde_norway::from_str(&text)?;
    Ok(Some(sidecar))
}

/// Add or overwrite a supporting file inside an existing skill's directory.
/// `relative_path` is validated upstream (`validate::validate_file_path` +
/// `validate_file_extension`); this function additionally enforces the path
/// resolves under the skill's root after canonicalization.
pub fn write_supporting_file(
    root: &Path,
    name: &str,
    relative_path: &str,
    content: &[u8],
) -> Result<(), StorageError> {
    let dir = skill_dir(root, name);
    if !dir.exists() {
        return Err(StorageError::NotFound {
            name: name.to_string(),
        });
    }
    let target_rel = PathBuf::from(name).join(relative_path);
    let target_abs = root.join(&target_rel);

    // Create intermediate dirs BEFORE resolving so the canonicalize path
    // safety check has a real parent to anchor on. Defensive guard against
    // `..` / absolute paths still applies upstream + via `resolve_under_root`.
    if let Some(parent) = target_abs.parent() {
        fs::create_dir_all(parent)?;
    }

    let resolved = resolve_under_root(root, &target_rel)?;
    fs::write(resolved, content)?;
    Ok(())
}

/// Read a supporting file from inside a skill's directory. Path is scoped
/// under the skill — escapes (`../../`) are rejected via canonicalization.
pub fn read_supporting_file(
    root: &Path,
    name: &str,
    relative_path: &str,
) -> Result<Vec<u8>, StorageError> {
    let target_rel = PathBuf::from(name).join(relative_path);
    let resolved = resolve_under_root(root, &target_rel)?;
    if !resolved.exists() {
        return Err(StorageError::NotFound {
            name: relative_path.to_string(),
        });
    }
    let mut buf = Vec::new();
    fs::File::open(resolved)?.read_to_end(&mut buf)?;
    Ok(buf)
}

/// Remove a supporting file from a skill's directory.
pub fn delete_supporting_file(
    root: &Path,
    name: &str,
    relative_path: &str,
) -> Result<(), StorageError> {
    let target_rel = PathBuf::from(name).join(relative_path);
    let resolved = resolve_under_root(root, &target_rel)?;
    if resolved == skill_md_path(root, name) {
        // SKILL.md is structural — `PUT /skills/{name}` is the right surface
        // for body edits, not the per-file API. Refuse here so callers can't
        // accidentally nuke a skill via a file-DELETE.
        return Err(StorageError::Io(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "SKILL.md cannot be deleted via the per-file endpoint",
        )));
    }
    fs::remove_file(resolved)?;
    Ok(())
}

/// List relative paths of supporting files in a skill's directory (excluding
/// SKILL.md and the sidecar). Used by `GET /skills/{name}` to enumerate
/// what `GET /skills/{name}/files/{path}` can fetch.
pub fn list_supporting_files(root: &Path, name: &str) -> Result<Vec<(String, u64)>, StorageError> {
    let dir = skill_dir(root, name);
    if !dir.exists() {
        return Err(StorageError::NotFound {
            name: name.to_string(),
        });
    }
    let mut out = Vec::new();
    walk_files(&dir, &dir, &mut out)?;
    Ok(out)
}

/// Recursive walk shared by [`walk_files`] and [`walk_total`]: visits every
/// regular file under `current` (descending into subdirectories), invoking
/// `visit` with the file's path and metadata.
fn walk_dir<F: FnMut(&Path, &fs::Metadata)>(
    current: &Path,
    visit: &mut F,
) -> Result<(), StorageError> {
    for entry in fs::read_dir(current)? {
        let entry = entry?;
        let path = entry.path();
        let meta = entry.metadata()?;
        if meta.is_dir() {
            walk_dir(&path, visit)?;
        } else if meta.is_file() {
            visit(&path, &meta);
        }
    }
    Ok(())
}

fn walk_files(
    base: &Path,
    current: &Path,
    out: &mut Vec<(String, u64)>,
) -> Result<(), StorageError> {
    walk_dir(current, &mut |path, meta| {
        let rel = path.strip_prefix(base).unwrap_or(path);
        let rel_str = rel.to_string_lossy().into_owned();
        // Exclude SKILL.md and the sidecar from the supporting-files list.
        if rel_str == "SKILL.md" || rel_str == "_saturn.yaml" {
            return;
        }
        out.push((rel_str, meta.len()));
    })
}

/// Sum file sizes in a skill's directory; used to enforce
/// `max_skill_size_bytes` after write operations.
pub fn skill_total_size(root: &Path, name: &str) -> Result<u64, StorageError> {
    let dir = skill_dir(root, name);
    if !dir.exists() {
        return Ok(0);
    }
    let mut total = 0u64;
    walk_total(&dir, &mut total)?;
    Ok(total)
}

fn walk_total(current: &Path, total: &mut u64) -> Result<(), StorageError> {
    walk_dir(current, &mut |_path, meta| {
        *total = total.saturating_add(meta.len());
    })
}

/// Soft-delete a skill — move its directory under `_archived/` with a
/// timestamp-suffixed name so re-creates don't collide.
pub fn soft_delete_skill(root: &Path, name: &str) -> Result<PathBuf, StorageError> {
    let dir = skill_dir(root, name);
    if !dir.exists() {
        return Err(StorageError::NotFound {
            name: name.to_string(),
        });
    }
    let archive_dir = root.join("_archived");
    fs::create_dir_all(&archive_dir)?;
    let now = chrono::Utc::now().format("%Y%m%d-%H%M%S");
    let suffix = uuid::Uuid::new_v4()
        .to_string()
        .split('-')
        .next()
        .unwrap_or("xxxx")
        .to_string();
    let dest = archive_dir.join(format!("{}-{}-{}", name, now, suffix));
    fs::rename(&dir, &dest)?;
    Ok(dest)
}

/// Unpack a `.tar.gz` archive into the skills root, treating the top-level
/// directory inside the archive as the skill name. Returns the skill name.
///
/// Validates STRUCTURE only — top level is exactly one directory; SKILL.md is
/// present at its root; no path-traversal; only regular files / directories
/// (symlinks, hardlinks, devices rejected); total decompressed size ≤
/// `max_total_bytes` (a streaming budget so a gzip bomb can't OOM before the
/// post-write size cap runs). The caller MUST still run the name / frontmatter
/// / extension gauntlet (`validate_*`) — this function does not.
pub fn unpack_tar_gz(
    root: &Path,
    archive_bytes: &[u8],
    max_total_bytes: u64,
) -> Result<String, StorageError> {
    use flate2::read::GzDecoder;
    let decoder = GzDecoder::new(archive_bytes);
    let mut archive = tar::Archive::new(decoder);
    let entries = archive
        .entries()
        .map_err(|e| StorageError::ArchiveParse(e.to_string()))?;

    let mut top_dirs: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    let mut files: Vec<(PathBuf, Vec<u8>)> = Vec::new();
    let mut total_bytes: u64 = 0;

    for entry in entries {
        let entry = entry.map_err(|e| StorageError::ArchiveParse(e.to_string()))?;
        let path = entry
            .path()
            .map_err(|e| StorageError::ArchiveParse(e.to_string()))?
            .into_owned();
        // Reject absolute / traversal entries.
        if path.is_absolute()
            || path
                .components()
                .any(|c| matches!(c, std::path::Component::ParentDir))
        {
            return Err(StorageError::ArchiveParse(format!(
                "rejected unsafe archive entry: {}",
                path.display()
            )));
        }
        // Only regular files and directories belong in a skill package. Reject
        // symlinks / hardlinks / devices outright — silently skipping them
        // (the old behavior) left a write-through-link traversal vector open.
        let entry_type = entry.header().entry_type();
        if !entry_type.is_file() && !entry_type.is_dir() {
            return Err(StorageError::ArchiveParse(format!(
                "rejected unsupported archive entry type {:?}: {}",
                entry_type,
                path.display()
            )));
        }
        let mut comps = path.components();
        let first = match comps.next() {
            Some(std::path::Component::Normal(s)) => s.to_string_lossy().to_string(),
            _ => continue,
        };
        top_dirs.insert(first);
        if entry_type.is_file() {
            // Streaming size budget: read at most the remaining budget + 1 so a
            // single declared-huge entry (gzip bomb) can't allocate unbounded
            // before we notice. Overshoot of 1 byte → over cap → reject.
            let remaining = max_total_bytes.saturating_sub(total_bytes);
            let mut buf = Vec::new();
            entry
                .take(remaining.saturating_add(1))
                .read_to_end(&mut buf)
                .map_err(StorageError::Io)?;
            total_bytes = total_bytes.saturating_add(buf.len() as u64);
            if total_bytes > max_total_bytes {
                return Err(StorageError::SkillTooLarge {
                    actual: total_bytes,
                    cap: max_total_bytes,
                });
            }
            files.push((path, buf));
        }
    }

    if top_dirs.len() != 1 {
        return Err(StorageError::ArchiveParse(format!(
            "archive must contain exactly one top-level directory; got {}",
            top_dirs.len()
        )));
    }
    let skill_name = top_dirs.into_iter().next().unwrap();

    // Verify SKILL.md exists.
    let has_skill_md = files
        .iter()
        .any(|(p, _)| p == &PathBuf::from(&skill_name).join("SKILL.md"));
    if !has_skill_md {
        return Err(StorageError::ArchiveParse(
            "archive missing SKILL.md at the top-level directory root".into(),
        ));
    }

    // Materialize into the skills root.
    let target = root.join(&skill_name);
    if target.exists() {
        return Err(StorageError::AlreadyExists {
            name: skill_name.clone(),
        });
    }
    for (path, content) in &files {
        let dest = root.join(path);
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }
        // Scope re-check post-create.
        let canon_root = root.canonicalize()?;
        let canon_parent = dest.parent().and_then(|p| p.canonicalize().ok());
        if let Some(p) = canon_parent {
            if !p.starts_with(&canon_root) {
                return Err(StorageError::EscapedRoot {
                    path: path.display().to_string(),
                });
            }
        }
        fs::write(dest, content)?;
    }

    Ok(skill_name)
}

/// Pack a skill's directory into a `.tar.gz` for export via
/// `GET /skills/{name}/export`. Returns the archive bytes.
pub fn pack_tar_gz(root: &Path, name: &str) -> Result<Vec<u8>, StorageError> {
    use flate2::write::GzEncoder;
    use flate2::Compression;

    let dir = skill_dir(root, name);
    if !dir.exists() {
        return Err(StorageError::NotFound {
            name: name.to_string(),
        });
    }

    let mut buf = Vec::new();
    {
        let encoder = GzEncoder::new(&mut buf, Compression::default());
        let mut tarball = tar::Builder::new(encoder);
        tarball
            .append_dir_all(name, &dir)
            .map_err(StorageError::Io)?;
        tarball.into_inner().and_then(|enc| enc.finish())?;
    }
    Ok(buf)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn fm_with(name: &str, desc: &str) -> Frontmatter {
        Frontmatter {
            name: Some(name.to_string()),
            description: Some(desc.to_string()),
            ..Default::default()
        }
    }

    #[test]
    fn write_and_read_round_trip() {
        let tmp = TempDir::new().unwrap();
        ensure_root(tmp.path()).unwrap();
        let fm = fm_with("foo", "d");
        let sidecar = SaturnSidecar {
            created_by_agent_id: Some("a1".into()),
            created_at: 100,
            updated_at: 100,
        };
        write_skill(tmp.path(), "foo", &fm, "# body\n", &sidecar, false).unwrap();
        let raw = read_skill_md(tmp.path(), "foo").unwrap();
        assert!(raw.contains("name: foo"));
        assert!(raw.contains("# body"));
        let sc = read_sidecar(tmp.path(), "foo").unwrap().unwrap();
        assert_eq!(sc.created_by_agent_id.as_deref(), Some("a1"));
    }

    #[test]
    fn write_refuses_overwrite_when_not_requested() {
        let tmp = TempDir::new().unwrap();
        ensure_root(tmp.path()).unwrap();
        let fm = fm_with("foo", "d");
        let sc = SaturnSidecar::default();
        write_skill(tmp.path(), "foo", &fm, "", &sc, false).unwrap();
        let err = write_skill(tmp.path(), "foo", &fm, "", &sc, false);
        assert!(matches!(err, Err(StorageError::AlreadyExists { .. })));
        // overwrite=true succeeds.
        write_skill(tmp.path(), "foo", &fm, "", &sc, true).unwrap();
    }

    #[test]
    fn supporting_file_round_trip() {
        let tmp = TempDir::new().unwrap();
        ensure_root(tmp.path()).unwrap();
        let fm = fm_with("foo", "d");
        write_skill(tmp.path(), "foo", &fm, "", &SaturnSidecar::default(), false).unwrap();
        write_supporting_file(tmp.path(), "foo", "examples/a.md", b"hi").unwrap();
        let got = read_supporting_file(tmp.path(), "foo", "examples/a.md").unwrap();
        assert_eq!(got, b"hi");
        let files = list_supporting_files(tmp.path(), "foo").unwrap();
        assert!(files.iter().any(|(p, _)| p == "examples/a.md"));
        // SKILL.md is NOT in supporting list.
        assert!(!files.iter().any(|(p, _)| p == "SKILL.md"));
    }

    #[test]
    fn supporting_file_path_traversal_rejected_via_canonicalize() {
        let tmp = TempDir::new().unwrap();
        ensure_root(tmp.path()).unwrap();
        let fm = fm_with("foo", "d");
        write_skill(tmp.path(), "foo", &fm, "", &SaturnSidecar::default(), false).unwrap();
        // Even if upstream validation missed it, canonicalization at the
        // storage layer must refuse.
        let err = read_supporting_file(tmp.path(), "foo", "../../etc/passwd");
        assert!(matches!(
            err,
            Err(StorageError::EscapedRoot { .. }) | Err(StorageError::Io(_))
        ));
    }

    #[test]
    fn delete_supporting_file_refuses_skill_md() {
        let tmp = TempDir::new().unwrap();
        ensure_root(tmp.path()).unwrap();
        let fm = fm_with("foo", "d");
        write_skill(tmp.path(), "foo", &fm, "", &SaturnSidecar::default(), false).unwrap();
        let err = delete_supporting_file(tmp.path(), "foo", "SKILL.md");
        assert!(
            matches!(err, Err(StorageError::Io(e)) if e.kind() == std::io::ErrorKind::PermissionDenied)
        );
    }

    #[test]
    fn soft_delete_moves_to_archived() {
        let tmp = TempDir::new().unwrap();
        ensure_root(tmp.path()).unwrap();
        let fm = fm_with("foo", "d");
        write_skill(tmp.path(), "foo", &fm, "", &SaturnSidecar::default(), false).unwrap();
        let dest = soft_delete_skill(tmp.path(), "foo").unwrap();
        assert!(dest.starts_with(tmp.path().join("_archived")));
        assert!(!skill_dir(tmp.path(), "foo").exists());
        assert!(dest.exists());
    }

    #[test]
    fn pack_unpack_round_trip() {
        let tmp = TempDir::new().unwrap();
        ensure_root(tmp.path()).unwrap();
        let fm = fm_with("foo", "d");
        write_skill(
            tmp.path(),
            "foo",
            &fm,
            "body\n",
            &SaturnSidecar::default(),
            false,
        )
        .unwrap();
        write_supporting_file(tmp.path(), "foo", "ref.md", b"reference").unwrap();

        let bytes = pack_tar_gz(tmp.path(), "foo").unwrap();
        assert!(!bytes.is_empty());

        // Unpack into a fresh root.
        let tmp2 = TempDir::new().unwrap();
        ensure_root(tmp2.path()).unwrap();
        let name = unpack_tar_gz(tmp2.path(), &bytes, 1_048_576).unwrap();
        assert_eq!(name, "foo");
        assert!(skill_md_path(tmp2.path(), "foo").exists());
        let ref_content = read_supporting_file(tmp2.path(), "foo", "ref.md").unwrap();
        assert_eq!(ref_content, b"reference");
    }

    #[test]
    fn unpack_enforces_decompressed_size_budget() {
        // A skill whose decompressed content exceeds the budget is rejected
        // mid-stream, before it can be fully materialized (gzip-bomb guard).
        let tmp = TempDir::new().unwrap();
        ensure_root(tmp.path()).unwrap();
        let fm = fm_with("big", "d");
        write_skill(
            tmp.path(),
            "big",
            &fm,
            "body\n",
            &SaturnSidecar::default(),
            false,
        )
        .unwrap();
        write_supporting_file(tmp.path(), "big", "blob.txt", &vec![b'x'; 4096]).unwrap();
        let bytes = pack_tar_gz(tmp.path(), "big").unwrap();

        let tmp2 = TempDir::new().unwrap();
        ensure_root(tmp2.path()).unwrap();
        // Tiny budget → reject.
        let err = unpack_tar_gz(tmp2.path(), &bytes, 512);
        assert!(matches!(err, Err(StorageError::SkillTooLarge { .. })));
    }

    #[test]
    fn unpack_rejects_symlink_entry() {
        // Symlink (non-file/non-dir) entries are rejected outright.
        let mut buf = Vec::new();
        {
            use flate2::write::GzEncoder;
            use flate2::Compression;
            let enc = GzEncoder::new(&mut buf, Compression::default());
            let mut tb = tar::Builder::new(enc);
            // SKILL.md so the structure check wouldn't be the thing that trips.
            let content = b"---\nname: eviltar\ndescription: d\n---\n";
            let mut h = tar::Header::new_gnu();
            h.set_size(content.len() as u64);
            h.set_cksum();
            tb.append_data(&mut h, "eviltar/SKILL.md", &content[..])
                .unwrap();
            // A symlink entry.
            let mut sl = tar::Header::new_gnu();
            sl.set_entry_type(tar::EntryType::Symlink);
            sl.set_size(0);
            sl.set_link_name("/etc/passwd").unwrap();
            sl.set_cksum();
            tb.append_data(&mut sl, "eviltar/link", &[][..]).unwrap();
            tb.into_inner().unwrap().finish().unwrap();
        }
        let tmp = TempDir::new().unwrap();
        ensure_root(tmp.path()).unwrap();
        let err = unpack_tar_gz(tmp.path(), &buf, 1_048_576);
        assert!(
            matches!(err, Err(StorageError::ArchiveParse(ref m)) if m.contains("unsupported archive entry")),
            "symlink entry must be rejected, got {err:?}"
        );
    }

    #[test]
    fn unpack_rejects_no_top_level_dir() {
        // Archive with files at root (no top-level dir).
        let tmp = TempDir::new().unwrap();
        ensure_root(tmp.path()).unwrap();
        let mut buf = Vec::new();
        {
            use flate2::write::GzEncoder;
            use flate2::Compression;
            let enc = GzEncoder::new(&mut buf, Compression::default());
            let mut tb = tar::Builder::new(enc);
            let mut header = tar::Header::new_gnu();
            let content = b"---\nname: foo\n---\n";
            header.set_size(content.len() as u64);
            header.set_cksum();
            tb.append_data(&mut header, "SKILL.md", &content[..])
                .unwrap();
            tb.into_inner().unwrap().finish().unwrap();
        }
        let err = unpack_tar_gz(tmp.path(), &buf, 1_048_576);
        assert!(matches!(err, Err(StorageError::ArchiveParse(_))));
    }
}
