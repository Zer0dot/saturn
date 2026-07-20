//! The `/data` ext4 block image.
//!
//! `/data` is a guest-owned filesystem (not a host virtiofs share) so the guest
//! can own files as its non-root `agent` user without a host subuid range. We
//! create the image sparse on first run and let the guest format intent live in
//! a real ext4 it controls.

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{bail, Context, Result};

/// Apparent size of the `/data` image. Sparse — only written blocks consume host
/// space — so this is a ceiling, not an upfront allocation.
const DATA_IMAGE_BYTES: u64 = 8 * 1024 * 1024 * 1024; // 8 GiB

/// Apparent size of the boot-env image (macOS): enough for env.sh + netcfg.py
/// plus ext4 overhead. Sparse.
const BOOTENV_IMAGE_BYTES: u64 = 16 * 1024 * 1024; // 16 MiB

/// Ensure an ext4 filesystem image exists at `path`, creating + formatting it on
/// first use. No-op if already present (the guest's persistent state lives here).
pub fn ensure_ext4(path: &Path) -> Result<()> {
    if path.exists() {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        // 0700: the image holds the guest's whole plaintext /data.
        create_private_dir(parent).with_context(|| format!("creating {}", parent.display()))?;
    }
    provision_image(path, &host_mkfs())
}

/// Resolve `mkfs.ext4` from env / bundle / PATH for a live run.
fn host_mkfs() -> PathBuf {
    resolve_mkfs(
        |k| std::env::var(k).ok(),
        std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(Path::to_path_buf))
            .as_deref(),
        |p| p.is_file(),
    )
}

/// Build a fresh ext4 image at `image` pre-populated from `src_dir` (env.sh +
/// netcfg.py) via `mkfs.ext4 -d` — no host mount needed. macOS delivers the boot
/// env this way because HVF won't attach a secondary virtio-fs share. The image
/// carries the `0600` secrets, so it is owner-only and rebuilt every boot.
pub fn build_bootenv_image(src_dir: &Path, image: &Path) -> Result<()> {
    // Stale image from a prior boot must not survive: rebuild from scratch so the
    // secrets and env always match this run.
    let _ = std::fs::remove_file(image);
    provision_bootenv(src_dir, image, &host_mkfs())
}

/// Build the image, removing it on ANY failure (a half-written image would be a
/// corrupt secret carrier the guest can't source). Mirrors `provision_image`.
fn provision_bootenv(src_dir: &Path, image: &Path, mkfs: &Path) -> Result<()> {
    populate_bootenv_image(src_dir, image, mkfs).inspect_err(|_| {
        let _ = std::fs::remove_file(image);
    })
}

fn populate_bootenv_image(src_dir: &Path, image: &Path, mkfs: &Path) -> Result<()> {
    let f = create_private_file(image).with_context(|| format!("creating {}", image.display()))?;
    f.set_len(BOOTENV_IMAGE_BYTES)
        .with_context(|| format!("sizing {}", image.display()))?;
    drop(f);
    // create() honors the 0600 mode only on first creation; force it in case a
    // looser-mode file was reused — this image carries the plaintext secrets.
    set_private_mode(image)?;
    // -d populates the filesystem from src_dir at format time; -F formats a plain
    // file; -q quiet.
    let status = Command::new(mkfs)
        .args(["-F", "-q", "-d"])
        .arg(src_dir)
        .arg(image)
        .status()
        .with_context(|| format!("running {}", mkfs.display()))?;
    if !status.success() {
        bail!("{} failed building bootenv image", mkfs.display());
    }
    Ok(())
}

/// Create + format a fresh image, removing it on ANY failure once it exists: a
/// leftover unformatted or half-formatted file satisfies the exists()
/// short-circuit in `ensure_ext4` on the next run and would boot as a corrupt
/// /data instead of re-formatting.
fn provision_image(path: &Path, mkfs: &Path) -> Result<()> {
    format_new_image(path, mkfs).inspect_err(|_| {
        let _ = std::fs::remove_file(path);
    })
}

fn format_new_image(path: &Path, mkfs: &Path) -> Result<()> {
    // 0600 at creation (not chmod-after): the image is the guest's entire ext4
    // /data — agent history, uploads, SQLite — owner-only like the secrets file.
    let f = create_private_file(path).with_context(|| format!("creating {}", path.display()))?;
    // Sparse-allocate: set length; unwritten blocks cost nothing.
    f.set_len(DATA_IMAGE_BYTES)
        .with_context(|| format!("sizing {}", path.display()))?;
    drop(f);

    // -F: format a plain file without prompting; -q: quiet.
    let status = Command::new(mkfs)
        .args(["-F", "-q"])
        .arg(path)
        .status()
        .with_context(|| {
            format!(
                "running {} — install e2fsprogs, or point SATURN_MKFS_EXT4 at a \
                 working mkfs.ext4",
                mkfs.display()
            )
        })?;
    if !status.success() {
        bail!("{} failed on {}", mkfs.display(), path.display());
    }
    Ok(())
}

#[cfg(unix)]
fn create_private_file(path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)
}

#[cfg(not(unix))]
fn create_private_file(path: &Path) -> std::io::Result<std::fs::File> {
    std::fs::File::create(path)
}

/// Force `0600` on `path` (create() honors mode only on first creation).
#[cfg(unix)]
fn set_private_mode(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    Ok(())
}

#[cfg(not(unix))]
fn set_private_mode(_path: &Path) -> Result<()> {
    Ok(())
}

#[cfg(unix)]
fn create_private_dir(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    // Mode applies only to components this call creates; existing dirs keep theirs.
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
}

#[cfg(not(unix))]
fn create_private_dir(path: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(path)
}

/// Locate `mkfs.ext4`. Resolution order:
/// `SATURN_MKFS_EXT4` env override → the copy bundled in the packaged app
/// (`$APPDIR/usr/sbin`, set by the AppImage runtime / AppRun) → the same
/// bundled copy relative to the running binary (extracted tarball invoked
/// without AppRun) → each `PATH` entry → `/usr/sbin`, `/sbin` (present on most
/// distros but off user PATHs) → the bare name, preserving the plain
/// "not found" failure mode.
fn resolve_mkfs(
    get_env: impl Fn(&str) -> Option<String>,
    exe_dir: Option<&Path>,
    exists: impl Fn(&Path) -> bool,
) -> PathBuf {
    if let Some(explicit) = get_env("SATURN_MKFS_EXT4") {
        return PathBuf::from(explicit);
    }
    if let Some(appdir) = get_env("APPDIR") {
        let bundled = Path::new(&appdir).join("usr/sbin/mkfs.ext4");
        if exists(&bundled) {
            return bundled;
        }
    }
    if let Some(dir) = exe_dir {
        let sibling = dir.join("../sbin/mkfs.ext4");
        if exists(&sibling) {
            return sibling;
        }
    }
    for entry in get_env("PATH").unwrap_or_default().split(':') {
        if entry.is_empty() {
            continue;
        }
        let candidate = Path::new(entry).join("mkfs.ext4");
        if exists(&candidate) {
            return candidate;
        }
    }
    for sbin in ["/usr/sbin/mkfs.ext4", "/sbin/mkfs.ext4"] {
        let candidate = Path::new(sbin);
        if exists(candidate) {
            return candidate.to_path_buf();
        }
    }
    PathBuf::from("mkfs.ext4")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn no_env(_: &str) -> Option<String> {
        None
    }

    fn scratch() -> PathBuf {
        let mut s = [0u8; 8];
        getrandom::fill(&mut s).unwrap();
        let dir = std::env::temp_dir().join(format!("saturn-disk-test-{}", hex::encode(s)));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[cfg(unix)]
    #[test]
    fn image_is_created_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        // `true` (PATH-resolved) stands in for mkfs: exits 0 without touching the
        // file's mode, so the assertion pins create-time perms, not mkfs behavior.
        let img = scratch().join("data.img");
        provision_image(&img, Path::new("true")).unwrap();
        let mode = std::fs::metadata(&img).unwrap().permissions().mode();
        assert_eq!(
            mode & 0o777,
            0o600,
            "data.img must not be group/other readable"
        );
    }

    #[test]
    fn spawn_failure_removes_the_unformatted_image() {
        // A missing mkfs binary must not leave a zero-filled file behind: the
        // exists() short-circuit would then boot it as a corrupt /data forever.
        let img = scratch().join("data.img");
        let err = provision_image(&img, Path::new("/nonexistent/mkfs.ext4"));
        assert!(err.is_err());
        assert!(
            !img.exists(),
            "a failed format must leave no image to reuse"
        );
    }

    #[cfg(unix)]
    #[test]
    fn bootenv_image_is_created_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        // `true` stands in for mkfs: exits 0 without touching the file's mode, so
        // this pins create-time perms. The secret env rides this image.
        let dir = scratch();
        let img = dir.join("bootenv.img");
        provision_bootenv(&dir, &img, Path::new("true")).unwrap();
        let mode = std::fs::metadata(&img).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "bootenv.img carries secrets — owner-only");
    }

    #[test]
    fn bootenv_spawn_failure_removes_the_image() {
        // A failed mkfs must leave no partial secret carrier behind.
        let dir = scratch();
        let img = dir.join("bootenv.img");
        let err = provision_bootenv(&dir, &img, Path::new("/nonexistent/mkfs.ext4"));
        assert!(err.is_err());
        assert!(!img.exists(), "a failed build must leave no image");
    }

    #[cfg(unix)]
    #[test]
    fn build_bootenv_replaces_a_stale_looser_mode_image() {
        use std::os::unix::fs::PermissionsExt;
        // A leftover world-readable image from a prior boot must be rebuilt AND
        // re-tightened to 0600 — create() alone keeps a reused file's old mode.
        let dir = scratch();
        let img = dir.join("bootenv.img");
        std::fs::write(&img, b"stale-secret-from-last-boot").unwrap();
        std::fs::set_permissions(&img, std::fs::Permissions::from_mode(0o644)).unwrap();
        provision_bootenv(&dir, &img, Path::new("true")).unwrap();
        // `true` no-ops mkfs, but populate truncates+resizes first, so the stale
        // bytes are gone and the file is the fresh sparse size.
        assert_eq!(std::fs::metadata(&img).unwrap().len(), BOOTENV_IMAGE_BYTES);
        assert_eq!(
            std::fs::metadata(&img).unwrap().permissions().mode() & 0o777,
            0o600,
            "reused image must be re-tightened to owner-only"
        );
    }

    #[test]
    fn env_override_wins_even_when_missing() {
        // An explicit override is honored verbatim — if it's broken the run
        // fails loudly rather than silently using a different binary.
        let mkfs = resolve_mkfs(
            |k| (k == "SATURN_MKFS_EXT4").then(|| "/opt/custom/mkfs".into()),
            None,
            |_| false,
        );
        assert_eq!(mkfs, PathBuf::from("/opt/custom/mkfs"));
    }

    #[test]
    fn appdir_bundle_preferred_when_present() {
        let mkfs = resolve_mkfs(
            |k| (k == "APPDIR").then(|| "/tmp/mount".into()),
            None,
            |p| p == Path::new("/tmp/mount/usr/sbin/mkfs.ext4"),
        );
        assert_eq!(mkfs, PathBuf::from("/tmp/mount/usr/sbin/mkfs.ext4"));
    }

    #[test]
    fn appdir_missing_falls_through_to_path() {
        let mkfs = resolve_mkfs(
            |k| match k {
                "APPDIR" => Some("/tmp/mount".into()),
                "PATH" => Some("/usr/bin:/bin".into()),
                _ => None,
            },
            None,
            |p| p == Path::new("/usr/bin/mkfs.ext4"),
        );
        assert_eq!(mkfs, PathBuf::from("/usr/bin/mkfs.ext4"));
    }

    #[test]
    fn exe_relative_sbin_serves_extracted_tarball() {
        let mkfs = resolve_mkfs(no_env, Some(Path::new("/opt/saturn/usr/bin")), |p| {
            p == Path::new("/opt/saturn/usr/bin/../sbin/mkfs.ext4")
        });
        assert_eq!(mkfs, PathBuf::from("/opt/saturn/usr/bin/../sbin/mkfs.ext4"));
    }

    #[test]
    fn sbin_fallback_when_off_path() {
        // Distros commonly keep /usr/sbin off user PATHs; the fallback still
        // finds the system binary there.
        let mkfs = resolve_mkfs(
            |k| (k == "PATH").then(|| "/usr/bin:/bin".into()),
            None,
            |p| p == Path::new("/usr/sbin/mkfs.ext4"),
        );
        assert_eq!(mkfs, PathBuf::from("/usr/sbin/mkfs.ext4"));
    }

    #[test]
    fn bare_name_when_nothing_found() {
        let mkfs = resolve_mkfs(no_env, None, |_| false);
        assert_eq!(mkfs, PathBuf::from("mkfs.ext4"));
    }
}
