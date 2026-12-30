//! Launcher self-update from GitHub releases, run by `saturn update`.
//!
//! The launcher stages the guest's feature env flags, so a binary older than
//! the image silently disables those features. Replacement mirrors
//! install.sh's two layouts: a single AppImage file, or an extracted-tarball
//! app dir behind an `AppRun` symlink.

use std::fs;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use sha2::{Digest, Sha256};

pub const REPO: &str = "Zer0dot/saturn";
pub(crate) const TAG_PREFIX: &str = "selfhost-v";
/// Upper bound on a buffered asset download; real assets are ~15 MB.
const MAX_ASSET_BYTES: u64 = 512 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq)]
pub enum InstallKind {
    /// Single-file AppImage; the path is the running mount's backing file.
    AppImage(PathBuf),
    /// `$APPIMAGE` present but `$APPDIR` is a plain dir (extract-and-run, or
    /// an env mix we can't verify), or a macOS archive unpacked by hand — a
    /// release install, but never replaced: nothing proves the files are ours.
    ExtractAndRun,
    /// Extracted-tarball app root: `AppRun` plus a launcher from [`LAYOUTS`].
    TarballApp(PathBuf),
    /// A Homebrew keg: brew owns these files, so they are never replaced.
    Brew,
    /// cargo/dev build or unrecognized layout — nothing safe to replace.
    Unmanaged,
}

/// A release tarball: which platform it runs on and where its launcher sits.
struct Layout {
    os: &'static str,
    arch: &'static str,
    asset: &'static str,
    launcher: &'static str,
    magic: [u8; 4],
}

const LAYOUTS: [Layout; 2] = [
    Layout {
        os: "linux",
        arch: "x86_64",
        asset: "saturn-x86_64.tar.gz",
        launcher: "usr/bin/saturn-selfhost",
        magic: *b"\x7fELF",
    },
    Layout {
        os: "macos",
        arch: "aarch64",
        asset: "saturn-aarch64-apple.tar.gz",
        launcher: "bin/saturn",
        // Thin 64-bit little-endian Mach-O.
        magic: [0xcf, 0xfa, 0xed, 0xfe],
    },
];

/// Where install.sh unpacks a tarball, under the user's data directory.
const APP_DIR: &str = "saturn-selfhost/app";

fn layout_for(os: &str, arch: &str) -> Option<&'static Layout> {
    LAYOUTS.iter().find(|l| l.os == os && l.arch == arch)
}

/// The directory `exe` would be installed in under this layout.
fn app_root<'a>(layout: &Layout, exe: &'a Path) -> Option<&'a Path> {
    let depth = Path::new(layout.launcher).components().count();
    exe.ancestors()
        .nth(depth)
        .filter(|_| exe.ends_with(layout.launcher))
}

/// A FUSE AppImage mount is always its own filesystem; an extracted app dir,
/// a spoofed `$APPDIR`, or `/` (no parent) never is.
fn is_mount_root(p: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let Some(parent) = p.parent() else {
        return false;
    };
    match (fs::metadata(p), fs::metadata(parent)) {
        (Ok(a), Ok(b)) => a.dev() != b.dev(),
        _ => false,
    }
}

/// Classify how this binary was installed. `appimage_env`/`appdir_env` are
/// `$APPIMAGE`/`$APPDIR` — inherited by every descendant of ANY AppImage app
/// (e.g. an editor's terminal), so the env path counts only when `exe` runs
/// from that mount AND the mount is a real filesystem boundary; `starts_with`
/// alone is spoofable by `APPDIR=/` or partial env inheritance.
pub fn detect_install(
    appimage_env: Option<&str>,
    appdir_env: Option<&str>,
    exe: &Path,
    mount_root: fn(&Path) -> bool,
) -> InstallKind {
    if let (Some(img), Some(dir)) = (
        appimage_env.filter(|p| !p.is_empty()),
        appdir_env.filter(|p| !p.is_empty()),
    ) {
        let img = Path::new(img);
        // Symlinked TMPDIRs make $APPDIR non-canonical while current_exe
        // (/proc/self/exe) is canonical — compare canonical forms.
        let dir = fs::canonicalize(dir).unwrap_or_else(|_| PathBuf::from(dir));
        if exe.starts_with(&dir) && img.is_file() {
            if mount_root(&dir) {
                return InstallKind::AppImage(img.to_path_buf());
            }
            return InstallKind::ExtractAndRun;
        }
    }
    // Brew before the layout probe: a keg holds the tarball layout but must
    // never be swapped out from under brew.
    if exe.components().any(|c| {
        let s = c.as_os_str();
        s == "Cellar" || s == "homebrew" || s == "Homebrew"
    }) {
        return InstallKind::Brew;
    }
    // A FUSE-mounted AppImage tree shape-matches this layout (env can be
    // scrubbed); a real extracted install is never its own mount.
    let install = LAYOUTS
        .iter()
        .filter_map(|layout| Some((layout, app_root(layout, exe)?)))
        .find(|(_, app)| app.join("AppRun").is_file() && !mount_root(app));
    match install {
        // The macOS tree is a plain prefix (`bin`, `lib`, `share`): unpacked
        // over ~/.local it looks installed, and a swap would delete the rest.
        Some((layout, app)) if layout.os == "macos" && !app.ends_with(APP_DIR) => {
            InstallKind::ExtractAndRun
        }
        Some((_, app)) => InstallKind::TarballApp(app.to_path_buf()),
        None => InstallKind::Unmanaged,
    }
}

/// True when this binary came from a release install (AppImage/tarball/keg);
/// dev builds are excluded so they never see skew warnings for stale versions.
pub fn is_release_install() -> bool {
    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    let appimage = std::env::var("APPIMAGE").ok();
    let appdir = std::env::var("APPDIR").ok();
    !matches!(
        detect_install(appimage.as_deref(), appdir.as_deref(), &exe, is_mount_root),
        InstallKind::Unmanaged
    )
}

/// Strict `X.Y.Z` — anything else (dev suffixes, signs, empty) is None.
pub fn parse_version(s: &str) -> Option<(u64, u64, u64)> {
    // u64::parse accepts a leading '+'; strict means digits only.
    fn num(s: &str) -> Option<u64> {
        (!s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
            .then(|| s.parse().ok())
            .flatten()
    }
    let mut it = s.trim().split('.');
    let a = num(it.next()?)?;
    let b = num(it.next()?)?;
    let c = num(it.next()?)?;
    it.next().is_none().then_some((a, b, c))
}

fn parse_tag(tag: &str) -> Option<(u64, u64, u64)> {
    parse_version(tag.strip_prefix(TAG_PREFIX)?)
}

/// The release asset that matches this install's layout and platform.
fn asset_for(kind: &InstallKind, os: &str, arch: &str) -> Option<&'static str> {
    match (kind, os, arch) {
        (InstallKind::AppImage(_), "linux", "x86_64") => Some("saturn-x86_64.AppImage"),
        (InstallKind::TarballApp(_), os, arch) => layout_for(os, arch).map(|l| l.asset),
        _ => None,
    }
}

/// Find `asset`'s digest in a `sha256sum` output (`<hex>  <name>` lines).
pub(crate) fn sha256_from_sums(sums: &str, asset: &str) -> Option<String> {
    sums.lines().find_map(|l| {
        let (hex, name) = l.split_once(' ')?;
        // trim_end: a CRLF-mangled sums file must still match its asset name.
        let name = name.trim_start_matches([' ', '*']).trim_end();
        (name == asset && hex.len() == 64).then(|| hex.to_ascii_lowercase())
    })
}

pub(crate) fn verify_sha256(bytes: &[u8], want_hex: &str) -> Result<()> {
    let got = hex::encode(Sha256::digest(bytes));
    if got != want_hex.to_ascii_lowercase() {
        bail!("checksum mismatch: expected {want_hex}, got {got}");
    }
    Ok(())
}

/// AppImages are ELF executables; anything else must never replace one.
fn looks_like_elf(bytes: &[u8]) -> bool {
    bytes.starts_with(b"\x7fELF")
}

/// Best-effort flush of the directory entry a rename created; the swap has
/// already happened, so failure is ignored.
pub(crate) fn fsync_parent(p: &Path) {
    if let Some(parent) = p.parent() {
        if let Ok(f) = fs::File::open(parent) {
            let _ = f.sync_all();
        }
    }
}

/// Same-directory stage + rename: atomic on one filesystem, and the running
/// mount keeps its old inode so replacement never hits ETXTBSY. The staged
/// name is fixed so a crashed run's leftover is overwritten, never leaked.
fn replace_appimage(target: &Path, bytes: &[u8]) -> Result<()> {
    if !looks_like_elf(bytes) {
        bail!("downloaded AppImage is not an ELF executable — refusing to install it");
    }
    let dir = target.parent().context("AppImage path has no parent")?;
    let name = target.file_name().context("AppImage path has no name")?;
    let staged = dir.join(format!(".{}.new", name.to_string_lossy()));
    // The fixed name is pre-plantable: unlink then create exclusively, or a
    // planted symlink would redirect the write and get installed as the
    // launcher.
    match fs::remove_file(&staged) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e).context("clearing staged launcher"),
    }
    let result = (|| -> Result<()> {
        {
            use std::io::Write;
            let mut f = fs::File::create_new(&staged)?;
            f.write_all(bytes)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                f.set_permissions(fs::Permissions::from_mode(0o755))?;
            }
            // Perms first so the fsynced state already carries the exec bit.
            f.sync_all()?;
        }
        fs::rename(&staged, target)?;
        fsync_parent(target);
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&staged);
    }
    result
}

/// Extract the release tarball over the app root via sibling-dir swap; the
/// running binary's inode stays valid until process exit. Staging names are
/// fixed so a crashed run's leftovers are swept by the next run, not leaked.
fn replace_tarball_app(app_dir: &Path, tgz: &[u8], layout: &Layout) -> Result<()> {
    let parent = app_dir.parent().context("app dir has no parent")?;
    let base = app_dir
        .file_name()
        .context("app dir has no name")?
        .to_string_lossy()
        .into_owned();
    let new_dir = parent.join(format!("{base}.new"));
    let old_dir = parent.join(format!("{base}.old"));
    // A crash between the fallback's two renames strands the previous tree
    // under .old with no app dir — restore it before anything else.
    if !app_dir.exists() && old_dir.exists() {
        fs::rename(&old_dir, app_dir).context("restoring stranded app dir")?;
    }
    // Checked sweeps: a partial removal must not merge stale leftovers into
    // the freshly unpacked tree.
    sweep(parent, &format!("{base}.new")).context("sweeping stale staging dir")?;
    sweep(parent, &format!("{base}.old")).context("sweeping stale old dir")?;
    fs::create_dir_all(&new_dir).with_context(|| format!("creating {}", new_dir.display()))?;
    let result = unpack_stripped(tgz, &new_dir).and_then(|()| {
        check_app_payload(&new_dir, layout)?;
        install_new_app_dir(exchange_paths, app_dir, &new_dir, &old_dir)
    });
    if result.is_err() {
        let _ = fs::remove_dir_all(&new_dir);
    }
    result
}

/// Clears the staging dir `name`. One that cannot be deleted is moved aside
/// for a later run to retry, so it never blocks an update.
fn sweep(parent: &Path, name: &str) -> std::io::Result<()> {
    for entry in fs::read_dir(parent).into_iter().flatten().flatten() {
        let file = entry.file_name();
        let aside = file
            .to_str()
            .and_then(|file| file.strip_prefix(name)?.strip_prefix('.'));
        if aside.is_some_and(|pid| pid.parse::<u32>().is_ok()) {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
    let dir = parent.join(name);
    if !dir.exists() || fs::remove_dir_all(&dir).is_ok() {
        return Ok(());
    }
    fs::rename(&dir, parent.join(format!("{name}.{}", std::process::id())))
}

/// The unpacked tree must actually be a launcher bundle before it replaces
/// one: AppRun plus this platform's executable at the binary path.
fn check_app_payload(new_dir: &Path, layout: &Layout) -> Result<()> {
    if !new_dir.join("AppRun").is_file() {
        bail!("downloaded tarball lacks AppRun — refusing to install it");
    }
    let launcher = new_dir.join(layout.launcher);
    let mut magic = [0u8; 4];
    let runs_here = fs::File::open(&launcher)
        .and_then(|mut f| std::io::Read::read_exact(&mut f, &mut magic))
        .is_ok_and(|()| magic == layout.magic);
    if !runs_here {
        bail!(
            "downloaded tarball's launcher is missing or not a {} executable — refusing to \
             install it",
            layout.os
        );
    }
    // A mode-stripped launcher would install fine and then be unlaunchable —
    // with no working binary left to self-update out of it.
    #[cfg(unix)]
    for path in [new_dir.join("AppRun"), launcher] {
        use std::os::unix::fs::PermissionsExt;
        if fs::metadata(&path)?.permissions().mode() & 0o111 == 0 {
            bail!("downloaded tarball's launcher is not executable — refusing to install it");
        }
    }
    Ok(())
}

/// Prefer an atomic exchange (no instant where the app dir is absent, so a
/// kill mid-swap cannot strand the user launcher-less); fall back to the
/// rename pair with rollback where the OS or filesystem refuses.
fn install_new_app_dir(
    exchange: fn(&Path, &Path) -> std::io::Result<()>,
    app_dir: &Path,
    new_dir: &Path,
    old_dir: &Path,
) -> Result<()> {
    if exchange(app_dir, new_dir).is_ok() {
        // The exchange moved the old tree under the .new name; sweep it.
        let _ = fs::remove_dir_all(new_dir);
        fsync_parent(app_dir);
        return Ok(());
    }
    fs::rename(app_dir, old_dir).context("staging old app dir")?;
    if let Err(e) = fs::rename(new_dir, app_dir) {
        let restored = fs::rename(old_dir, app_dir);
        let mut err = anyhow::Error::from(e).context("installing new app dir");
        if restored.is_err() {
            err = err.context(format!(
                "rollback failed too — previous install preserved at {}",
                old_dir.display()
            ));
        }
        return Err(err);
    }
    let _ = fs::remove_dir_all(old_dir);
    fsync_parent(app_dir);
    Ok(())
}

fn exchange_paths(a: &Path, b: &Path) -> std::io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let cpath = |p: &Path| {
        std::ffi::CString::new(p.as_os_str().as_bytes())
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))
    };
    let (ca, cb) = (cpath(a)?, cpath(b)?);
    // SAFETY: two valid NUL-terminated paths; the syscall touches nothing else.
    #[cfg(target_os = "linux")]
    let rc = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            libc::AT_FDCWD,
            ca.as_ptr(),
            libc::AT_FDCWD,
            cb.as_ptr(),
            libc::RENAME_EXCHANGE,
        )
    };
    // SAFETY: as above.
    #[cfg(target_os = "macos")]
    let rc = unsafe { libc::renamex_np(ca.as_ptr(), cb.as_ptr(), libc::RENAME_SWAP) };
    if rc == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

/// Unpack dropping the tarball's single top-level dir (install.sh's
/// `--strip-components=1`). Entry paths and symlink targets are contained
/// lexically; hard links are rejected because tar resolves their targets
/// against the process cwd, where containment cannot be enforced.
pub(crate) fn unpack_stripped(tgz: &[u8], dest: &Path) -> Result<()> {
    let mut ar = tar::Archive::new(flate2::read::GzDecoder::new(tgz));
    for entry in ar.entries()? {
        let mut entry = entry?;
        let kind = entry.header().entry_type();
        if kind.is_hard_link() {
            bail!("tarball contains a hard link: {}", entry.path()?.display());
        }
        // Sparse content would silently install an incomplete file that
        // still passes the payload gate.
        if kind.is_gnu_sparse() {
            bail!(
                "tarball contains a sparse entry: {}",
                entry.path()?.display()
            );
        }
        // Metadata pseudo-entries (pax/GNU headers) must not become files.
        if !(kind.is_file() || kind.is_dir() || kind.is_symlink()) {
            continue;
        }
        let path = entry.path()?.into_owned();
        let mut comps = path.components();
        comps.next();
        let rel = comps.as_path().to_path_buf();
        if rel.as_os_str().is_empty() {
            continue;
        }
        if rel.components().any(|c| !matches!(c, Component::Normal(_))) {
            bail!("tarball entry escapes the extract root: {}", path.display());
        }
        if let Some(link) = entry.link_name()? {
            let escapes =
                link.is_absolute() || link.components().any(|c| matches!(c, Component::ParentDir));
            if escapes {
                bail!("tarball link escapes the extract root: {}", link.display());
            }
        }
        let target = dest.join(&rel);
        // Entry::unpack (unlike unpack_in) does not create parent dirs.
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)?;
        }
        // Sync via the unpack handle — reopening would fail on 0o000 modes.
        if let tar::Unpacked::File(f) = entry.unpack(&target)? {
            f.sync_all()?;
        }
    }
    Ok(())
}

pub struct Release {
    pub tag: String,
    pub version: (u64, u64, u64),
}

impl Release {
    pub fn version_string(&self) -> &str {
        self.tag.strip_prefix(TAG_PREFIX).unwrap_or(&self.tag)
    }
}

fn async_rt() -> Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("starting async runtime")
}

/// TLS on every redirect hop: SHA256SUMS travels the same way as the asset.
fn http_client() -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .https_only(true)
        .user_agent(format!("saturn-selfhost/{}", env!("SATURN_VERSION")))
}

/// Retry transient network failures (transport errors and 5xx); 4xx and
/// local errors are final. Mirrors install.sh's `curl --retry 3`.
pub(crate) fn with_retries<T>(tries: u32, mut f: impl FnMut() -> Result<T>) -> Result<T> {
    let mut attempt = 0;
    loop {
        match f() {
            Ok(v) => return Ok(v),
            Err(e) => {
                attempt += 1;
                if attempt >= tries || !is_transient(&e) {
                    return Err(e);
                }
                std::thread::sleep(Duration::from_millis(300 * u64::from(attempt)));
            }
        }
    }
}

fn is_transient(e: &anyhow::Error) -> bool {
    match e.downcast_ref::<reqwest::Error>() {
        Some(re) => transient_status(re.status()),
        None => false,
    }
}

/// 5xx, 429, and 408 retry; other statuses are final. No status at all is a
/// transport-level failure (connect, timeout, broken body) — retryable.
fn transient_status(status: Option<reqwest::StatusCode>) -> bool {
    match status {
        Some(s) => {
            s.is_server_error()
                || s == reqwest::StatusCode::TOO_MANY_REQUESTS
                || s == reqwest::StatusCode::REQUEST_TIMEOUT
        }
        None => true,
    }
}

/// Tag segment of the `/releases/latest` redirect; None for a release-less
/// repo, whose redirect ends at the bare `/releases` listing.
fn tag_from_location(loc: &str) -> Option<&str> {
    let tag = loc.trim_end_matches('/').rsplit('/').next()?;
    (!tag.is_empty() && tag != "releases").then_some(tag)
}

/// Resolve the newest release from the stable `/releases/latest` redirect —
/// no API quota, no JSON, same endpoint family install.sh already relies on.
fn fetch_latest() -> Result<Release> {
    async_rt()?.block_on(async {
        let client = http_client()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(15))
            .build()?;
        let url = format!("https://github.com/{REPO}/releases/latest");
        let resp = client.get(&url).send().await?;
        if !resp.status().is_redirection() {
            // 4xx/5xx become reqwest errors so 5xx stays retryable; a 2xx
            // here means the endpoint changed shape — final.
            resp.error_for_status_ref()
                .with_context(|| format!("{url} did not redirect"))?;
            bail!("{url} returned HTTP 200 instead of a redirect");
        }
        let loc = resp
            .headers()
            .get(reqwest::header::LOCATION)
            .with_context(|| format!("{url} redirected without a Location header"))?
            .to_str()
            .context("redirect location is not UTF-8")?;
        let tag = tag_from_location(loc)
            .with_context(|| format!("no published releases found for {REPO}"))?
            .to_string();
        let version =
            parse_tag(&tag).with_context(|| format!("unrecognized release tag {tag:?}"))?;
        Ok(Release { tag, version })
    })
}

pub(crate) fn download(tag: &str, name: &str) -> Result<Vec<u8>> {
    async_rt()?.block_on(async {
        let client = http_client()
            .connect_timeout(Duration::from_secs(15))
            // Stall detection over a big total: a dead peer dies in 30s
            // instead of pinning a retry attempt to the full 600s ceiling.
            .read_timeout(Duration::from_secs(30))
            .timeout(Duration::from_secs(600))
            .build()?;
        let url = format!("https://github.com/{REPO}/releases/download/{tag}/{name}");
        let mut resp = client.get(&url).send().await?.error_for_status()?;
        if let Some(len) = resp.content_length() {
            if len > MAX_ASSET_BYTES {
                bail!("asset {name} is implausibly large ({len} bytes)");
            }
        }
        // Enforce the cap while streaming too — chunked responses carry no
        // Content-Length, and the buffer must not grow unbounded.
        let mut buf = Vec::new();
        while let Some(chunk) = resp.chunk().await? {
            buf.extend_from_slice(&chunk);
            if buf.len() as u64 > MAX_ASSET_BYTES {
                bail!("asset {name} exceeded the download cap");
            }
        }
        Ok(buf)
    })
}

pub enum Outcome {
    Updated { from: String, to: String },
    UpToDate { version: String },
    Brew,
    ExtractAndRun,
    Unmanaged,
    UnsupportedPlatform,
}

/// Pre-network decision: either the asset to fetch or a terminal outcome.
fn preflight(kind: &InstallKind, os: &str, arch: &str) -> Result<&'static str, Outcome> {
    match kind {
        InstallKind::Brew => Err(Outcome::Brew),
        InstallKind::ExtractAndRun => Err(Outcome::ExtractAndRun),
        InstallKind::Unmanaged => Err(Outcome::Unmanaged),
        InstallKind::AppImage(_) | InstallKind::TarballApp(_) => {
            asset_for(kind, os, arch).ok_or(Outcome::UnsupportedPlatform)
        }
    }
}

/// Update unless `current` provably matches or exceeds the release. An
/// unparseable current version in a managed layout still updates: the
/// layout, not the version string, proves the install is ours to replace.
fn wants_update(current: &str, latest: (u64, u64, u64)) -> bool {
    parse_version(current).is_none_or(|c| c < latest)
}

/// Best-effort launcher replacement. Every skip is an explicit outcome so the
/// caller can print the right remedy instead of silently doing nothing.
pub fn self_update(current: &str) -> Result<Outcome> {
    let exe = std::env::current_exe().context("resolving current exe")?;
    let appimage = std::env::var("APPIMAGE").ok();
    let appdir = std::env::var("APPDIR").ok();
    let kind = detect_install(appimage.as_deref(), appdir.as_deref(), &exe, is_mount_root);
    let asset = match preflight(&kind, std::env::consts::OS, std::env::consts::ARCH) {
        Ok(asset) => asset,
        Err(outcome) => return Ok(outcome),
    };
    let latest = with_retries(3, fetch_latest)?;
    if !wants_update(current, latest.version) {
        return Ok(Outcome::UpToDate {
            version: current.into(),
        });
    }
    // Sums first: a missing entry aborts before the multi-MB asset download.
    let sums = String::from_utf8(with_retries(3, || download(&latest.tag, "SHA256SUMS"))?)
        .context("SHA256SUMS is not UTF-8")?;
    let want = sha256_from_sums(&sums, asset)
        .with_context(|| format!("SHA256SUMS has no entry for {asset}"))?;
    let bytes = with_retries(3, || download(&latest.tag, asset))?;
    verify_sha256(&bytes, &want)?;
    match kind {
        InstallKind::AppImage(p) => replace_appimage(&p, &bytes)?,
        InstallKind::TarballApp(app) => {
            let layout = layout_for(std::env::consts::OS, std::env::consts::ARCH)
                .context("no tarball layout for this platform")?;
            replace_tarball_app(&app, &bytes, layout)?
        }
        InstallKind::Brew | InstallKind::ExtractAndRun | InstallKind::Unmanaged => unreachable!(),
    }
    Ok(Outcome::Updated {
        from: current.into(),
        to: latest.version_string().into(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_scratch() -> PathBuf {
        use std::sync::atomic::{AtomicU32, Ordering};
        static N: AtomicU32 = AtomicU32::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("saturn-selfupdate-{}-{n}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        // Canonical: macOS temp_dir is symlinked (/var → /private/var), which
        // would skew the detect_install prefix tests off-CI.
        dir.canonicalize().unwrap()
    }

    #[test]
    fn version_and_tag_parsing() {
        assert_eq!(parse_version("0.2.18"), Some((0, 2, 18)));
        assert_eq!(parse_version(" 1.0.0 "), Some((1, 0, 0)));
        assert_eq!(parse_version("0.2"), None);
        assert_eq!(parse_version("0.2.18.1"), None);
        assert_eq!(parse_version("0.2.x"), None);
        assert_eq!(parse_version(""), None);
        // u64::parse would take these; strict X.Y.Z must not.
        assert_eq!(parse_version("+1.0.0"), None);
        assert_eq!(parse_version("1.-2.0"), None);
        assert_eq!(parse_tag("selfhost-v0.2.18"), Some((0, 2, 18)));
        assert_eq!(parse_tag("v0.2.18"), None);
        // Bare versions must not pass: the prefix is the namespace guard.
        assert_eq!(parse_tag("0.2.18"), None);
        assert_eq!(
            Release {
                tag: "selfhost-v0.2.18".into(),
                version: (0, 2, 18)
            }
            .version_string(),
            "0.2.18"
        );
        // Tuple ordering is the upgrade predicate: 0.10 must beat 0.9.
        assert!(parse_version("0.10.0") > parse_version("0.9.9"));
    }

    #[test]
    fn tag_from_location_parses_and_flags_releaseless() {
        let base = "https://github.com/Zer0dot/saturn/releases";
        assert_eq!(
            tag_from_location(&format!("{base}/tag/selfhost-v0.2.18")),
            Some("selfhost-v0.2.18")
        );
        assert_eq!(
            tag_from_location(&format!("{base}/tag/selfhost-v0.2.18/")),
            Some("selfhost-v0.2.18")
        );
        assert_eq!(tag_from_location(base), None);
        assert_eq!(tag_from_location(&format!("{base}/")), None);
        assert_eq!(tag_from_location(""), None);
    }

    #[test]
    fn the_installer_fetches_the_releases_self_update_does() {
        // curl prints its URL and saves nothing, so verification must stop the run.
        const STUBBED: &str = r#"
            curl() { echo "${@: -1}"; }
            uname() { [ "$1" = -s ] && echo Linux || echo x86_64; }
            . "$0"
        "#;
        let script = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../selfhost/package/install.sh"
        );
        let home = tmp_scratch();
        for (version, release) in [
            ("", "latest/download".to_string()),
            ("1.2.3", format!("download/{TAG_PREFIX}1.2.3")),
        ] {
            let out = std::process::Command::new("bash")
                .args(["-c", STUBBED, script])
                .env("HOME", &home)
                .env("XDG_DATA_HOME", &home)
                .env("SATURN_INSTALL_DIR", &home)
                .env("SATURN_FORCE_TARBALL", "1")
                .env("SATURN_VERSION", version)
                .output()
                .unwrap();
            assert!(!out.status.success(), "installed unverified files");
            let stdout = String::from_utf8(out.stdout).unwrap();
            let fetched: Vec<_> = stdout
                .lines()
                .filter(|line| line.starts_with("https://"))
                .collect();
            let base = format!("https://github.com/{REPO}/releases/{release}");
            assert_eq!(
                fetched,
                [
                    format!("{base}/saturn-x86_64.tar.gz"),
                    format!("{base}/SHA256SUMS")
                ]
            );
        }
    }

    #[test]
    fn retries_transport_errors_but_not_local_or_client_errors() {
        // Bound but not listening: refuses, and no parallel test can take it.
        let held = tokio::net::TcpSocket::new_v4().unwrap();
        held.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let port = held.local_addr().unwrap().port();
        let refused = || -> Result<()> {
            let e = async_rt()?
                .block_on(
                    reqwest::Client::new()
                        .get(format!("http://127.0.0.1:{port}/"))
                        .send(),
                )
                .unwrap_err();
            Err(anyhow::Error::from(e))
        };
        let mut n = 0;
        assert!(with_retries(3, || {
            n += 1;
            refused()
        })
        .is_err());
        assert_eq!(n, 3, "transport errors must consume every attempt");

        // Local (non-reqwest) failures are final — e.g. the download cap.
        let mut n = 0;
        let r: Result<()> = with_retries(3, || {
            n += 1;
            Err(anyhow::anyhow!("cap exceeded"))
        });
        assert!(r.is_err());
        assert_eq!(n, 1);

        assert_eq!(with_retries(3, || Ok(7)).unwrap(), 7);
    }

    #[test]
    fn asset_matrix_matches_release_names() {
        let app = InstallKind::AppImage(PathBuf::from("/x"));
        let tar = InstallKind::TarballApp(PathBuf::from("/x"));
        assert_eq!(
            asset_for(&app, "linux", "x86_64"),
            Some("saturn-x86_64.AppImage")
        );
        assert_eq!(
            asset_for(&tar, "linux", "x86_64"),
            Some("saturn-x86_64.tar.gz")
        );
        assert_eq!(
            asset_for(&tar, "macos", "aarch64"),
            Some("saturn-aarch64-apple.tar.gz")
        );
        assert_eq!(asset_for(&app, "macos", "aarch64"), None);
        assert_eq!(asset_for(&tar, "macos", "x86_64"), None);
        assert_eq!(asset_for(&tar, "linux", "aarch64"), None);
        assert_eq!(asset_for(&InstallKind::Brew, "macos", "aarch64"), None);
    }

    #[test]
    fn preflight_decides_without_network() {
        assert!(matches!(
            preflight(&InstallKind::Brew, "macos", "aarch64"),
            Err(Outcome::Brew)
        ));
        assert!(matches!(
            preflight(&InstallKind::Unmanaged, "linux", "x86_64"),
            Err(Outcome::Unmanaged)
        ));
        assert!(matches!(
            preflight(&InstallKind::ExtractAndRun, "linux", "x86_64"),
            Err(Outcome::ExtractAndRun)
        ));
        assert!(matches!(
            preflight(&InstallKind::AppImage("/x".into()), "macos", "aarch64"),
            Err(Outcome::UnsupportedPlatform)
        ));
        assert!(matches!(
            preflight(&InstallKind::TarballApp("/x".into()), "macos", "aarch64"),
            Ok("saturn-aarch64-apple.tar.gz")
        ));
        assert!(matches!(
            preflight(&InstallKind::TarballApp("/x".into()), "macos", "x86_64"),
            Err(Outcome::UnsupportedPlatform)
        ));
        assert!(matches!(
            preflight(&InstallKind::TarballApp("/x".into()), "linux", "x86_64"),
            Ok("saturn-x86_64.tar.gz")
        ));
    }

    #[test]
    fn wants_update_compares_and_defaults_open() {
        assert!(wants_update("0.2.15", (0, 2, 18)));
        assert!(!wants_update("0.2.18", (0, 2, 18)));
        assert!(!wants_update("0.3.0", (0, 2, 18)));
        // Unparseable current (dev-shaped) in a managed layout still updates.
        assert!(wants_update("dev", (0, 2, 18)));
    }

    #[test]
    fn sums_parsing_handles_both_sha256sum_flavors() {
        let sums = "abc\n\
            0123456789012345678901234567890123456789012345678901234567890123  saturn-x86_64.AppImage\n\
            4567890123456789012345678901234567890123456789012345678901234567 *saturn-x86_64.tar.gz\n";
        assert_eq!(
            sha256_from_sums(sums, "saturn-x86_64.AppImage").unwrap(),
            "0123456789012345678901234567890123456789012345678901234567890123"
        );
        assert_eq!(
            sha256_from_sums(sums, "saturn-x86_64.tar.gz").unwrap(),
            "4567890123456789012345678901234567890123456789012345678901234567"
        );
        assert!(sha256_from_sums(sums, "missing").is_none());
        // CRLF-mangled sums files must still match.
        let crlf = "0123456789012345678901234567890123456789012345678901234567890123  a.tar.gz\r\n";
        assert!(sha256_from_sums(crlf, "a.tar.gz").is_some());
        // A truncated digest must not be accepted.
        let short = "01234567890123456789012345678901234567890123456789012345678901  a.tar.gz\n";
        assert!(sha256_from_sums(short, "a.tar.gz").is_none());
    }

    #[test]
    fn sha256_verification_round_trips_and_rejects() {
        let want = hex::encode(Sha256::digest(b"payload"));
        verify_sha256(b"payload", &want).unwrap();
        verify_sha256(b"payload", &want.to_uppercase()).unwrap();
        assert!(verify_sha256(b"tampered", &want).is_err());
    }

    fn mount_yes(_: &Path) -> bool {
        true
    }
    fn mount_no(_: &Path) -> bool {
        false
    }

    #[test]
    fn detect_appimage_requires_exe_inside_a_real_mount() {
        let dir = tmp_scratch();
        let img = dir.join("saturn");
        fs::write(&img, b"x").unwrap();
        let appdir = "/tmp/.mount_saturnXX";
        let exe = Path::new("/tmp/.mount_saturnXX/usr/bin/saturn-selfhost");
        let img_env = img.to_str().unwrap();
        assert_eq!(
            detect_install(Some(img_env), Some(appdir), exe, mount_yes),
            InstallKind::AppImage(img.clone())
        );
        // APPIMAGE/APPDIR inherited from a DIFFERENT AppImage app (exe not
        // under that mount) must never claim the foreign file for overwrite.
        let foreign_exe = Path::new("/home/u/.local/share/app/usr/other/saturn-selfhost");
        assert_eq!(
            detect_install(Some(img_env), Some(appdir), foreign_exe, mount_yes),
            InstallKind::Unmanaged
        );
        // APPDIR that is not a filesystem boundary (spoofed "/", extracted
        // dir, partial env inheritance) must never claim the file for
        // replacement — it resolves to the no-replace release kind.
        assert_eq!(
            detect_install(Some(img_env), Some(appdir), exe, mount_no),
            InstallKind::ExtractAndRun
        );
        // Missing APPDIR gives no way to prove ownership — not an AppImage.
        assert_eq!(
            detect_install(Some(img_env), None, exe, mount_yes),
            InstallKind::Unmanaged
        );
        // A stale APPIMAGE pointing nowhere must not claim the AppImage path.
        fs::remove_file(&img).unwrap();
        assert_eq!(
            detect_install(Some(img_env), Some(appdir), exe, mount_yes),
            InstallKind::Unmanaged
        );
        assert_eq!(
            detect_install(Some(""), Some(appdir), exe, mount_yes),
            InstallKind::Unmanaged
        );
        // Empty APPDIR is a prefix of every path — the filter must drop it,
        // or any inherited APPIMAGE would be claimed for replacement.
        fs::write(&img, b"x").unwrap();
        assert_eq!(
            detect_install(Some(img.to_str().unwrap()), Some(""), exe, mount_yes),
            InstallKind::Unmanaged
        );
    }

    #[test]
    fn appdir_symlink_is_canonicalized_before_prefix_check() {
        // The runtime's $APPDIR can be a symlinked TMPDIR path while
        // current_exe (/proc/self/exe) is canonical; the prefix check must
        // still land in the AppImage branch.
        let dir = tmp_scratch();
        let real = dir.join("real-mount");
        fs::create_dir_all(real.join("usr/bin")).unwrap();
        let link = dir.join("appdir-link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let img = dir.join("saturn.AppImage");
        fs::write(&img, b"x").unwrap();
        let exe = real.join("usr/bin/saturn-selfhost");
        fs::write(&exe, b"x").unwrap();
        assert_eq!(
            detect_install(
                Some(img.to_str().unwrap()),
                Some(link.to_str().unwrap()),
                &exe,
                mount_yes
            ),
            InstallKind::AppImage(img)
        );
    }

    #[test]
    fn is_mount_root_rejects_root_and_plain_dirs() {
        assert!(!is_mount_root(Path::new("/")));
        assert!(!is_mount_root(&tmp_scratch()));
        assert!(!is_mount_root(Path::new("/nonexistent-xyz")));
        // Positive case, or an always-false mutation would pass unnoticed.
        #[cfg(target_os = "linux")]
        assert!(is_mount_root(Path::new("/proc")));
    }

    #[test]
    fn extract_and_run_is_release_but_never_replaced() {
        // APPIMAGE + non-mount APPDIR whose tree shape-matches a tarball
        // install: not TarballApp of the temp dir, not Unmanaged (skew
        // warnings must still fire) — the explicit no-replace kind.
        let dir = tmp_scratch();
        let img = dir.join("saturn.AppImage");
        fs::write(&img, b"x").unwrap();
        let extraction = dir.join("squashfs-root");
        fs::create_dir_all(extraction.join("usr/bin")).unwrap();
        fs::write(extraction.join("AppRun"), b"#!/bin/sh\n").unwrap();
        let exe = extraction.join("usr/bin/saturn-selfhost");
        fs::write(&exe, b"x").unwrap();
        assert_eq!(
            detect_install(
                Some(img.to_str().unwrap()),
                Some(extraction.to_str().unwrap()),
                &exe,
                mount_no
            ),
            InstallKind::ExtractAndRun
        );
    }

    #[test]
    fn detect_tarball_layout_requires_apprun_and_no_mount() {
        for layout in &LAYOUTS {
            let app = tmp_scratch().join("saturn-selfhost/app");
            let exe = app.join(layout.launcher);
            fs::create_dir_all(exe.parent().unwrap()).unwrap();
            fs::write(&exe, b"x").unwrap();
            // A development or native bundle tree has the launcher path only.
            assert_eq!(
                detect_install(None, None, &exe, mount_no),
                InstallKind::Unmanaged
            );
            fs::write(app.join("AppRun"), b"#!/bin/sh\n").unwrap();
            assert_eq!(
                detect_install(None, None, &exe, mount_no),
                InstallKind::TarballApp(app.clone())
            );
            // A FUSE-mounted AppImage with its env scrubbed (sudo, env -i) is
            // layout-identical; swapping the read-only mount would fail after a
            // wasted download — it must not classify as a tarball install.
            assert_eq!(
                detect_install(None, None, &exe, mount_yes),
                InstallKind::Unmanaged
            );
        }
    }

    #[test]
    fn a_mac_archive_unpacked_over_a_prefix_is_never_replaced() {
        let tgz = make_tgz(&[
            ("saturn/AppRun", b"run", 0o755),
            ("saturn/bin/saturn", MACH_O, 0o755),
            ("saturn/share/mke2fs.conf", b"conf", 0o644),
        ]);
        for prefix in [".local", "opt/app"] {
            let prefix = tmp_scratch().join(prefix);
            unpack_stripped(&tgz, &prefix).unwrap();
            let kind = detect_install(None, None, &prefix.join("bin/saturn"), mount_no);
            assert_eq!(kind, InstallKind::ExtractAndRun);
            assert!(matches!(
                preflight(&kind, "macos", "aarch64"),
                Err(Outcome::ExtractAndRun)
            ));
        }
    }

    #[test]
    fn foreign_appimage_env_falls_through_to_tarball_layout() {
        // A tarball install run inside another AppImage app's terminal sees
        // that app's APPIMAGE/APPDIR; rejection must land on TarballApp, not
        // kill self-update entirely.
        let dir = tmp_scratch();
        let app = dir.join("app");
        fs::create_dir_all(app.join("usr/bin")).unwrap();
        let exe = app.join("usr/bin/saturn-selfhost");
        fs::write(&exe, b"x").unwrap();
        fs::write(app.join("AppRun"), b"#!/bin/sh\n").unwrap();
        let foreign_img = dir.join("Editor.AppImage");
        fs::write(&foreign_img, b"x").unwrap();
        assert_eq!(
            detect_install(
                Some(foreign_img.to_str().unwrap()),
                Some("/tmp/.mount_editorXX"),
                &exe,
                mount_no
            ),
            InstallKind::TarballApp(app)
        );
    }

    #[test]
    fn detect_brew_wins_over_layout_probe() {
        let keg = tmp_scratch().join("Cellar/saturn/0.4.0/libexec");
        let exe = keg.join("bin/saturn");
        fs::create_dir_all(exe.parent().unwrap()).unwrap();
        fs::write(&exe, b"x").unwrap();
        fs::write(keg.join("AppRun"), b"#!/bin/sh\n").unwrap();
        assert_eq!(
            detect_install(None, None, &exe, mount_no),
            InstallKind::Brew
        );
    }

    const ELF: &[u8] = b"\x7fELF-new-binary";
    const MACH_O: &[u8] = b"\xcf\xfa\xed\xfe-new-binary";
    const LINUX: &Layout = &LAYOUTS[0];
    const MACOS: &Layout = &LAYOUTS[1];

    #[test]
    fn replace_appimage_swaps_content_and_sets_exec_bit() {
        let dir = tmp_scratch();
        let target = dir.join("saturn");
        fs::write(&target, b"old").unwrap();
        // A stale staged file from a crashed run must be overwritten, not leak.
        fs::write(dir.join(".saturn.new"), b"stale").unwrap();
        replace_appimage(&target, ELF).unwrap();
        assert_eq!(fs::read(&target).unwrap(), ELF);
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&target).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o755);
        // No staged temp file left beside the target.
        let leftovers: Vec<_> = fs::read_dir(&dir).unwrap().collect();
        assert_eq!(leftovers.len(), 1);
    }

    #[test]
    fn replace_appimage_defuses_planted_staging_symlink() {
        let dir = tmp_scratch();
        let target = dir.join("saturn");
        fs::write(&target, b"old").unwrap();
        let victim = dir.join("victim");
        fs::write(&victim, b"victim-content").unwrap();
        std::os::unix::fs::symlink(&victim, dir.join(".saturn.new")).unwrap();
        replace_appimage(&target, ELF).unwrap();
        // The write must not have followed the planted link, and the installed
        // launcher must be a regular file, not the symlink.
        assert_eq!(fs::read(&victim).unwrap(), b"victim-content");
        assert!(fs::symlink_metadata(&target).unwrap().is_file());
        assert_eq!(fs::read(&target).unwrap(), ELF);
    }

    #[test]
    fn replace_appimage_rejects_non_elf_payloads() {
        let dir = tmp_scratch();
        let target = dir.join("saturn");
        fs::write(&target, b"old").unwrap();
        assert!(replace_appimage(&target, b"<html>rate limited</html>").is_err());
        assert_eq!(fs::read(&target).unwrap(), b"old");
    }

    #[test]
    fn replace_appimage_cleans_staged_file_when_rename_fails() {
        let dir = tmp_scratch();
        let target = dir.join("saturn");
        // rename(file → non-empty dir) fails, exercising the cleanup path.
        fs::create_dir_all(target.join("blocker")).unwrap();
        assert!(replace_appimage(&target, ELF).is_err());
        assert!(!dir.join(".saturn.new").exists());
    }

    type Tgz = tar::Builder<flate2::write::GzEncoder<Vec<u8>>>;

    fn tgz(build: impl FnOnce(&mut Tgz)) -> Vec<u8> {
        let mut builder = tar::Builder::new(flate2::write::GzEncoder::new(
            Vec::new(),
            flate2::Compression::fast(),
        ));
        build(&mut builder);
        builder.into_inner().unwrap().finish().unwrap()
    }

    /// An empty GNU entry header of `kind` and `mode`.
    fn header(kind: tar::EntryType, mode: u32) -> tar::Header {
        let mut h = tar::Header::new_gnu();
        h.set_entry_type(kind);
        h.set_size(0);
        h.set_mode(mode);
        h
    }

    fn make_tgz(entries: &[(&str, &[u8], u32)]) -> Vec<u8> {
        tgz(|builder| {
            for (path, data, mode) in entries {
                let mut h = tar::Header::new_gnu();
                h.set_size(data.len() as u64);
                h.set_mode(*mode);
                builder.append_data(&mut h, path, *data).unwrap();
            }
        })
    }

    #[test]
    fn replace_tarball_app_swaps_prunes_and_keeps_modes() {
        let dir = tmp_scratch();
        let app = dir.join("app");
        fs::create_dir_all(app.join("usr/bin")).unwrap();
        fs::write(app.join("usr/bin/saturn-selfhost"), b"old").unwrap();
        fs::write(app.join("AppRun"), b"old-run").unwrap();
        // Stale staging dirs from a crashed run must be swept, not leaked.
        fs::create_dir_all(dir.join("app.new/stale")).unwrap();
        fs::create_dir_all(dir.join("app.old/stale")).unwrap();
        let tgz = make_tgz(&[
            ("saturn/AppRun", b"new-run", 0o755),
            ("saturn/usr/bin/saturn-selfhost", ELF, 0o755),
            ("saturn/usr/lib/data", b"lib", 0o644),
        ]);
        replace_tarball_app(&app, &tgz, LINUX).unwrap();
        assert_eq!(fs::read(app.join("AppRun")).unwrap(), b"new-run");
        assert_eq!(fs::read(app.join("usr/bin/saturn-selfhost")).unwrap(), ELF);
        use std::os::unix::fs::PermissionsExt;
        let mode = |p: &str| fs::metadata(app.join(p)).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode("AppRun"), 0o755, "exec bit must survive the unpack");
        assert_eq!(mode("usr/lib/data"), 0o644);
        // A crashed run's stale tree must never merge into the installed app.
        assert!(!app.join("stale").exists());
        // Swap dirs must not linger next to the app root.
        let names: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, vec![std::ffi::OsString::from("app")]);
    }

    #[test]
    fn replace_tarball_app_rejects_apprunless_archives_and_keeps_old() {
        let dir = tmp_scratch();
        let app = dir.join("app");
        fs::create_dir_all(&app).unwrap();
        fs::write(app.join("AppRun"), b"old-run").unwrap();
        let tgz = make_tgz(&[("saturn/usr/bin/other", b"x", 0o755)]);
        assert!(replace_tarball_app(&app, &tgz, LINUX).is_err());
        assert_eq!(fs::read(app.join("AppRun")).unwrap(), b"old-run");
        assert!(!dir.join("app.new").exists(), "failed unpack must be swept");
    }

    #[test]
    fn replace_tarball_app_rejects_missing_or_non_elf_launcher() {
        let dir = tmp_scratch();
        let app = dir.join("app");
        fs::create_dir_all(&app).unwrap();
        fs::write(app.join("AppRun"), b"old-run").unwrap();
        // AppRun present but no launcher binary at all.
        let tgz = make_tgz(&[("saturn/AppRun", b"run", 0o755)]);
        assert!(replace_tarball_app(&app, &tgz, LINUX).is_err());
        // Launcher present but not ELF (e.g. an HTML error page in the tar).
        let tgz = make_tgz(&[
            ("saturn/AppRun", b"run", 0o755),
            ("saturn/usr/bin/saturn-selfhost", b"<html>", 0o755),
        ]);
        assert!(replace_tarball_app(&app, &tgz, LINUX).is_err());
        // Valid ELF launcher but no AppRun — pins the AppRun guard itself.
        let tgz = make_tgz(&[("saturn/usr/bin/saturn-selfhost", ELF, 0o755)]);
        assert!(replace_tarball_app(&app, &tgz, LINUX).is_err());
        // Mode-stripped launcher would be unlaunchable after the swap.
        let tgz = make_tgz(&[
            ("saturn/AppRun", b"run", 0o755),
            ("saturn/usr/bin/saturn-selfhost", ELF, 0o644),
        ]);
        assert!(replace_tarball_app(&app, &tgz, LINUX).is_err());
        assert_eq!(fs::read(app.join("AppRun")).unwrap(), b"old-run");
    }

    #[test]
    fn mac_payload_is_a_mach_o_launcher_and_replaces_the_app() {
        let app = tmp_scratch().join("saturn-selfhost/app");
        fs::create_dir_all(&app).unwrap();
        fs::write(app.join("AppRun"), b"old-run").unwrap();
        let run: (&str, &[u8], u32) = ("saturn/AppRun", b"new-run", 0o755);
        for entries in [
            vec![run, ("saturn/bin/saturn", ELF, 0o755)],
            vec![run, ("saturn/bin/saturn", MACH_O, 0o644)],
            vec![run, ("saturn/usr/bin/saturn-selfhost", MACH_O, 0o755)],
            vec![("saturn/bin/saturn", MACH_O, 0o755)],
            vec![
                ("saturn/AppRun", b"new-run", 0o644),
                ("saturn/bin/saturn", MACH_O, 0o755),
            ],
        ] {
            assert!(replace_tarball_app(&app, &make_tgz(&entries), MACOS).is_err());
            assert_eq!(fs::read(app.join("AppRun")).unwrap(), b"old-run");
        }
        let tgz = make_tgz(&[run, ("saturn/bin/saturn", MACH_O, 0o755)]);
        replace_tarball_app(&app, &tgz, MACOS).unwrap();
        assert_eq!(fs::read(app.join("AppRun")).unwrap(), b"new-run");
        // The replaced tree must still classify, or the next update is refused.
        assert_eq!(
            detect_install(None, None, &app.join("bin/saturn"), mount_no),
            InstallKind::TarballApp(app.clone())
        );
        let foreign = make_tgz(&[run, ("saturn/usr/bin/saturn-selfhost", MACH_O, 0o755)]);
        assert!(replace_tarball_app(&app, &foreign, LINUX).is_err());
    }

    #[test]
    fn leftovers_that_cannot_be_deleted_do_not_block_an_update() {
        use std::os::unix::fs::PermissionsExt;
        let chmod = |dir: &Path, mode| {
            fs::set_permissions(dir, fs::Permissions::from_mode(mode)).unwrap();
        };
        let dir = tmp_scratch();
        let app = dir.join("app");
        fs::create_dir_all(&app).unwrap();
        for leftover in ["app.new", "app.old"] {
            let locked = dir.join(leftover).join("locked");
            fs::create_dir_all(&locked).unwrap();
            fs::write(locked.join("file"), b"x").unwrap();
            chmod(&locked, 0o555);
        }
        let unrelated = dir.join("app.old.notes");
        fs::create_dir(&unrelated).unwrap();
        let update = |run: &[u8]| {
            let launcher = ("saturn/usr/bin/saturn-selfhost", ELF, 0o755);
            let tgz = make_tgz(&[("saturn/AppRun", run, 0o755), launcher]);
            replace_tarball_app(&app, &tgz, LINUX).unwrap();
            assert_eq!(fs::read(app.join("AppRun")).unwrap(), run);
            assert!(!app.join("locked").exists());
        };
        update(b"second");
        update(b"third");

        for entry in fs::read_dir(&dir).unwrap() {
            let locked = entry.unwrap().path().join("locked");
            if locked.exists() {
                chmod(&locked, 0o755);
            }
        }
        update(b"fourth");
        assert!(unrelated.exists());
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 2);
    }

    #[test]
    fn downloads_never_leave_tls() {
        let server = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        server.set_nonblocking(true).unwrap();
        let url = format!("http://{}/", server.local_addr().unwrap());
        let sent = async_rt().unwrap().block_on(async {
            let client = http_client().timeout(Duration::from_secs(5)).build();
            client.unwrap().get(url).send().await
        });
        assert!(sent.unwrap_err().is_builder());
        assert!(server.accept().is_err(), "plain http must not be dialled");
    }

    #[test]
    fn a_failed_staging_names_the_directory_and_keeps_the_app() {
        let dir = tmp_scratch();
        let app = dir.join("app");
        fs::create_dir_all(&app).unwrap();
        fs::write(app.join("AppRun"), b"old-run").unwrap();
        // A dangling link is invisible to exists() and refuses create_dir_all.
        std::os::unix::fs::symlink(dir.join("gone/x"), dir.join("app.new")).unwrap();
        let tgz = make_tgz(&[("saturn/AppRun", b"new-run", 0o755)]);
        let err = replace_tarball_app(&app, &tgz, LINUX).unwrap_err();
        assert!(format!("{err:#}").contains("app.new"), "{err:#}");
        assert_eq!(fs::read(app.join("AppRun")).unwrap(), b"old-run");
    }

    #[test]
    fn unpack_rejects_sparse_entries() {
        let mut h = header(tar::EntryType::GNUSparse, 0o644);
        // tar-rs reads real_size while iterating sparse entries; a valid
        // octal field is needed for the entry to reach the guard at all.
        h.as_gnu_mut().unwrap().realsize = *b"00000000000\0";
        let tgz = tgz(|b| {
            b.append_data(&mut h, "saturn/usr/bin/sparse", &[][..])
                .unwrap()
        });
        let err = unpack_stripped(&tgz, &tmp_scratch()).unwrap_err();
        assert!(err.to_string().contains("sparse"), "{err}");
    }

    #[test]
    fn transient_statuses_are_exactly_5xx_429_408_and_transport() {
        use reqwest::StatusCode;
        assert!(transient_status(None));
        assert!(transient_status(Some(StatusCode::INTERNAL_SERVER_ERROR)));
        assert!(transient_status(Some(StatusCode::BAD_GATEWAY)));
        assert!(transient_status(Some(StatusCode::TOO_MANY_REQUESTS)));
        assert!(transient_status(Some(StatusCode::REQUEST_TIMEOUT)));
        assert!(!transient_status(Some(StatusCode::NOT_FOUND)));
        assert!(!transient_status(Some(StatusCode::FORBIDDEN)));
        assert!(!transient_status(Some(StatusCode::OK)));
    }

    #[test]
    fn replace_tarball_app_restores_a_stranded_old_dir_first() {
        // Crash between the fallback's renames: .old holds the install, no
        // app dir. The next update must restore it, then proceed normally.
        let dir = tmp_scratch();
        let app = dir.join("app");
        let old = dir.join("app.old");
        fs::create_dir_all(old.join("usr/bin")).unwrap();
        fs::write(old.join("AppRun"), b"stranded-run").unwrap();
        let tgz = make_tgz(&[
            ("saturn/AppRun", b"new-run", 0o755),
            ("saturn/usr/bin/saturn-selfhost", ELF, 0o755),
        ]);
        replace_tarball_app(&app, &tgz, LINUX).unwrap();
        assert_eq!(fs::read(app.join("AppRun")).unwrap(), b"new-run");
        assert!(!old.exists());
        assert!(!dir.join("app.new").exists());
    }

    #[test]
    fn exchange_paths_swaps_both_directories() {
        let dir = tmp_scratch();
        let a = dir.join("a");
        let b = dir.join("b");
        fs::create_dir_all(&a).unwrap();
        fs::create_dir_all(&b).unwrap();
        fs::write(a.join("f"), b"from-a").unwrap();
        fs::write(b.join("f"), b"from-b").unwrap();
        exchange_paths(&a, &b).unwrap();
        assert_eq!(fs::read(a.join("f")).unwrap(), b"from-b");
        assert_eq!(fs::read(b.join("f")).unwrap(), b"from-a");
    }

    #[test]
    fn install_fallback_rolls_back_when_second_rename_fails() {
        let dir = tmp_scratch();
        let app = dir.join("app");
        fs::create_dir_all(&app).unwrap();
        fs::write(app.join("AppRun"), b"old-run").unwrap();
        // new_dir absent: with exchange forced off, rename(new → app) fails
        // after the old dir was staged away — rollback must restore it.
        let missing_new = dir.join("app.new");
        let old_dir = dir.join("app.old");
        fn no_exchange(_: &Path, _: &Path) -> std::io::Result<()> {
            Err(std::io::Error::from(std::io::ErrorKind::Unsupported))
        }
        assert!(install_new_app_dir(no_exchange, &app, &missing_new, &old_dir).is_err());
        assert_eq!(fs::read(app.join("AppRun")).unwrap(), b"old-run");
        assert!(!old_dir.exists(), "rollback must move the old dir back");
    }

    #[test]
    fn unpack_rejects_traversal_entries() {
        // tar's Builder refuses `..` itself, so forge the header name raw —
        // the on-wire form a hostile archive would carry.
        let data = b"x";
        let mut h = tar::Header::new_gnu();
        {
            let name = b"saturn/../evil";
            h.as_old_mut().name[..name.len()].copy_from_slice(name);
        }
        h.set_size(data.len() as u64);
        h.set_mode(0o644);
        h.set_cksum();
        let tgz = tgz(|b| b.append(&h, &data[..]).unwrap());

        // Nested dest: escape would land in `outer`, which we own and assert on.
        let outer = tmp_scratch();
        let dest = outer.join("dest");
        fs::create_dir_all(&dest).unwrap();
        assert!(unpack_stripped(&tgz, &dest).is_err());
        assert!(!outer.join("evil").exists());
    }

    #[test]
    fn unpack_rejects_hard_links() {
        let mut h = header(tar::EntryType::Link, 0o644);
        let tgz = tgz(|b| {
            b.append_link(&mut h, "saturn/usr/lib/x", "sub/victim")
                .unwrap()
        });
        let dir = tmp_scratch();
        let err = unpack_stripped(&tgz, &dir).unwrap_err();
        assert!(err.to_string().contains("hard link"), "{err}");
    }

    #[test]
    fn unpack_rejects_escaping_symlinks_and_keeps_relative_ones() {
        let symlink = |path: &str, target: &str| {
            let mut h = header(tar::EntryType::Symlink, 0o777);
            tgz(|b| b.append_link(&mut h, path, target).unwrap())
        };
        let dir = tmp_scratch();
        let tgz = symlink("saturn/usr/lib/libkrun.so.1", "libkrun.so.1.9.9");
        unpack_stripped(&tgz, &dir).unwrap();
        let link = fs::read_link(dir.join("usr/lib/libkrun.so.1")).unwrap();
        assert_eq!(link, PathBuf::from("libkrun.so.1.9.9"));
        for (path, target) in [
            ("saturn/usr/lib/evil", "../../../etc/passwd"),
            ("saturn/usr/lib/abs", "/etc/passwd"),
        ] {
            assert!(unpack_stripped(&symlink(path, target), &tmp_scratch()).is_err());
        }
    }

    #[test]
    fn unpack_syncs_unreadable_mode_entries_via_the_handle() {
        // A 0o000 entry cannot be reopened for fsync; the unpack handle must
        // be used instead or the whole update aborts on EACCES.
        let dir = tmp_scratch();
        let tgz = make_tgz(&[("saturn/locked", b"x", 0o000)]);
        unpack_stripped(&tgz, &dir).unwrap();
        assert!(dir.join("locked").exists());
    }

    #[test]
    fn unpack_skips_non_file_entry_types() {
        let mut h = header(tar::EntryType::Fifo, 0o644);
        let tgz = tgz(|b| b.append_data(&mut h, "saturn/pipe", &[][..]).unwrap());
        let dir = tmp_scratch();
        unpack_stripped(&tgz, &dir).unwrap();
        assert!(!dir.join("pipe").exists());
    }
}
