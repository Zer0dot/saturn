//! Owner-only file and directory primitives for launcher state.
//!
//! Every helper refuses to follow a symlink at the final path component.

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};

/// The sibling temp [`write_private_atomic`] stages through.
pub(crate) fn temp_path(path: &Path) -> PathBuf {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    path.with_file_name(format!(".{name}.tmp"))
}

/// Replace `path` with `bytes`, owner-only from creation and never torn: an
/// exclusive no-follow `0600` sibling temp, fsync, then rename over `path`.
pub(crate) fn write_private_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let tmp = temp_path(path);
    // A crashed earlier write may have left the temp; unlinking never follows.
    remove_if_exists(&tmp).with_context(|| format!("clearing {}", tmp.display()))?;
    let result = (|| -> Result<()> {
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .custom_flags(libc::O_NOFOLLOW)
            .mode(0o600)
            .open(&tmp)
            .with_context(|| format!("creating {}", tmp.display()))?;
        f.set_permissions(fs::Permissions::from_mode(0o600))?;
        f.write_all(bytes)?;
        f.sync_all()?;
        fs::rename(&tmp, path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result.with_context(|| format!("writing {}", path.display()))?;
    if let Some(parent) = path.parent() {
        if let Ok(dir) = File::open(parent) {
            let _ = dir.sync_all();
        }
    }
    Ok(())
}

/// Create or truncate `path` in place as exactly `0600`, without following a
/// symlink. For files an external tool then fills by path (mkfs images).
pub(crate) fn create_private_file(path: &Path) -> std::io::Result<File> {
    let f = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .custom_flags(libc::O_NOFOLLOW)
        .mode(0o600)
        .open(path)?;
    // create() honors mode only on first creation; force it on a reused file.
    f.set_permissions(fs::Permissions::from_mode(0o600))?;
    Ok(f)
}

/// Create `path` and missing parents; only newly created components get `0700`.
pub(crate) fn create_private_dirs(path: &Path) -> std::io::Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
}

/// Whether `dir` is a real directory owned by us with mode exactly `0700`;
/// `Ok(false)` when absent, `Err` when present but anything else.
pub(crate) fn check_owner_dir(dir: &Path) -> Result<bool> {
    match fs::symlink_metadata(dir) {
        Ok(meta) if is_owner_dir(&meta) && meta.mode() & 0o777 == 0o700 => Ok(true),
        Ok(_) => bail!("{} is not an owner-only (0700) directory", dir.display()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e).with_context(|| format!("inspecting {}", dir.display())),
    }
}

/// Create `dir` as `0700`, or accept an existing one only if it is already an
/// owner-only directory. Its parent must exist.
pub(crate) fn ensure_owner_dir(dir: &Path) -> Result<()> {
    match fs::DirBuilder::new().mode(0o700).create(dir) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e).with_context(|| format!("creating {}", dir.display())),
    }
    if !check_owner_dir(dir)? {
        bail!("{} vanished while being created", dir.display());
    }
    Ok(())
}

/// Like [`ensure_owner_dir`] (creating parents too), but re-tightens the mode
/// of an existing directory we own instead of refusing it.
pub(crate) fn ensure_private_dir(dir: &Path) -> Result<()> {
    create_private_dirs(dir).with_context(|| format!("creating {}", dir.display()))?;
    let meta =
        fs::symlink_metadata(dir).with_context(|| format!("inspecting {}", dir.display()))?;
    if !is_owner_dir(&meta) {
        bail!("{} is not a directory owned by this user", dir.display());
    }
    if meta.mode() & 0o777 != 0o700 {
        // Not a symlink (checked above), so this cannot chmod a redirected target.
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
            .with_context(|| format!("restricting {}", dir.display()))?;
    }
    Ok(())
}

fn is_owner_dir(meta: &fs::Metadata) -> bool {
    meta.file_type().is_dir() && meta.uid() == unsafe { libc::geteuid() }
}

/// `remove_file` that treats an already-absent path as success.
pub(crate) fn remove_if_exists(path: &Path) -> std::io::Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

/// A fresh, uniquely named directory under the system temp dir.
#[cfg(test)]
pub(crate) fn scratch() -> PathBuf {
    let mut s = [0u8; 8];
    getrandom::fill(&mut s).unwrap();
    let dir = std::env::temp_dir().join(format!("saturn-selfhost-test-{}", hex::encode(s)));
    fs::create_dir_all(&dir).unwrap();
    dir.canonicalize().unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn mode(path: &Path) -> u32 {
        fs::symlink_metadata(path).unwrap().mode() & 0o777
    }

    #[test]
    fn atomic_write_replaces_a_loose_file_owner_only_and_leaves_no_temp() {
        let dir = scratch();
        let path = dir.join("secret");
        fs::write(&path, b"old").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        fs::write(temp_path(&path), b"stale crash leftover").unwrap();
        write_private_atomic(&path, b"new").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"new");
        assert_eq!(mode(&path), 0o600);
        assert!(!temp_path(&path).exists());
    }

    #[test]
    fn atomic_write_replaces_a_symlink_without_writing_through_it() {
        let dir = scratch();
        let victim = dir.join("victim");
        fs::write(&victim, b"untouched").unwrap();
        let path = dir.join("secret");
        symlink(&victim, &path).unwrap();
        symlink(&victim, temp_path(&path)).unwrap();
        write_private_atomic(&path, b"new").unwrap();
        assert_eq!(fs::read(&victim).unwrap(), b"untouched");
        assert!(!fs::symlink_metadata(&path).unwrap().is_symlink());
        assert_eq!(fs::read(&path).unwrap(), b"new");
    }

    #[test]
    fn atomic_write_error_names_the_target_file() {
        let path = scratch().join("missing-dir").join("seal.json");
        let err = format!("{:#}", write_private_atomic(&path, b"x").unwrap_err());
        assert!(err.contains("seal.json"), "{err}");
        assert!(!err.contains("secrets"), "{err}");
    }

    #[test]
    fn create_private_file_refuses_symlinks_and_tightens_reused_files() {
        let dir = scratch();
        let victim = dir.join("victim");
        fs::write(&victim, b"untouched").unwrap();
        let link = dir.join("link.img");
        symlink(&victim, &link).unwrap();
        assert!(create_private_file(&link).is_err());
        assert_eq!(fs::read(&victim).unwrap(), b"untouched");
        fs::set_permissions(&victim, fs::Permissions::from_mode(0o644)).unwrap();
        create_private_file(&victim).unwrap();
        assert_eq!(mode(&victim), 0o600);
        assert_eq!(fs::read(&victim).unwrap(), b"");
    }

    #[test]
    fn owner_dir_accepts_only_real_0700_directories() {
        let dir = scratch();
        let fresh = dir.join("fresh");
        ensure_owner_dir(&fresh).unwrap();
        assert_eq!(mode(&fresh), 0o700);
        ensure_owner_dir(&fresh).unwrap();
        let loose = dir.join("loose");
        fs::create_dir(&loose).unwrap();
        fs::set_permissions(&loose, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(ensure_owner_dir(&loose).is_err());
        let link = dir.join("link");
        symlink(&fresh, &link).unwrap();
        assert!(ensure_owner_dir(&link).is_err());
        assert!(!check_owner_dir(&dir.join("absent")).unwrap());
    }

    #[test]
    fn private_dir_retightens_owned_dirs_but_refuses_symlinks() {
        let dir = scratch();
        let loose = dir.join("loose");
        fs::create_dir(&loose).unwrap();
        fs::set_permissions(&loose, fs::Permissions::from_mode(0o755)).unwrap();
        ensure_private_dir(&loose).unwrap();
        assert_eq!(mode(&loose), 0o700);
        let target = dir.join("target");
        fs::create_dir(&target).unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o755)).unwrap();
        let link = dir.join("link");
        symlink(&target, &link).unwrap();
        assert!(ensure_private_dir(&link).is_err());
        assert_eq!(mode(&target), 0o755, "symlink target must not be chmodded");
    }
}
