use super::package::{check_path, PackageFile, MAX_BYTES, MAX_ENTRIES, MAX_MANIFEST};
use crate::tools::{protected::ProtectedPaths, sandbox::SandboxPolicy};
use rustix::fs::{openat, openat2, Dir, Mode, OFlags, ResolveFlags, CWD};
use std::fs::File;
use std::io::Read;
use std::os::fd::AsRawFd;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path};

/// Open every selected path relative to the same pinned root. A file swapped
/// after enumeration must still be beneath that root, without links or mounts.
pub(super) fn read(
    workspace: &Path,
    directory: &Path,
    sandbox: &SandboxPolicy,
    protected: &ProtectedPaths,
    descriptors: &File,
) -> Result<Vec<PackageFile>, String> {
    let relative = if directory.is_absolute() {
        directory
            .strip_prefix(workspace)
            .map_err(|_| "package must be in caller workspace")?
    } else {
        directory
    };
    if !workspace.is_absolute()
        || workspace.components().any(|c| c == Component::ParentDir)
        || relative
            .components()
            .any(|c| !matches!(c, Component::Normal(_) | Component::CurDir))
    {
        return Err("package must be in caller workspace".into());
    }
    let absolute = workspace.join(relative);
    if protected.is_protected_canonical(&absolute)
        || (sandbox.enabled
            && !sandbox
                .allowed_roots
                .iter()
                .any(|root| absolute.starts_with(root)))
    {
        return Err("package path denied by caller filesystem policy".into());
    }
    let workspace = openat2(
        CWD,
        workspace,
        OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::NO_SYMLINKS,
    )
    .map_err(|e| format!("cannot open caller workspace: {e}"))?;
    let flags = ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_XDEV;
    let root = openat2(
        workspace,
        if relative.as_os_str().is_empty() {
            Path::new(".")
        } else {
            relative
        },
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
        flags,
    )
    .map_err(|e| format!("cannot open package directory: {e}"))?;
    let mut todo = vec![String::new()];
    let mut files = Vec::new();
    let mut total = 0;
    let mut count = 0;
    while let Some(prefix) = todo.pop() {
        let dir = openat2(
            &root,
            if prefix.is_empty() { "." } else { &prefix },
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
            flags,
        )
        .map_err(|e| e.to_string())?;
        let mut empty = true;
        for entry in Dir::new(dir).map_err(|e| e.to_string())? {
            let entry = entry.map_err(|e| e.to_string())?;
            let leaf = entry
                .file_name()
                .to_str()
                .map_err(|_| "non UTF-8 package path")?;
            if matches!(leaf, "." | "..") {
                continue;
            }
            empty = false;
            count += 1;
            if count > MAX_ENTRIES {
                return Err("package exceeds 256 entries".into());
            }
            let path = if prefix.is_empty() {
                leaf.to_owned()
            } else {
                format!("{prefix}/{leaf}")
            };
            check_path(&path)?;
            if protected.is_protected_canonical(&absolute.join(&path)) {
                return Err("package contains a protected path".into());
            }
            // Inspect the pinned entry without opening devices or waiting on a FIFO.
            let pin = File::from(
                openat2(
                    &root,
                    path.as_str(),
                    OFlags::PATH | OFlags::CLOEXEC,
                    Mode::empty(),
                    flags,
                )
                .map_err(|e| format!("cannot open {path}: {e}"))?,
            );
            let m = pin.metadata().map_err(|e| e.to_string())?;
            if m.is_dir() {
                todo.push(path);
                continue;
            }
            if !m.is_file() || m.nlink() != 1 {
                return Err(format!("{path} is not a single-link regular file"));
            }
            let cap = if path == "tool.json" {
                MAX_MANIFEST.min(MAX_BYTES - total)
            } else {
                MAX_BYTES - total
            };
            if m.len() > cap as u64 {
                return Err("package exceeds size limit".into());
            }
            // Reopen only our own pinned inode, never an agent-selected name
            // after the type check. An entry racing to a device is never opened.
            let f = File::from(
                openat(
                    descriptors,
                    pin.as_raw_fd().to_string(),
                    OFlags::RDONLY | OFlags::CLOEXEC,
                    Mode::empty(),
                )
                .map_err(|e| e.to_string())?,
            );
            let unchanged = |m2: std::fs::Metadata| {
                m.ino() == m2.ino()
                    && m.dev() == m2.dev()
                    && m2.is_file()
                    && m2.nlink() == 1
                    && m.ctime() == m2.ctime()
                    && m.ctime_nsec() == m2.ctime_nsec()
                    && m.len() == m2.len()
            };
            if !unchanged(f.metadata().map_err(|e| e.to_string())?) {
                return Err("package changed during save".into());
            }
            let mut bytes = Vec::with_capacity(m.len() as usize);
            (&f).take(cap as u64 + 1)
                .read_to_end(&mut bytes)
                .map_err(|e| e.to_string())?;
            if bytes.len() > cap
                || bytes.len() as u64 != m.len()
                || !unchanged(f.metadata().map_err(|e| e.to_string())?)
            {
                return Err("package changed during save".into());
            }
            total += bytes.len();
            files.push(PackageFile {
                path,
                bytes,
                executable: m.mode() & 0o111 != 0,
            });
        }
        if empty && !prefix.is_empty() {
            return Err(format!("empty package directory not supported: {prefix}"));
        }
    }
    Ok(files)
}
