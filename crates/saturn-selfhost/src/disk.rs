//! The `/data` ext4 block image.
//!
//! `/data` is a guest-owned filesystem (not a host virtiofs share) so the guest
//! can own files as its non-root `agent` user without a host subuid range. We
//! create the image sparse on first run and let the guest format intent live in
//! a real ext4 it controls. Resizes run host-side on the unmounted image
//! (e2fsck + resize2fs) and are grow-only — shrink requests are refused.

use std::fs::File;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{bail, Context, Result};

const GIB: u64 = 1024 * 1024 * 1024;

/// Default apparent size of the `/data` image. Sparse — only written blocks
/// consume host space — so this is a ceiling, not an upfront allocation.
const DEFAULT_DATA_IMAGE_BYTES: u64 = 8 * GIB;

/// Apparent size of the boot-env image (macOS): enough for env.sh + netcfg.py
/// plus ext4 overhead. Sparse.
const BOOTENV_IMAGE_BYTES: u64 = 16 * 1024 * 1024; // 16 MiB

/// Ensure an ext4 filesystem image exists at `path` (formatting on first use)
/// and matches `size_gib` when given. Grow-only: a request below the current
/// size is refused, never applied. `None` leaves an existing image untouched.
pub fn ensure_ext4(path: &Path, size_gib: Option<u64>) -> Result<()> {
    let requested = requested_bytes(size_gib)?;
    if path.exists() {
        return match requested {
            Some(bytes) => grow_to(path, bytes, &host_tools()),
            None => Ok(()),
        };
    }
    if let Some(parent) = path.parent() {
        // 0700: the image holds the guest's whole plaintext /data.
        create_private_dir(parent).with_context(|| format!("creating {}", parent.display()))?;
    }
    provision_image(
        path,
        requested.unwrap_or(DEFAULT_DATA_IMAGE_BYTES),
        &host_tool("mkfs.ext4", "SATURN_MKFS_EXT4"),
    )
}

fn requested_bytes(size_gib: Option<u64>) -> Result<Option<u64>> {
    size_gib
        .map(|g| {
            g.checked_mul(GIB)
                .with_context(|| format!("data size {g} GiB overflows"))
        })
        .transpose()
}

#[cfg(target_os = "linux")]
pub fn resize_locked(file: &File, size_gib: Option<u64>) -> Result<()> {
    use std::os::fd::AsRawFd;
    if let Some(bytes) = requested_bytes(size_gib)? {
        let path = PathBuf::from(format!("/proc/self/fd/{}", file.as_raw_fd()));
        resize(&path, bytes, &host_tools(), Some(file))?;
    }
    Ok(())
}

/// The e2fsprogs binaries a resize needs, resolved for a live run.
struct Tools {
    e2fsck: PathBuf,
    resize2fs: PathBuf,
}

fn host_tools() -> Tools {
    Tools {
        e2fsck: host_tool("e2fsck", "SATURN_E2FSCK"),
        resize2fs: host_tool("resize2fs", "SATURN_RESIZE2FS"),
    }
}

/// Resolve an e2fsprogs binary from env / bundle / PATH for a live run.
fn host_tool(bin: &str, env_key: &str) -> PathBuf {
    resolve_tool(
        bin,
        env_key,
        |k| std::env::var(k).ok(),
        std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(Path::to_path_buf))
            .as_deref(),
        |p| p.is_file(),
    )
}

/// Grow image + filesystem to exactly `bytes`. Never shrinks and never deletes
/// on failure: unlike first-run provisioning, the image holds user data.
fn grow_to(path: &Path, bytes: u64, tools: &Tools) -> Result<()> {
    resize(path, bytes, tools, None)
}

fn resize(path: &Path, bytes: u64, tools: &Tools, guard: Option<&File>) -> Result<()> {
    let metadata = || match guard {
        Some(file) => file.metadata(),
        None => std::fs::metadata(path),
    };
    let current = metadata()
        .with_context(|| format!("reading {}", path.display()))?
        .len();
    if bytes == current {
        return Ok(());
    }
    if bytes < current {
        bail!(
            "data image {} is already {} — shrinking is unsupported; pass \
             --size {} or more, or omit the flag",
            path.display(),
            fmt_size(current),
            current.div_ceil(GIB)
        );
    }
    // resize2fs refuses an unchecked filesystem; must precede the resize.
    run_fsck(&tools.e2fsck, path, guard)?;
    let set_len = |bytes| match guard {
        Some(file) => file.set_len(bytes).context("sizing the locked data image"),
        None => set_image_len(path, bytes),
    };
    set_len(bytes)?;
    if let Err(e) = run_resize(&tools.resize2fs, path, guard) {
        // Restore file len == fs size so the next run re-enters this grow path
        // instead of no-opping on an image whose fs never grew.
        let _ = set_len(current);
        return Err(e);
    }
    Ok(())
}

/// Extend/truncate the image file without touching its contents.
fn set_image_len(path: &Path, bytes: u64) -> Result<()> {
    std::fs::OpenOptions::new()
        .write(true)
        .open(path)
        .and_then(|f| f.set_len(bytes))
        .with_context(|| format!("sizing {}", path.display()))
}

/// `e2fsck -f -p`: forced non-interactive check. Preen exits 0 (clean), 1
/// (fixed), 2 (fixed, reboot advised — moot offline); higher left real damage.
fn disk_tool(bin: &Path, guard: Option<&File>) -> Command {
    use std::os::{fd::AsRawFd, unix::process::CommandExt};

    let mut command = Command::new(bin);
    if let Some(guard) = guard {
        let fd = guard.as_raw_fd();
        // Keep the image lock through exec, even if the launcher is killed.
        unsafe {
            command.pre_exec(move || {
                if libc::fcntl(fd, libc::F_SETFD, 0) == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    command
}

fn run_fsck(e2fsck: &Path, image: &Path, guard: Option<&File>) -> Result<()> {
    let status = disk_tool(e2fsck, guard)
        .args(["-f", "-p"])
        .arg(image)
        .status()
        .with_context(|| {
            format!(
                "running {} — install e2fsprogs, or point SATURN_E2FSCK at a \
                 working e2fsck",
                e2fsck.display()
            )
        })?;
    match status.code() {
        Some(0..=2) => Ok(()),
        _ => bail!(
            "{} could not clean {} — refusing to resize a damaged filesystem",
            e2fsck.display(),
            image.display()
        ),
    }
}

/// `resize2fs` with no size argument grows the fs to the extended file length.
fn run_resize(resize2fs: &Path, image: &Path, guard: Option<&File>) -> Result<()> {
    let status = disk_tool(resize2fs, guard)
        .arg(image)
        .status()
        .with_context(|| {
            format!(
                "running {} — install e2fsprogs, or point SATURN_RESIZE2FS at a \
             working resize2fs",
                resize2fs.display()
            )
        })?;
    if !status.success() {
        bail!("{} failed on {}", resize2fs.display(), image.display());
    }
    Ok(())
}

/// Whole GiB where exact, raw bytes otherwise — for error messages.
fn fmt_size(bytes: u64) -> String {
    if bytes.is_multiple_of(GIB) {
        format!("{} GiB", bytes / GIB)
    } else {
        format!("{bytes} bytes")
    }
}

/// Build a fresh ext4 image at `image` pre-populated from `src_dir` (env.sh +
/// netcfg.py) via `mkfs.ext4 -d` — no host mount needed. macOS delivers the boot
/// env this way because HVF won't attach a secondary virtio-fs share. The image
/// carries the `0600` secrets, so it is owner-only and rebuilt every boot.
pub fn build_bootenv_image(src_dir: &Path, image: &Path) -> Result<()> {
    // Stale image from a prior boot must not survive: rebuild from scratch so the
    // secrets and env always match this run.
    let _ = std::fs::remove_file(image);
    provision_bootenv(src_dir, image, &host_tool("mkfs.ext4", "SATURN_MKFS_EXT4"))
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
fn provision_image(path: &Path, bytes: u64, mkfs: &Path) -> Result<()> {
    format_new_image(path, bytes, mkfs).inspect_err(|_| {
        let _ = std::fs::remove_file(path);
    })
}

fn format_new_image(path: &Path, bytes: u64, mkfs: &Path) -> Result<()> {
    // 0600 at creation (not chmod-after): the image is the guest's entire ext4
    // /data — agent history, uploads, SQLite — owner-only like the secrets file.
    let f = create_private_file(path).with_context(|| format!("creating {}", path.display()))?;
    // Sparse-allocate: set length; unwritten blocks cost nothing.
    f.set_len(bytes)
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

/// Locate an e2fsprogs binary. Resolution order:
/// `env_key` override → the copy bundled in the packaged app
/// (`$APPDIR/usr/sbin`, set by the AppImage runtime / AppRun) → the same
/// bundled copy relative to the running binary (extracted tarball invoked
/// without AppRun) → each `PATH` entry → `/usr/sbin`, `/sbin` (present on most
/// distros but off user PATHs) → the bare name, preserving the plain
/// "not found" failure mode.
fn resolve_tool(
    bin: &str,
    env_key: &str,
    get_env: impl Fn(&str) -> Option<String>,
    exe_dir: Option<&Path>,
    exists: impl Fn(&Path) -> bool,
) -> PathBuf {
    if let Some(explicit) = get_env(env_key) {
        return PathBuf::from(explicit);
    }
    if let Some(appdir) = get_env("APPDIR") {
        let bundled = Path::new(&appdir).join("usr/sbin").join(bin);
        if exists(&bundled) {
            return bundled;
        }
    }
    if let Some(dir) = exe_dir {
        let sibling = dir.join("../sbin").join(bin);
        if exists(&sibling) {
            return sibling;
        }
    }
    for entry in get_env("PATH").unwrap_or_default().split(':') {
        if entry.is_empty() {
            continue;
        }
        let candidate = Path::new(entry).join(bin);
        if exists(&candidate) {
            return candidate;
        }
    }
    for sbin in ["/usr/sbin", "/sbin"] {
        let candidate = Path::new(sbin).join(bin);
        if exists(&candidate) {
            return candidate;
        }
    }
    PathBuf::from(bin)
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

    /// Small apparent size for image tests — sparse, but keep temp dirs gentle.
    const TEST_BYTES: u64 = 16 * 1024 * 1024;

    /// A stub tool that exits with `code` — pins exit-code handling without a
    /// real e2fsprogs install. Written by a child shell: writing from this
    /// process leaks the write fd into concurrently forked tests, whose
    /// fork-to-exec window makes our later exec fail ETXTBSY.
    #[cfg(unix)]
    fn exit_stub(dir: &Path, code: u8) -> PathBuf {
        let path = dir.join(format!("exit{code}.sh"));
        let status = Command::new("sh")
            .arg("-c")
            .arg(format!(
                "printf '#!/bin/sh\\nexit {code}\\n' > \"$1\" && chmod 755 \"$1\""
            ))
            .arg("sh")
            .arg(&path)
            .status()
            .unwrap();
        assert!(status.success());
        path
    }

    #[cfg(unix)]
    #[test]
    fn image_is_created_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        // `true` (PATH-resolved) stands in for mkfs: exits 0 without touching the
        // file's mode, so the assertion pins create-time perms, not mkfs behavior.
        let img = scratch().join("data.img");
        provision_image(&img, TEST_BYTES, Path::new("true")).unwrap();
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
        let err = provision_image(&img, TEST_BYTES, Path::new("/nonexistent/mkfs.ext4"));
        assert!(err.is_err());
        assert!(
            !img.exists(),
            "a failed format must leave no image to reuse"
        );
    }

    #[cfg(unix)]
    fn stub_tools(e2fsck: PathBuf, resize2fs: PathBuf) -> Tools {
        Tools { e2fsck, resize2fs }
    }

    #[cfg(unix)]
    fn sized_image(dir: &Path, bytes: u64) -> PathBuf {
        let img = dir.join("data.img");
        provision_image(&img, bytes, Path::new("true")).unwrap();
        img
    }

    #[cfg(unix)]
    #[test]
    fn grow_extends_the_image() {
        let dir = scratch();
        let img = sized_image(&dir, TEST_BYTES);
        let tools = stub_tools("true".into(), "true".into());
        grow_to(&img, TEST_BYTES * 2, &tools).unwrap();
        assert_eq!(std::fs::metadata(&img).unwrap().len(), TEST_BYTES * 2);
    }

    #[cfg(unix)]
    #[test]
    fn equal_size_is_a_noop() {
        // Broken tool paths prove neither e2fsck nor resize2fs is invoked.
        let dir = scratch();
        let img = sized_image(&dir, TEST_BYTES);
        let tools = stub_tools("/nonexistent/e2fsck".into(), "/nonexistent/r2fs".into());
        grow_to(&img, TEST_BYTES, &tools).unwrap();
        assert_eq!(std::fs::metadata(&img).unwrap().len(), TEST_BYTES);
    }

    #[cfg(unix)]
    #[test]
    fn shrink_is_refused_and_names_the_current_size() {
        let dir = scratch();
        let img = sized_image(&dir, 2 * GIB);
        let tools = stub_tools("true".into(), "true".into());
        let err = grow_to(&img, GIB, &tools).unwrap_err().to_string();
        assert!(err.contains("shrinking is unsupported"), "{err}");
        assert!(err.contains("2 GiB"), "should name the current size: {err}");
        assert_eq!(
            std::fs::metadata(&img).unwrap().len(),
            2 * GIB,
            "a refused shrink must not touch the image"
        );
    }

    #[cfg(unix)]
    #[test]
    fn fsck_corrected_exit_codes_still_grow() {
        // Preen exit 1/2 mean "fixed" — the resize must proceed.
        let dir = scratch();
        for code in [1u8, 2] {
            let img = sized_image(&dir, TEST_BYTES);
            let tools = stub_tools(exit_stub(&dir, code), "true".into());
            grow_to(&img, TEST_BYTES * 2, &tools).unwrap();
            assert_eq!(std::fs::metadata(&img).unwrap().len(), TEST_BYTES * 2);
            std::fs::remove_file(&img).unwrap();
        }
    }

    #[cfg(unix)]
    #[test]
    fn fsck_damage_aborts_without_touching_the_image() {
        let dir = scratch();
        let img = sized_image(&dir, TEST_BYTES);
        let tools = stub_tools(exit_stub(&dir, 4), "true".into());
        let err = grow_to(&img, TEST_BYTES * 2, &tools)
            .unwrap_err()
            .to_string();
        assert!(err.contains("damaged"), "{err}");
        assert_eq!(
            std::fs::metadata(&img).unwrap().len(),
            TEST_BYTES,
            "an aborted grow must leave the image length unchanged"
        );
    }

    #[cfg(unix)]
    #[test]
    fn resize_failure_restores_the_old_length() {
        // File len must track fs size, or the next run's equal-size check would
        // no-op on an image whose filesystem never grew.
        let dir = scratch();
        let img = sized_image(&dir, TEST_BYTES);
        let tools = stub_tools("true".into(), exit_stub(&dir, 1));
        assert!(grow_to(&img, TEST_BYTES * 2, &tools).is_err());
        assert_eq!(std::fs::metadata(&img).unwrap().len(), TEST_BYTES);
        assert!(img.exists(), "a failed grow must never delete user data");
    }

    #[cfg(unix)]
    #[test]
    fn first_boot_honors_a_requested_size() {
        // ensure_ext4 resolves mkfs via env/PATH; `true` on PATH would not be
        // found under the name mkfs.ext4, so drive provision_image directly.
        let img = scratch().join("data.img");
        provision_image(&img, 2 * GIB, Path::new("true")).unwrap();
        assert_eq!(std::fs::metadata(&img).unwrap().len(), 2 * GIB);
    }

    #[test]
    fn oversized_request_is_a_clean_error() {
        // u64::MAX GiB would overflow the byte multiply.
        let img = scratch().join("data.img");
        let err = ensure_ext4(&img, Some(u64::MAX)).unwrap_err().to_string();
        assert!(err.contains("overflows"), "{err}");
        assert!(!img.exists());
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

    fn resolve_mkfs(
        get_env: impl Fn(&str) -> Option<String>,
        exe_dir: Option<&Path>,
        exists: impl Fn(&Path) -> bool,
    ) -> PathBuf {
        resolve_tool("mkfs.ext4", "SATURN_MKFS_EXT4", get_env, exe_dir, exists)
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
    fn per_tool_env_overrides_are_distinct() {
        // SATURN_RESIZE2FS must never leak onto e2fsck (or vice versa).
        let resize = resolve_tool(
            "resize2fs",
            "SATURN_RESIZE2FS",
            |k| (k == "SATURN_RESIZE2FS").then(|| "/opt/custom/r2fs".into()),
            None,
            |_| false,
        );
        assert_eq!(resize, PathBuf::from("/opt/custom/r2fs"));
        let fsck = resolve_tool(
            "e2fsck",
            "SATURN_E2FSCK",
            |k| (k == "SATURN_RESIZE2FS").then(|| "/opt/custom/r2fs".into()),
            None,
            |_| false,
        );
        assert_eq!(fsck, PathBuf::from("e2fsck"));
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
