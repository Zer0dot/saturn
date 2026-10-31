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
use std::collections::HashMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use thiserror::Error;
use tokio::sync::Mutex as AsyncMutex;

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
    // canonicalize() needs an existing path; writes resolve the parent, re-attach the name.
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

/// Compose a SKILL.md from frontmatter + body; round-trip helper used by
/// `POST/PUT /skills` so the on-disk format matches what the parser expects.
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

type SkillLocks = Mutex<HashMap<PathBuf, Arc<AsyncMutex<()>>>>;
static SKILL_LOCKS: OnceLock<SkillLocks> = OnceLock::new();

/// Get the canvas-local mutex shared by every mutation of one skill directory.
pub fn skill_lock(root: &Path, name: &str) -> Arc<AsyncMutex<()>> {
    let locks = SKILL_LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut locks = locks
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let lock = locks
        .entry(skill_dir(root, name))
        .or_insert_with(|| Arc::new(AsyncMutex::new(())))
        .clone();
    if locks.len().is_multiple_of(64) {
        locks.retain(|_, candidate| Arc::strong_count(candidate) > 1);
    }
    lock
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

/// Stage every file for a never-before-created skill, then publish the complete
/// directory without replacing a concurrent creator's directory.
pub fn write_new_skill_atomically(
    root: &Path,
    name: &str,
    skill_md: &str,
    sidecar_yaml: &str,
    files: &[(&str, &str)],
) -> Result<(), StorageError> {
    write_new_skill_with(
        root,
        name,
        skill_md,
        sidecar_yaml,
        files,
        |path, contents| fs::write(path, contents),
    )
}

fn write_new_skill_with<F>(
    root: &Path,
    name: &str,
    skill_md: &str,
    sidecar_yaml: &str,
    files: &[(&str, &str)],
    mut write: F,
) -> Result<(), StorageError>
where
    F: FnMut(&Path, &[u8]) -> std::io::Result<()>,
{
    for (path, _) in files {
        validate_supporting_path(path)?;
    }
    let target = skill_dir(root, name);
    if target.exists() {
        return Err(StorageError::AlreadyExists {
            name: name.to_string(),
        });
    }
    let stage = root.join(format!(".{name}.creating-{}", uuid::Uuid::new_v4()));
    fs::create_dir(&stage)?;
    let result = (|| {
        write(&stage.join("SKILL.md"), skill_md.as_bytes())?;
        write(&stage.join("_saturn.yaml"), sidecar_yaml.as_bytes())?;
        for (path, contents) in files {
            let target = stage.join(path);
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent)?;
            }
            write(&target, contents.as_bytes())?;
        }
        publish_new_skill(&stage, &target)
    })();
    if result.is_err() {
        let _ = fs::remove_dir_all(&stage);
    }
    result.map_err(|error| {
        if error.kind() == std::io::ErrorKind::AlreadyExists {
            StorageError::AlreadyExists {
                name: name.to_string(),
            }
        } else {
            StorageError::Io(error)
        }
    })
}

#[cfg(target_os = "linux")]
fn publish_new_skill(stage: &Path, target: &Path) -> std::io::Result<()> {
    use std::os::unix::ffi::OsStrExt;

    let stage = std::ffi::CString::new(stage.as_os_str().as_bytes())
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "NUL staging path"))?;
    let target = std::ffi::CString::new(target.as_os_str().as_bytes())
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "NUL target path"))?;
    let result = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            libc::AT_FDCWD,
            stage.as_ptr(),
            libc::AT_FDCWD,
            target.as_ptr(),
            1, // RENAME_NOREPLACE
        )
    };
    if result == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(target_os = "macos")]
fn publish_new_skill(stage: &Path, target: &Path) -> std::io::Result<()> {
    use std::os::unix::ffi::OsStrExt;

    unsafe extern "C" {
        fn renameatx_np(
            fromfd: libc::c_int,
            from: *const libc::c_char,
            tofd: libc::c_int,
            to: *const libc::c_char,
            flags: libc::c_uint,
        ) -> libc::c_int;
    }
    const RENAME_EXCL: libc::c_uint = 0x0000_0004;

    let stage = std::ffi::CString::new(stage.as_os_str().as_bytes())
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "NUL staging path"))?;
    let target = std::ffi::CString::new(target.as_os_str().as_bytes())
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "NUL target path"))?;
    let result = unsafe {
        renameatx_np(
            libc::AT_FDCWD,
            stage.as_ptr(),
            libc::AT_FDCWD,
            target.as_ptr(),
            RENAME_EXCL,
        )
    };
    if result == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn publish_new_skill(_stage: &Path, _target: &Path) -> std::io::Result<()> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "atomic no-replace skill publish is unavailable on this platform",
    ))
}

/// Captured bytes for rollback while the caller holds the skill mutation lock.
pub(crate) struct SkillSnapshot {
    directories: Vec<PathBuf>,
    files: Vec<(PathBuf, Vec<u8>)>,
}

impl SkillSnapshot {
    pub(crate) fn capture(root: &Path, name: &str) -> Result<Self, std::io::Error> {
        let dir = skill_dir(root, name);
        let mut snapshot = Self {
            directories: Vec::new(),
            files: Vec::new(),
        };
        snapshot.capture_dir(&dir, Path::new(""))?;
        Ok(snapshot)
    }

    fn capture_dir(&mut self, dir: &Path, relative: &Path) -> Result<(), std::io::Error> {
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            let path = entry.path();
            let child = relative.join(entry.file_name());
            let metadata = std::fs::symlink_metadata(&path)?;
            if metadata.is_dir() {
                self.directories.push(child.clone());
                self.capture_dir(&path, &child)?;
            } else if metadata.is_file() {
                self.files.push((child, std::fs::read(path)?));
            } else {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "skill contains a non-regular file",
                ));
            }
        }
        Ok(())
    }

    pub(crate) fn restore(&self, root: &Path, name: &str) -> Result<(), std::io::Error> {
        let dir = skill_dir(root, name);
        std::fs::remove_dir_all(&dir)?;
        std::fs::create_dir_all(&dir)?;
        for relative in &self.directories {
            std::fs::create_dir_all(dir.join(relative))?;
        }
        for (relative, contents) in &self.files {
            let path = dir.join(relative);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(path, contents)?;
        }
        Ok(())
    }
}

/// Remove a newly-published skill after its index insert fails. Failed creates
/// never enter the archive, which is reserved for user-requested deletions.
pub fn remove_new_skill(root: &Path, name: &str) -> Result<(), StorageError> {
    fs::remove_dir_all(skill_dir(root, name))?;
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

fn validate_supporting_path(path: &str) -> Result<(), StorageError> {
    super::validate::validate_supporting_file_path(path).map_err(|error| {
        let kind = match &error {
            super::validate::ValidationError::ReservedFile { .. } => {
                std::io::ErrorKind::PermissionDenied
            }
            _ => std::io::ErrorKind::InvalidInput,
        };
        StorageError::Io(std::io::Error::new(kind, error))
    })
}

fn reject_structural_target(root: &Path, name: &str, target: &Path) -> Result<(), StorageError> {
    let dir = skill_dir(root, name).canonicalize()?;
    if target == dir.join("SKILL.md") || target == dir.join("_saturn.yaml") {
        return Err(StorageError::Io(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "structural skill files cannot be changed via supporting-file mutations",
        )));
    }
    Ok(())
}

/// Add or overwrite a supporting file in a skill's directory. `relative_path`
/// is validated upstream; this fn additionally enforces resolution under
/// the skill's root after canonicalization.
pub fn write_supporting_file(
    root: &Path,
    name: &str,
    relative_path: &str,
    content: &[u8],
) -> Result<(), StorageError> {
    validate_supporting_path(relative_path)?;
    let dir = skill_dir(root, name);
    if !dir.exists() {
        return Err(StorageError::NotFound {
            name: name.to_string(),
        });
    }
    let target_rel = PathBuf::from(name).join(relative_path);
    let target_abs = root.join(&target_rel);

    // Dirs created before resolving (needs a real parent); guards below still apply.
    if let Some(parent) = target_abs.parent() {
        fs::create_dir_all(parent)?;
    }

    let resolved = resolve_under_root(root, &target_rel)?;
    reject_structural_target(root, name, &resolved)?;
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
    validate_supporting_path(relative_path)?;
    let target_rel = PathBuf::from(name).join(relative_path);
    let resolved = resolve_under_root(root, &target_rel)?;
    reject_structural_target(root, name, &resolved)?;
    fs::remove_file(resolved)?;
    Ok(())
}

/// List relative paths of supporting files (excludes SKILL.md + sidecar).
/// Used by `GET /skills/{name}` to enumerate what `.../files/{path}` can fetch.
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

/// Recursive walk shared by [`walk_files`]/[`walk_total`]: visits every
/// regular file under `current`, invoking `visit` with path + metadata.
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

/// Sum file sizes in a skill's directory; enforces `max_skill_size_bytes` post-write.
pub fn skill_total_size(root: &Path, name: &str) -> Result<u64, StorageError> {
    let dir = skill_dir(root, name);
    if !dir.exists() {
        return Ok(0);
    }
    let mut total = 0u64;
    walk_total(&dir, &mut total)?;
    Ok(total)
}

/// Calculate the exact post-update directory size without changing the skill.
/// Duplicate supporting-file paths use the last requested content, matching writes.
pub fn skill_total_size_after_update(
    root: &Path,
    name: &str,
    skill_md: &str,
    sidecar: &str,
    files: &[(&str, &str)],
) -> Result<u64, StorageError> {
    let mut replacements = vec![
        ("SKILL.md", skill_md.as_bytes()),
        ("_saturn.yaml", sidecar.as_bytes()),
    ];
    replacements.extend(
        files
            .iter()
            .map(|(path, content)| (*path, content.as_bytes())),
    );
    skill_total_size_after_replacements(root, name, &replacements)
}

/// Measure replacements without mutating disk; normalized duplicates use the last value.
pub fn skill_total_size_after_replacements(
    root: &Path,
    name: &str,
    files: &[(&str, &[u8])],
) -> Result<u64, StorageError> {
    let dir = skill_dir(root, name);
    let mut total = skill_total_size(root, name)?;
    let mut final_files = std::collections::BTreeMap::new();
    for (path, content) in files {
        let path: PathBuf = Path::new(path)
            .components()
            .filter(|component| !matches!(component, std::path::Component::CurDir))
            .collect();
        final_files.insert(path, *content);
    }
    for (path, content) in final_files {
        total = total
            .saturating_sub(existing_file_size(&dir.join(path))?)
            .saturating_add(content.len() as u64);
    }
    Ok(total)
}

fn existing_file_size(path: &Path) -> Result<u64, StorageError> {
    match fs::metadata(path) {
        Ok(metadata) => Ok(metadata.len()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(0),
        Err(error) => Err(StorageError::Io(error)),
    }
}

fn walk_total(current: &Path, total: &mut u64) -> Result<(), StorageError> {
    walk_dir(current, &mut |_path, meta| {
        *total = total.saturating_add(meta.len());
    })
}

/// Soft-delete: moves the dir to `_archived/`, timestamp-suffixed to avoid collisions.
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

/// Archive a skill dir if present; `None` for a ghost row whose files are
/// already gone — deletion must still be able to drop the index row.
pub fn soft_delete_skill_if_present(
    root: &Path,
    name: &str,
) -> Result<Option<PathBuf>, StorageError> {
    match soft_delete_skill(root, name) {
        Ok(p) => Ok(Some(p)),
        Err(StorageError::NotFound { .. }) => Ok(None),
        Err(e) => Err(e),
    }
}

/// A validated tar archive that has not yet mutated the skills root.
pub struct ImportedSkill {
    pub name: String,
    pub files: Vec<(PathBuf, Vec<u8>)>,
}

/// Parse a `.tar.gz` without modifying the skills root. The caller validates
/// its contents and publishes it while holding that skill's mutation lock.
pub fn prepare_tar_gz(
    archive_bytes: &[u8],
    max_total_bytes: u64,
) -> Result<ImportedSkill, StorageError> {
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
    let name = top_dirs.into_iter().next().unwrap();
    let skill_md = PathBuf::from(&name).join("SKILL.md");
    if !files.iter().any(|(path, _)| path == &skill_md) {
        return Err(StorageError::ArchiveParse(
            "archive missing SKILL.md at the top-level directory root".into(),
        ));
    }
    let files = files
        .into_iter()
        .map(|(path, content)| {
            let relative = path.strip_prefix(&name).map_err(|_| {
                StorageError::ArchiveParse(format!(
                    "archive entry escaped top-level dir: {}",
                    path.display()
                ))
            })?;
            Ok((relative.to_path_buf(), content))
        })
        .collect::<Result<_, StorageError>>()?;
    Ok(ImportedSkill { name, files })
}

/// Stage complete imported contents and publish without replacing an existing
/// skill directory. Paths must be safe relative paths under `name`.
pub fn write_new_skill_files_atomically(
    root: &Path,
    name: &str,
    files: &[(PathBuf, Vec<u8>)],
) -> Result<(), StorageError> {
    let target = skill_dir(root, name);
    if target.exists() {
        return Err(StorageError::AlreadyExists {
            name: name.to_string(),
        });
    }
    let stage = root.join(format!(".{name}.creating-{}", uuid::Uuid::new_v4()));
    fs::create_dir(&stage)?;
    let result = (|| -> Result<(), StorageError> {
        for (relative, contents) in files {
            if relative.is_absolute()
                || relative.components().any(|component| {
                    matches!(
                        component,
                        std::path::Component::ParentDir | std::path::Component::RootDir
                    )
                })
            {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "unsafe staged skill path",
                )
                .into());
            }
            let path = stage.join(relative);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::write(path, contents)?;
        }
        publish_new_skill(&stage, &target).map_err(|error| {
            if error.kind() == std::io::ErrorKind::AlreadyExists {
                StorageError::AlreadyExists {
                    name: name.to_string(),
                }
            } else {
                StorageError::Io(error)
            }
        })
    })();
    if result.is_err() {
        let _ = fs::remove_dir_all(&stage);
    }
    result
}

/// Unpacks a `.tar.gz` into the skills root. Prefer [`prepare_tar_gz`] plus
/// [`write_new_skill_files_atomically`] when other mutations can interleave.
pub fn unpack_tar_gz(
    root: &Path,
    archive_bytes: &[u8],
    max_total_bytes: u64,
) -> Result<String, StorageError> {
    let imported = prepare_tar_gz(archive_bytes, max_total_bytes)?;
    write_new_skill_files_atomically(root, &imported.name, &imported.files)?;
    Ok(imported.name)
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
        // Even if upstream validation misses it, canonicalization here must still refuse.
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
    fn staged_create_cleans_up_after_an_injected_write_failure() {
        let tmp = TempDir::new().unwrap();
        ensure_root(tmp.path()).unwrap();
        let mut writes = 0;
        let error = write_new_skill_with(
            tmp.path(),
            "foo",
            "skill",
            "sidecar",
            &[("reference.md", "reference")],
            |path, contents| {
                writes += 1;
                if writes == 2 {
                    return Err(std::io::Error::other("injected write failure"));
                }
                fs::write(path, contents)
            },
        )
        .unwrap_err();
        assert!(matches!(error, StorageError::Io(_)));
        assert!(!skill_dir(tmp.path(), "foo").exists());
        assert!(tmp.path().read_dir().unwrap().all(|entry| !entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .contains(".foo.creating-")));
        write_new_skill_atomically(tmp.path(), "foo", "skill", "sidecar", &[]).unwrap();
        assert!(skill_dir(tmp.path(), "foo").exists());
    }

    #[test]
    fn staged_create_never_replaces_another_creator() {
        let tmp = TempDir::new().unwrap();
        ensure_root(tmp.path()).unwrap();
        write_new_skill_atomically(tmp.path(), "foo", "first", "sidecar", &[]).unwrap();
        let error =
            write_new_skill_atomically(tmp.path(), "foo", "second", "sidecar", &[]).unwrap_err();
        assert!(matches!(error, StorageError::AlreadyExists { .. }));
        assert_eq!(
            fs::read_to_string(skill_md_path(tmp.path(), "foo")).unwrap(),
            "first"
        );
    }

    #[test]
    fn staged_import_never_replaces_or_partially_merges_a_winner() {
        let tmp = TempDir::new().unwrap();
        ensure_root(tmp.path()).unwrap();
        write_new_skill_files_atomically(
            tmp.path(),
            "foo",
            &[(PathBuf::from("SKILL.md"), b"winner".to_vec())],
        )
        .unwrap();

        let error = write_new_skill_files_atomically(
            tmp.path(),
            "foo",
            &[
                (PathBuf::from("SKILL.md"), b"loser".to_vec()),
                (
                    PathBuf::from("examples/new.md"),
                    b"must not appear".to_vec(),
                ),
            ],
        )
        .unwrap_err();

        assert!(matches!(error, StorageError::AlreadyExists { .. }));
        assert_eq!(
            fs::read_to_string(skill_md_path(tmp.path(), "foo")).unwrap(),
            "winner"
        );
        assert!(!skill_dir(tmp.path(), "foo")
            .join("examples/new.md")
            .exists());
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn publish_after_staging_never_replaces_a_racing_creator() {
        let tmp = TempDir::new().unwrap();
        ensure_root(tmp.path()).unwrap();
        let stage = tmp.path().join(".foo.creating-test");
        fs::create_dir(&stage).unwrap();
        fs::write(stage.join("SKILL.md"), "staged").unwrap();
        let target = skill_dir(tmp.path(), "foo");
        fs::create_dir(&target).unwrap();
        fs::write(target.join("SKILL.md"), "winner").unwrap();

        assert!(publish_new_skill(&stage, &target).is_err());
        assert_eq!(
            fs::read_to_string(target.join("SKILL.md")).unwrap(),
            "winner"
        );
        assert!(stage.exists());
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    #[test]
    fn publish_fails_closed_without_atomic_no_replace_support() {
        let tmp = TempDir::new().unwrap();
        ensure_root(tmp.path()).unwrap();
        let stage = tmp.path().join(".foo.creating-test");
        fs::create_dir(&stage).unwrap();
        let target = skill_dir(tmp.path(), "foo");

        let error = publish_new_skill(&stage, &target).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::Unsupported);
        assert!(stage.exists());
        assert!(!target.exists());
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
        // Content exceeding the budget is rejected mid-stream, before full materialization.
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
