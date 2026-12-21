//! The `/data` ext4 block image.
//!
//! `/data` is a guest-owned filesystem (not a host virtiofs share) so the guest
//! `agent` user can own files without a host subuid range. The image is created
//! sparse on first run; resizes run host-side on the unmounted image and are
//! grow-only.

use std::fs::File;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{bail, Context, Result};

const GIB: u64 = 1024 * 1024 * 1024;

/// Default apparent size of the `/data` image. Sparse — only written blocks
/// consume host space — so this is a ceiling, not an upfront allocation.
const DEFAULT_DATA_IMAGE_BYTES: u64 = 8 * GIB;

/// Apparent size of the boot-env image (macOS): enough for env.sh and guest scripts
/// plus ext4 overhead. Sparse.
const BOOTENV_IMAGE_BYTES: u64 = 16 * 1024 * 1024; // 16 MiB

/// Ensure an ext4 filesystem image exists at `path` (formatting on first use)
/// and matches `size_gib` when given. Grow-only: a request below the current
/// size is refused, never applied. `None` leaves an existing image untouched.
pub fn ensure_ext4(path: &Path, size_gib: Option<u64>) -> Result<()> {
    let requested = requested_bytes(size_gib)?;
    if path.exists() {
        return match requested {
            Some(bytes) => resize(path, bytes, &host_tools(), None),
            None => Ok(()),
        };
    }
    if let Some(parent) = path.parent() {
        // 0700: the image holds the guest's whole plaintext /data.
        crate::fsutil::create_private_dirs(parent)
            .with_context(|| format!("creating {}", parent.display()))?;
    }
    provision_image(
        path,
        requested.unwrap_or(DEFAULT_DATA_IMAGE_BYTES),
        &host_tool(&MKFS),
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
        e2fsck: host_tool(&E2FSCK),
        resize2fs: host_tool(&RESIZE2FS),
    }
}

/// A helper binary's search order: `env_key` → `$APPDIR/<appdir>` → each
/// `<launcher dir>/<beside_exe>` → `PATH` → each `system` dir → the bare name.
pub(crate) struct Tool {
    pub bin: &'static str,
    pub env_key: &'static str,
    pub appdir: Option<&'static str>,
    pub beside_exe: &'static [&'static str],
    pub system: &'static [&'static str],
}

/// e2fsprogs: AppImage `usr/sbin`, extracted-tarball `../sbin`, and the system
/// sbin dirs that are often off user PATHs.
const fn e2fs(bin: &'static str, env_key: &'static str) -> Tool {
    Tool {
        bin,
        env_key,
        appdir: Some("usr/sbin"),
        beside_exe: &["../sbin"],
        system: &["/usr/sbin", "/sbin"],
    }
}

const MKFS: Tool = e2fs("mkfs.ext4", "SATURN_MKFS_EXT4");
const E2FSCK: Tool = e2fs("e2fsck", "SATURN_E2FSCK");
const RESIZE2FS: Tool = e2fs("resize2fs", "SATURN_RESIZE2FS");

/// Resolve `tool` from the live env and the running launcher's directory.
pub(crate) fn host_tool(tool: &Tool) -> PathBuf {
    let exe = std::env::current_exe().ok();
    locate(
        tool,
        |k| std::env::var(k).ok(),
        exe.as_deref().and_then(Path::parent),
        |p| p.is_file(),
    )
}

/// An explicit override is returned verbatim, even when missing, so a broken
/// one fails loudly; the bare name keeps a plain not-found failure.
fn locate(
    tool: &Tool,
    get_env: impl Fn(&str) -> Option<String>,
    exe_dir: Option<&Path>,
    exists: impl Fn(&Path) -> bool,
) -> PathBuf {
    if let Some(explicit) = get_env(tool.env_key) {
        return PathBuf::from(explicit);
    }
    let appdir = get_env("APPDIR").zip(tool.appdir);
    let bundled = appdir.map(|(root, rel)| Path::new(&root).join(rel));
    let beside = exe_dir
        .into_iter()
        .flat_map(|dir| tool.beside_exe.iter().map(move |rel| dir.join(rel)));
    let path = get_env("PATH").unwrap_or_default();
    let on_path = path
        .split(':')
        .filter(|entry| !entry.is_empty())
        .map(PathBuf::from);
    let system = tool.system.iter().map(PathBuf::from);
    bundled
        .into_iter()
        .chain(beside)
        .chain(on_path)
        .chain(system)
        .map(|dir| dir.join(tool.bin))
        .find(|candidate| exists(candidate))
        .unwrap_or_else(|| PathBuf::from(tool.bin))
}

/// Grow image + filesystem to exactly `bytes`. Never shrinks and never deletes
/// on failure: unlike first-run provisioning, the image holds user data.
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

/// `e2fsck -f -p`: forced non-interactive check. Preen exits 0 (clean), 1
/// (fixed), 2 (fixed, reboot advised — moot offline); higher left real damage.
fn run_fsck(e2fsck: &Path, image: &Path, guard: Option<&File>) -> Result<()> {
    let status = run_e2fs(
        disk_tool(e2fsck, guard).args(["-f", "-p"]).arg(image),
        &E2FSCK,
    )?;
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
    let status = run_e2fs(disk_tool(resize2fs, guard).arg(image), &RESIZE2FS)?;
    if !status.success() {
        bail!("{} failed on {}", resize2fs.display(), image.display());
    }
    Ok(())
}

/// Run an e2fsprogs `command`, naming `tool`'s override when it cannot start.
fn run_e2fs(command: &mut Command, tool: &Tool) -> Result<std::process::ExitStatus> {
    command.status().with_context(|| {
        format!(
            "running {} — install e2fsprogs, or point {} at a working {}",
            Path::new(command.get_program()).display(),
            tool.env_key,
            tool.bin
        )
    })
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
/// guest scripts) via `mkfs.ext4 -d` — no host mount needed. macOS delivers the boot
/// env this way because HVF won't attach a secondary virtio-fs share. The image
/// carries the `0600` secrets, so it is owner-only and rebuilt every boot.
pub fn build_bootenv_image(src_dir: &Path, image: &Path) -> Result<()> {
    // Never reuse a prior boot's image: its secrets may be stale.
    let _ = std::fs::remove_file(image);
    provision_bootenv(src_dir, image, &host_tool(&MKFS))
}

fn provision_bootenv(src_dir: &Path, image: &Path, mkfs: &Path) -> Result<()> {
    make_image(image, BOOTENV_IMAGE_BYTES, || {
        // -d populates the filesystem from src_dir at format time.
        let status = Command::new(mkfs)
            .args(["-F", "-q", "-d"])
            .arg(src_dir)
            .arg(image)
            .status()
            .with_context(|| format!("running {}", mkfs.display()))?;
        anyhow::ensure!(
            status.success(),
            "{} failed building bootenv image",
            mkfs.display()
        );
        Ok(())
    })
}

/// A leftover unformatted or half-formatted file satisfies the exists()
/// short-circuit in `ensure_ext4` on the next run and would boot as a corrupt
/// /data instead of re-formatting.
fn provision_image(path: &Path, bytes: u64, mkfs: &Path) -> Result<()> {
    make_image(path, bytes, || {
        let status = run_e2fs(Command::new(mkfs).args(["-F", "-q"]).arg(path), &MKFS)?;
        anyhow::ensure!(
            status.success(),
            "{} failed on {}",
            mkfs.display(),
            path.display()
        );
        Ok(())
    })
}

/// Create a sparse `bytes`-long image and `format` it, removing the image on
/// ANY failure. 0600 at creation, not chmod-after: it may carry secrets/data.
fn make_image(image: &Path, bytes: u64, format: impl FnOnce() -> Result<()>) -> Result<()> {
    let made = crate::fsutil::create_private_file(image)
        .with_context(|| format!("creating {}", image.display()))
        .and_then(|f| {
            f.set_len(bytes)
                .with_context(|| format!("sizing {}", image.display()))
        })
        .and_then(|()| format());
    made.inspect_err(|_| {
        let _ = std::fs::remove_file(image);
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fsutil::scratch;

    /// Small apparent size for image tests — sparse, but keep temp dirs gentle.
    const TEST_BYTES: u64 = 16 * 1024 * 1024;

    /// A stub tool that exits with `code` — pins exit-code handling without a
    /// real e2fsprogs install. Written by a child shell: writing from this
    /// process leaks the write fd into concurrently forked tests, whose
    /// fork-to-exec window makes our later exec fail ETXTBSY.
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

    fn stub_tools(e2fsck: PathBuf, resize2fs: PathBuf) -> Tools {
        Tools { e2fsck, resize2fs }
    }

    fn sized_image(dir: &Path, bytes: u64) -> PathBuf {
        let img = dir.join("data.img");
        provision_image(&img, bytes, Path::new("true")).unwrap();
        img
    }

    #[test]
    fn grow_extends_the_image() {
        let dir = scratch();
        let img = sized_image(&dir, TEST_BYTES);
        let tools = stub_tools("true".into(), "true".into());
        resize(&img, TEST_BYTES * 2, &tools, None).unwrap();
        assert_eq!(std::fs::metadata(&img).unwrap().len(), TEST_BYTES * 2);
    }

    #[test]
    fn equal_size_is_a_noop() {
        // Broken tool paths prove neither e2fsck nor resize2fs is invoked.
        let dir = scratch();
        let img = sized_image(&dir, TEST_BYTES);
        let tools = stub_tools("/nonexistent/e2fsck".into(), "/nonexistent/r2fs".into());
        resize(&img, TEST_BYTES, &tools, None).unwrap();
        assert_eq!(std::fs::metadata(&img).unwrap().len(), TEST_BYTES);
    }

    #[test]
    fn shrink_is_refused_and_names_the_current_size() {
        let dir = scratch();
        let img = sized_image(&dir, 2 * GIB);
        let tools = stub_tools("true".into(), "true".into());
        let err = resize(&img, GIB, &tools, None).unwrap_err().to_string();
        assert!(err.contains("shrinking is unsupported"), "{err}");
        assert!(err.contains("2 GiB"), "should name the current size: {err}");
        assert_eq!(
            std::fs::metadata(&img).unwrap().len(),
            2 * GIB,
            "a refused shrink must not touch the image"
        );
    }

    #[test]
    fn fsck_corrected_exit_codes_still_grow() {
        // Preen exit 1/2 mean "fixed" — the resize must proceed.
        let dir = scratch();
        for code in [1u8, 2] {
            let img = sized_image(&dir, TEST_BYTES);
            let tools = stub_tools(exit_stub(&dir, code), "true".into());
            resize(&img, TEST_BYTES * 2, &tools, None).unwrap();
            assert_eq!(std::fs::metadata(&img).unwrap().len(), TEST_BYTES * 2);
            std::fs::remove_file(&img).unwrap();
        }
    }

    #[test]
    fn fsck_damage_aborts_without_touching_the_image() {
        let dir = scratch();
        let img = sized_image(&dir, TEST_BYTES);
        let tools = stub_tools(exit_stub(&dir, 4), "true".into());
        let err = resize(&img, TEST_BYTES * 2, &tools, None)
            .unwrap_err()
            .to_string();
        assert!(err.contains("damaged"), "{err}");
        assert_eq!(
            std::fs::metadata(&img).unwrap().len(),
            TEST_BYTES,
            "an aborted grow must leave the image length unchanged"
        );
    }

    #[test]
    fn resize_failure_restores_the_old_length() {
        // File len must track fs size, or the next run's equal-size check would
        // no-op on an image whose filesystem never grew.
        let dir = scratch();
        let img = sized_image(&dir, TEST_BYTES);
        let tools = stub_tools("true".into(), exit_stub(&dir, 1));
        assert!(resize(&img, TEST_BYTES * 2, &tools, None).is_err());
        assert_eq!(std::fs::metadata(&img).unwrap().len(), TEST_BYTES);
        assert!(img.exists(), "a failed grow must never delete user data");
    }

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
    fn locate_follows_each_tools_search_order() {
        use crate::commands::{GVPROXY, PASST};
        type Env = &'static [(&'static str, &'static str)];
        type Case = (
            &'static Tool,
            Env,
            Option<&'static str>,
            &'static [&'static str],
            &'static str,
        );
        let cases: [Case; 21] = [
            // An explicit override wins verbatim, even when missing.
            (
                &PASST,
                &[("SATURN_PASST", "/opt/passt")],
                None,
                &[],
                "/opt/passt",
            ),
            (
                &PASST,
                &[("APPDIR", "/mnt")],
                None,
                &["/mnt/usr/bin/passt"],
                "/mnt/usr/bin/passt",
            ),
            (
                &PASST,
                &[("PATH", "/usr/bin:/bin")],
                None,
                &["/usr/bin/passt"],
                "/usr/bin/passt",
            ),
            // An extracted tarball ships passt beside the launcher.
            (
                &PASST,
                &[],
                Some("/opt/x/bin"),
                &["/opt/x/bin/passt"],
                "/opt/x/bin/passt",
            ),
            // passt has no system-dir fallback.
            (&PASST, &[], None, &["/usr/sbin/passt"], "passt"),
            (&PASST, &[], None, &[], "passt"),
            (
                &GVPROXY,
                &[("SATURN_GVPROXY", "/opt/gvproxy")],
                None,
                &[],
                "/opt/gvproxy",
            ),
            // The tarball / brew keg `../libexec` beats a sibling copy.
            (
                &GVPROXY,
                &[],
                Some("/opt/saturn/bin"),
                &[
                    "/opt/saturn/bin/../libexec/gvproxy",
                    "/opt/saturn/bin/gvproxy",
                ],
                "/opt/saturn/bin/../libexec/gvproxy",
            ),
            (
                &GVPROXY,
                &[("PATH", "/usr/local/bin:/bin")],
                None,
                &["/usr/local/bin/gvproxy"],
                "/usr/local/bin/gvproxy",
            ),
            (
                &GVPROXY,
                &[],
                Some("/opt/x/bin"),
                &["/opt/x/bin/gvproxy"],
                "/opt/x/bin/gvproxy",
            ),
            // gvproxy is never bundled in an AppImage.
            (
                &GVPROXY,
                &[("APPDIR", "/mnt")],
                None,
                &["/mnt/usr/bin/gvproxy"],
                "gvproxy",
            ),
            (&GVPROXY, &[], None, &[], "gvproxy"),
            (
                &MKFS,
                &[("SATURN_MKFS_EXT4", "/opt/custom/mkfs")],
                None,
                &[],
                "/opt/custom/mkfs",
            ),
            // Per-tool overrides never leak onto a sibling e2fsprogs binary.
            (
                &RESIZE2FS,
                &[("SATURN_RESIZE2FS", "/opt/custom/r2fs")],
                None,
                &[],
                "/opt/custom/r2fs",
            ),
            (
                &E2FSCK,
                &[("SATURN_RESIZE2FS", "/opt/custom/r2fs")],
                None,
                &[],
                "e2fsck",
            ),
            (
                &MKFS,
                &[("APPDIR", "/tmp/mount")],
                None,
                &["/tmp/mount/usr/sbin/mkfs.ext4"],
                "/tmp/mount/usr/sbin/mkfs.ext4",
            ),
            (
                &MKFS,
                &[("APPDIR", "/tmp/mount"), ("PATH", "/usr/bin:/bin")],
                None,
                &["/usr/bin/mkfs.ext4"],
                "/usr/bin/mkfs.ext4",
            ),
            (
                &MKFS,
                &[],
                Some("/opt/saturn/usr/bin"),
                &["/opt/saturn/usr/bin/../sbin/mkfs.ext4"],
                "/opt/saturn/usr/bin/../sbin/mkfs.ext4",
            ),
            (
                &MKFS,
                &[("PATH", "/usr/bin")],
                None,
                &["/usr/bin/mkfs.ext4", "/usr/sbin/mkfs.ext4"],
                "/usr/bin/mkfs.ext4",
            ),
            // Distros commonly keep /usr/sbin off user PATHs.
            (
                &MKFS,
                &[("PATH", "/usr/bin:/bin")],
                None,
                &["/usr/sbin/mkfs.ext4"],
                "/usr/sbin/mkfs.ext4",
            ),
            (&MKFS, &[], None, &[], "mkfs.ext4"),
        ];
        for (tool, env, exe_dir, present, expected) in cases {
            let got = locate(
                tool,
                |k| {
                    env.iter()
                        .find(|(key, _)| *key == k)
                        .map(|(_, v)| v.to_string())
                },
                exe_dir.map(Path::new),
                |p| present.iter().any(|q| Path::new(q) == p),
            );
            assert_eq!(got, PathBuf::from(expected), "{} {env:?}", tool.bin);
        }
    }
}
