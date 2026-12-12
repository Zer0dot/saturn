//! Filesystem layout, atomic writes, archive pack/unpack for skills.
//!
//! `{skills.dir}/<name>/` has `SKILL.md`, `_saturn.yaml`, and supporting files.
//!
//! Soft-deleted skills move to `_archived/<name>-<timestamp>-<id>/`.

use super::models::{Frontmatter, SaturnSidecar};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{Read, Write};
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

pub fn skill_dir(root: &Path, name: &str) -> PathBuf {
    root.join(name)
}

const CREATE_STAGE_MARKER: &str = ".creating-";

fn create_stage_path(root: &Path, name: &str) -> PathBuf {
    root.join(format!(
        ".{name}{CREATE_STAGE_MARKER}{}",
        uuid::Uuid::new_v4()
    ))
}

/// Recognize the reserved name used by both staged create paths.
pub(super) fn is_create_stage(name: &str) -> bool {
    let Some((skill, suffix)) = name
        .strip_prefix('.')
        .and_then(|name| name.rsplit_once(CREATE_STAGE_MARKER))
    else {
        return false;
    };
    suffix.len() == 36
        && super::validate::validate_skill_name(skill).is_ok()
        && uuid::Uuid::parse_str(suffix).is_ok_and(|id| {
            id.get_version_num() == 4
                && id.get_variant() == uuid::Variant::RFC4122
                && id.to_string() == suffix
        })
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

pub fn skill_md_path(root: &Path, name: &str) -> PathBuf {
    skill_dir(root, name).join("SKILL.md")
}

pub fn sidecar_path(root: &Path, name: &str) -> PathBuf {
    skill_dir(root, name).join("_saturn.yaml")
}

/// Write a skill (SKILL.md + sidecar) to disk. Creates the directory if
/// missing. Returns error if the skill already exists when `overwrite=false`.
/// Each file is replaced atomically, so readers that skip the skill lock never
/// see a partial file.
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
    let skill_md = render_skill_md(fm, body)?;
    let sidecar = serde_norway::to_string(sidecar)?;
    replace_skill(root, name, &skill_md, &sidecar)
}

/// Publish exactly the bytes checked against the skill size limit. Each file is
/// replaced independently; callers retain the snapshot for pair-wise rollback.
pub(crate) fn replace_skill(
    root: &Path,
    name: &str,
    skill_md: &str,
    sidecar_yaml: &str,
) -> Result<(), StorageError> {
    replace_skill_with(root, name, skill_md, sidecar_yaml, &mut write_bytes)
}

fn replace_skill_with(
    root: &Path,
    name: &str,
    skill_md: &str,
    sidecar_yaml: &str,
    write: WriteBytes<'_>,
) -> Result<(), StorageError> {
    fs::create_dir_all(skill_dir(root, name))?;
    for (path, content) in [
        (skill_md_path(root, name), skill_md),
        (sidecar_path(root, name), sidecar_yaml),
    ] {
        replace_file_with(root, name, &path, content.as_bytes(), write)?;
    }
    Ok(())
}

/// Writes staged bytes; tests inject a pause to observe the target mid-write.
type WriteBytes<'a> = &'a mut dyn FnMut(&mut fs::File, &[u8]) -> std::io::Result<()>;

fn write_bytes(file: &mut fs::File, contents: &[u8]) -> std::io::Result<()> {
    file.write_all(contents)
}

/// Replace `target` so a reader sees its previous bytes or the new ones, never a
/// partial file. The bytes are staged under the skills root, as staged creates
/// are, so skill listings and archives never contain them; the root holds every
/// skill directory, so the rename stays on one filesystem. An existing target's
/// permissions carry over, and the staged file is removed if any step fails.
fn replace_file_with(
    root: &Path,
    name: &str,
    target: &Path,
    contents: &[u8],
    write: WriteBytes<'_>,
) -> std::io::Result<()> {
    let staged = root.join(format!(".{name}.replacing-{}", uuid::Uuid::new_v4()));
    let result = (|| {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&staged)?;
        match fs::metadata(target) {
            Ok(previous) => file.set_permissions(previous.permissions())?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        write(&mut file, contents)?;
        file.sync_all()?;
        fs::rename(&staged, target)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&staged);
    }
    result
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
    for (path, _) in files {
        validate_supporting_path(path)?;
    }
    let mut all = vec![
        (Path::new("SKILL.md"), skill_md.as_bytes()),
        (Path::new("_saturn.yaml"), sidecar_yaml.as_bytes()),
    ];
    all.extend(files.iter().map(|(p, c)| (Path::new(*p), c.as_bytes())));
    write_new_skill_with(root, name, &all, |path, contents| fs::write(path, contents))
}

/// [`write_new_skill_atomically`] for complete contents whose root
/// `SKILL.md`/`_saturn.yaml` entries are already in `files`.
pub fn write_new_skill_files_atomically(
    root: &Path,
    name: &str,
    files: &[(PathBuf, Vec<u8>)],
) -> Result<(), StorageError> {
    let all: Vec<_> = files
        .iter()
        .map(|(p, c)| (p.as_path(), c.as_slice()))
        .collect();
    write_new_skill_with(root, name, &all, |path, contents| fs::write(path, contents))
}

/// Every path except the exact root structural files must be a valid
/// supporting path; nothing touches disk until all of them pass.
fn write_new_skill_with<F>(
    root: &Path,
    name: &str,
    files: &[(&Path, &[u8])],
    mut write: F,
) -> Result<(), StorageError>
where
    F: FnMut(&Path, &[u8]) -> std::io::Result<()>,
{
    for (path, _) in files {
        if *path != Path::new("SKILL.md") && *path != Path::new("_saturn.yaml") {
            validate_supporting_path(&path.to_string_lossy())?;
        }
    }
    let target = skill_dir(root, name);
    if target.exists() {
        return Err(StorageError::AlreadyExists {
            name: name.to_string(),
        });
    }
    let stage = create_stage_path(root, name);
    fs::create_dir(&stage)?;
    let result = (|| -> Result<(), StorageError> {
        for (path, contents) in files {
            let target = stage.join(path);
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent)?;
            }
            write(&target, contents)?;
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

    /// The captured files as paths relative to the skill directory.
    pub(crate) fn into_files(self) -> Vec<(PathBuf, Vec<u8>)> {
        self.files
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
        self.restore_with(root, name, &mut write_bytes)
    }

    /// Put each captured file back with an atomic replace (so SKILL.md stays
    /// readable throughout), then remove whatever the failed mutation added.
    fn restore_with(
        &self,
        root: &Path,
        name: &str,
        write: WriteBytes<'_>,
    ) -> Result<(), std::io::Error> {
        let dir = skill_dir(root, name);
        fs::create_dir_all(&dir)?;
        for relative in &self.directories {
            let path = dir.join(relative);
            if fs::symlink_metadata(&path).is_ok_and(|metadata| !metadata.is_dir()) {
                fs::remove_file(&path)?;
            }
            fs::create_dir_all(&path)?;
        }
        for (relative, contents) in &self.files {
            let path = dir.join(relative);
            if fs::symlink_metadata(&path).is_ok_and(|metadata| metadata.is_dir()) {
                fs::remove_dir_all(&path)?;
            }
            replace_file_with(root, name, &path, contents, write)?;
        }
        let directories: HashSet<&Path> = self.directories.iter().map(PathBuf::as_path).collect();
        let files: HashSet<&Path> = self.files.iter().map(|(path, _)| path.as_path()).collect();
        remove_uncaptured(&dir, Path::new(""), &directories, &files)
    }
}

fn remove_uncaptured(
    dir: &Path,
    relative: &Path,
    directories: &HashSet<&Path>,
    files: &HashSet<&Path>,
) -> Result<(), std::io::Error> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let child = relative.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            if directories.contains(child.as_path()) {
                remove_uncaptured(&entry.path(), &child, directories, files)?;
            } else {
                fs::remove_dir_all(entry.path())?;
            }
        } else if !files.contains(child.as_path()) {
            fs::remove_file(entry.path())?;
        }
    }
    Ok(())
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
    replace_file_with(root, name, &resolved, content, &mut write_bytes)?;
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
            ..Default::default()
        };
        write_skill(tmp.path(), "foo", &fm, "# body\n", &sidecar, false).unwrap();
        let raw = read_skill_md(tmp.path(), "foo").unwrap();
        assert!(raw.contains("name: foo"));
        assert!(raw.contains("# body"));
        let sc = read_sidecar(tmp.path(), "foo").unwrap().unwrap();
        assert_eq!(sc.created_by_agent_id.as_deref(), Some("a1"));
    }

    #[test]
    fn update_publishes_exactly_the_measured_bytes() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        write_skill(
            root,
            "foo",
            &fm_with("foo", "before"),
            "old",
            &SaturnSidecar::default(),
            false,
        )
        .unwrap();
        let md = "---\nname: foo\ndescription: 'new'\n---\nこんにちは";
        let yaml = "updated_at: 200\n# keep formatting\n";
        let expected = skill_total_size_after_update(root, "foo", md, yaml, &[]).unwrap();
        replace_skill(root, "foo", md, yaml).unwrap();
        assert_eq!(read_skill_md(root, "foo").unwrap(), md);
        assert_eq!(fs::read_to_string(sidecar_path(root, "foo")).unwrap(), yaml);
        assert_eq!(skill_total_size(root, "foo").unwrap(), expected);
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
            &[
                (Path::new("SKILL.md"), b"skill".as_slice()),
                (Path::new("_saturn.yaml"), b"sidecar"),
                (Path::new("reference.md"), b"reference"),
            ],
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
    fn staged_files_create_validates_supporting_paths_before_staging() {
        let tmp = TempDir::new().unwrap();
        ensure_root(tmp.path()).unwrap();
        let before = tmp.path().read_dir().unwrap().count();
        for path in ["../escape.md", "./SKILL.md", "./_saturn.yaml", "a..b.md"] {
            let files = [
                (PathBuf::from("SKILL.md"), b"skill".to_vec()),
                (PathBuf::from(path), b"x".to_vec()),
            ];
            assert!(
                write_new_skill_files_atomically(tmp.path(), "foo", &files).is_err(),
                "{path}"
            );
            assert_eq!(tmp.path().read_dir().unwrap().count(), before, "{path}");
        }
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
    /// Writes the first half of the first file, waits while the other side
    /// observes the target, then finishes every write normally.
    fn pause_first_write(
        entered: Arc<std::sync::Barrier>,
        release: Arc<std::sync::Barrier>,
    ) -> impl FnMut(&mut fs::File, &[u8]) -> std::io::Result<()> {
        let mut paused = false;
        move |file, contents| {
            let (head, tail) = contents.split_at(contents.len() / 2);
            file.write_all(head)?;
            if !paused {
                paused = true;
                entered.wait();
                release.wait();
            }
            file.write_all(tail)
        }
    }

    fn assert_nothing_staged(root: &Path) {
        let staged: Vec<_> = fs::read_dir(root)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.contains(".replacing-"))
            .collect();
        assert!(staged.is_empty(), "staged files left behind: {staged:?}");
    }

    #[test]
    fn a_reader_during_a_skill_update_still_gets_the_whole_previous_skill_md() {
        let tmp = TempDir::new().unwrap();
        ensure_root(tmp.path()).unwrap();
        let root = tmp.path().to_path_buf();
        let sidecar = SaturnSidecar::default();
        write_skill(
            &root,
            "foo",
            &fm_with("foo", "old"),
            "old body\n",
            &sidecar,
            false,
        )
        .unwrap();
        let before =
            super::super::parser::parse_skill_md(&read_skill_md(&root, "foo").unwrap()).unwrap();

        let entered = Arc::new(std::sync::Barrier::new(2));
        let release = Arc::new(std::sync::Barrier::new(2));
        let writer = {
            let (root, entered, release) = (root.clone(), entered.clone(), release.clone());
            std::thread::spawn(move || {
                let mut write = pause_first_write(entered, release);
                replace_skill_with(
                    &root,
                    "foo",
                    &render_skill_md(&fm_with("foo", "new"), "new body\n").unwrap(),
                    &serde_norway::to_string(&SaturnSidecar::default()).unwrap(),
                    &mut write,
                )
            })
        };
        entered.wait();
        let during = read_skill_md(&root, "foo")
            .map(|raw| super::super::parser::parse_skill_md(&raw).map_err(|e| e.to_string()));
        release.wait();
        writer.join().unwrap().unwrap();

        let during = during
            .unwrap()
            .expect("SKILL.md parses while an update is mid-write");
        assert_eq!(during.body, before.body);
        assert_eq!(during.frontmatter.description.as_deref(), Some("old"));
        let after =
            super::super::parser::parse_skill_md(&read_skill_md(&root, "foo").unwrap()).unwrap();
        assert_eq!(after.body, "new body\n");
        assert_eq!(after.frontmatter.description.as_deref(), Some("new"));
        assert_nothing_staged(&root);
    }

    #[test]
    fn rollback_restores_the_snapshot_and_skill_md_stays_readable_throughout() {
        let tmp = TempDir::new().unwrap();
        ensure_root(tmp.path()).unwrap();
        let root = tmp.path().to_path_buf();
        let sidecar = SaturnSidecar::default();
        write_skill(
            &root,
            "foo",
            &fm_with("foo", "old"),
            "old body\n",
            &sidecar,
            false,
        )
        .unwrap();
        write_supporting_file(&root, "foo", "keep.md", b"keep").unwrap();
        let before = read_skill_md(&root, "foo").unwrap();
        let snapshot = SkillSnapshot::capture(&root, "foo").unwrap();
        // The failed mutation rewrote SKILL.md, changed a file and added more.
        write_skill(
            &root,
            "foo",
            &fm_with("foo", "failed"),
            "failed\n",
            &sidecar,
            true,
        )
        .unwrap();
        write_supporting_file(&root, "foo", "keep.md", b"changed").unwrap();
        write_supporting_file(&root, "foo", "added/extra.md", b"extra").unwrap();

        let entered = Arc::new(std::sync::Barrier::new(2));
        let release = Arc::new(std::sync::Barrier::new(2));
        let restorer = {
            let (root, entered, release) = (root.clone(), entered.clone(), release.clone());
            std::thread::spawn(move || {
                let mut write = pause_first_write(entered, release);
                snapshot.restore_with(&root, "foo", &mut write)
            })
        };
        entered.wait();
        let during = read_skill_md(&root, "foo")
            .map(|raw| super::super::parser::parse_skill_md(&raw).map_err(|e| e.to_string()));
        release.wait();
        restorer.join().unwrap().unwrap();

        during
            .unwrap()
            .expect("SKILL.md exists and parses while a rollback is mid-write");
        assert_eq!(read_skill_md(&root, "foo").unwrap(), before);
        assert_eq!(
            read_supporting_file(&root, "foo", "keep.md").unwrap(),
            b"keep"
        );
        assert_eq!(
            list_supporting_files(&root, "foo").unwrap(),
            vec![("keep.md".to_string(), 4)]
        );
        assert!(!skill_dir(&root, "foo").join("added").exists());
        assert_nothing_staged(&root);
    }

    #[test]
    fn a_failed_replacement_keeps_the_target_and_cleans_up_its_staged_file() {
        let tmp = TempDir::new().unwrap();
        ensure_root(tmp.path()).unwrap();
        let root = tmp.path().to_path_buf();
        let sidecar = SaturnSidecar::default();
        write_skill(
            &root,
            "foo",
            &fm_with("foo", "old"),
            "old body\n",
            &sidecar,
            false,
        )
        .unwrap();
        let before = read_skill_md(&root, "foo").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(
                skill_md_path(&root, "foo"),
                fs::Permissions::from_mode(0o640),
            )
            .unwrap();
        }

        let error = replace_skill_with(
            &root,
            "foo",
            &render_skill_md(&fm_with("foo", "new"), "new body\n").unwrap(),
            &serde_norway::to_string(&sidecar).unwrap(),
            &mut |_, _| Err(std::io::Error::other("injected write failure")),
        )
        .unwrap_err();
        assert!(matches!(error, StorageError::Io(_)));
        assert_eq!(read_skill_md(&root, "foo").unwrap(), before);
        assert_nothing_staged(&root);

        write_skill(
            &root,
            "foo",
            &fm_with("foo", "new"),
            "new body\n",
            &sidecar,
            true,
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(skill_md_path(&root, "foo"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(
                mode & 0o777,
                0o640,
                "the replaced SKILL.md keeps its permissions"
            );
        }
    }
}
