//! File tools enter the pinned worker mount/root on an unshared filesystem thread.
//! Request-selected filesystem operations run without supplementary groups or
//! effective capabilities, under the configured outer agent filesystem identity.
//! Restoration uses pinned core handles; a failed restore aborts rather than
//! returning a compromised thread to the blocking pool. No arbitrary subprocess
//! or agent callback may run in this narrowly mediated interval.

use std::path::{Path, PathBuf};
#[cfg(target_os = "linux")]
use std::sync::OnceLock;

/// Whether this process runs as root (euid 0); computed once.
#[cfg(target_os = "linux")]
fn is_root() -> bool {
    static IS_ROOT: OnceLock<bool> = OnceLock::new();
    // SAFETY: geteuid is always-successful and thread-safe.
    *IS_ROOT.get_or_init(|| unsafe { libc::geteuid() } == 0)
}

/// Resolve `user` to its passwd `(uid, gid)`; `None` when unknown.
#[cfg(target_os = "linux")]
pub(crate) fn resolve_agent_ids(user: &str) -> Option<(u32, u32)> {
    super::agent_ns::passwd_entry(user).map(|entry| (entry.uid, entry.gid))
}

/// Restores the thread's fsuid/fsgid on drop; blocking threads are pooled so
/// leaving the switch in place would leak the agent identity to later work.
#[cfg(target_os = "linux")]
struct FsIdGuard {
    prev_uid: u32,
    prev_gid: u32,
}

#[cfg(target_os = "linux")]
impl Drop for FsIdGuard {
    fn drop(&mut self) {
        // SAFETY: setfsgid/setfsuid affect only the calling thread and never
        // fail; restoring the captured previous ids is best-effort by design.
        unsafe {
            libc::setfsuid(self.prev_uid);
            libc::setfsgid(self.prev_gid);
            if libc::setfsuid(self.prev_uid) as u32 != self.prev_uid
                || libc::setfsgid(self.prev_gid) as u32 != self.prev_gid
            {
                std::process::abort();
            }
        }
    }
}

/// Switch fsgid then fsuid to `(uid, gid)`, verifying the fsuid switch took.
/// setfsuid returns the previous fsuid and never errors, so a second call
/// reads back the current value to confirm effectiveness. Returns a guard
/// that restores the previous ids on drop, or `Err` if the switch failed.
#[cfg(target_os = "linux")]
fn switch_fs_identity(uid: u32, gid: u32) -> Result<FsIdGuard, String> {
    // SAFETY: setfsgid/setfsuid are thread-local, always-return calls; the
    // return value is the previous id, which we capture to restore later.
    let (prev_gid, prev_uid) = unsafe {
        let prev_gid = libc::setfsgid(gid) as u32;
        let prev_uid = libc::setfsuid(uid) as u32;
        // Second setfsuid returns the now-current fsuid without changing it.
        let cur_uid = libc::setfsuid(uid) as u32;
        let cur_gid = libc::setfsgid(gid) as u32;
        if cur_uid != uid || cur_gid != gid {
            libc::setfsgid(prev_gid);
            libc::setfsuid(prev_uid);
            return Err(format!(
                "failed to switch fs identity to uid {uid} (still {cur_uid})"
            ));
        }
        (prev_gid, prev_uid)
    };
    Ok(FsIdGuard { prev_uid, prev_gid })
}

/// Run `f` under the agent user's filesystem identity inside spawn_blocking.
///
/// Semantics:
/// - `user` unset → run `f` unchanged (byte-identical to the no-user path).
/// - non-root process → passthrough (dev parity; runuser-bash behaves the same).
/// - root + switch failed → hard error for the op.
/// - root + user resolves → switch fsuid/fsgid, run `f`, restore on drop.
async fn with_fs_identity<T, F>(user: Option<&str>, f: F) -> Result<T, String>
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    #[cfg(target_os = "linux")]
    {
        let user = match user {
            Some(u) if is_root() => u.to_string(),
            _ => {
                return tokio::task::spawn_blocking(f)
                    .await
                    .map_err(|e| format!("fs task join error: {e}"));
            }
        };
        tokio::task::spawn_blocking(move || {
            let Some((uid, gid)) = resolve_agent_ids(&user) else {
                return Err(format!("could not resolve uid/gid for user '{user}'"));
            };
            let _guard = switch_fs_identity(uid, gid)?;
            Ok(f())
        })
        .await
        .map_err(|e| format!("fs task join error: {e}"))?
    }

    #[cfg(not(target_os = "linux"))]
    {
        let _ = user;
        tokio::task::spawn_blocking(f)
            .await
            .map_err(|e| format!("fs task join error: {e}"))
    }
}

pub async fn with_agent_fs<T, F>(user: Option<&str>, f: F) -> Result<T, String>
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    match super::agent_ns::managed_config() {
        Some(config) => with_agent_fs_config(config, f).await,
        None => with_fs_identity(user, f).await,
    }
}

/// Apply the configured worker view before any filesystem access.
pub async fn with_agent_fs_config<T, F>(
    config: &crate::config::BashConfig,
    f: F,
) -> Result<T, String>
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    let config = super::agent_ns::managed_config().unwrap_or(config);
    let namespace = super::agent_ns::try_from_bash_config(config)?;
    let Some(namespace) = namespace else {
        return with_fs_identity(config.user.as_deref(), f).await;
    };
    #[cfg(target_os = "linux")]
    {
        let user = config
            .user
            .as_deref()
            .ok_or("agent filesystem identity is required")?;
        let (uid, gid) =
            resolve_agent_ids(user).ok_or("cannot resolve agent filesystem identity")?;
        tokio::task::spawn_blocking(move || {
            let _entered = ManagedFsDomain::enter(&namespace, uid, gid)?;
            Ok(f())
        })
        .await
        .map_err(|e| format!("fs task join error: {e}"))?
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (namespace, f);
        Err("agent files require the managed Linux VM".into())
    }
}

pub(crate) fn with_agent_fs_blocking<T>(
    user: Option<&str>,
    operation: impl FnOnce() -> T,
) -> Result<T, String> {
    #[cfg(target_os = "linux")]
    if let Some(config) = super::agent_ns::managed_config() {
        let namespace = super::agent_ns::require_from_bash_config(config)?;
        let user = config
            .user
            .as_deref()
            .ok_or("missing agent filesystem identity")?;
        let (uid, gid) = resolve_agent_ids(user).ok_or("unknown agent filesystem identity")?;
        let _entered = ManagedFsDomain::enter(&namespace, uid, gid)?;
        return Ok(operation());
    }
    #[cfg(target_os = "linux")]
    if let Some(user) = user.filter(|_| is_root()) {
        let (uid, gid) = resolve_agent_ids(user).ok_or("unknown agent filesystem identity")?;
        let _identity = switch_fs_identity(uid, gid)?;
        return Ok(operation());
    }
    let _ = user;
    Ok(operation())
}

/// Read only the opened regular inode; never perform device/pipe I/O after a
/// pathname metadata check. These helpers must run inside the worker domain.
pub(crate) fn read_regular(path: &Path) -> std::io::Result<Vec<u8>> {
    use std::io::Read;
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    regular_flags(&mut options);
    let mut file = options.open(path)?;
    require_regular(&file)?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// Enforce a payload ceiling on one opened regular inode, both before allocation
/// and during reading in case that inode grows after its metadata was inspected.
#[cfg(test)]
pub(crate) fn read_regular_limited(path: &Path, limit: u64) -> std::io::Result<Vec<u8>> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    regular_flags(&mut options);
    let file = options.open(path)?;
    require_regular(&file)?;
    let size = file.metadata()?.len();
    if size > limit {
        return Err(binary_limit_error(limit));
    }
    read_limited_payload(file, limit)
}

fn read_limited_payload(reader: impl std::io::Read, limit: u64) -> std::io::Result<Vec<u8>> {
    use std::io::Read;
    let mut bytes = Vec::new();
    reader
        .take(limit.saturating_add(1))
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(binary_limit_error(limit));
    }
    Ok(bytes)
}

fn binary_limit_error(limit: u64) -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::InvalidData,
        format!("binary file exceeds limit of {limit} bytes"),
    )
}

#[cfg(test)]
pub(crate) fn write_regular(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true);
    regular_flags(&mut options);
    let mut file = options.open(path)?;
    require_regular(&file)?;
    // Do not truncate until the ACTUALLY opened inode is known to be regular.
    file.set_len(0)?;
    file.write_all(bytes)
}

/// Where auto-mode approval let a file call's path land.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ApprovedTarget {
    /// Statically allowed: inside these canonical roots and not Saturn state;
    /// a write must also not land on a path a later build or shell executes.
    Within {
        roots: Vec<PathBuf>,
        home: Option<PathBuf>,
        write: bool,
    },
    /// Judged by the classifier as exactly this canonical target.
    Exact(PathBuf),
    /// One human-approved write to the same canonical target and file state.
    RetryWrite(WritePin),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WritePin {
    path: PathBuf,
    target: WriteTarget,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum WriteTarget {
    Existing(FileStamp),
    Absent(FileStamp),
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct FileStamp {
    device: u64,
    inode: u64,
    changed: (i64, i64),
    modified: (i64, i64),
    size: u64,
}

impl From<&std::fs::Metadata> for FileStamp {
    fn from(meta: &std::fs::Metadata) -> Self {
        use std::os::unix::fs::MetadataExt as _;
        Self {
            device: meta.dev(),
            inode: meta.ino(),
            changed: (meta.ctime(), meta.ctime_nsec()),
            modified: (meta.mtime(), meta.mtime_nsec()),
            size: meta.len(),
        }
    }
}

impl WritePin {
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn is_new(&self) -> bool {
        matches!(self.target, WriteTarget::Absent(_))
    }

    /// Capture in the same filesystem view and identity as the eventual write.
    pub(crate) async fn capture(ctx: &super::ToolContext<'_>, raw: &str) -> Option<Self> {
        let path = super::read_file::resolve_path(ctx, raw);
        let sandbox = ctx.sandbox.clone();
        let protected = ctx.protected_paths.clone();
        with_agent_fs(ctx.config.bash.user.as_deref(), move || {
            super::protected::validate_tool_path(&sandbox, &protected, &path, "written").ok()?;
            let path = super::sandbox::safe_canonicalize(&path).ok()?;
            let target = match std::fs::symlink_metadata(&path) {
                Ok(meta) if meta.is_file() => {
                    use std::os::unix::fs::MetadataExt as _;
                    if meta.nlink() != 1 {
                        return None;
                    }
                    WriteTarget::Existing((&meta).into())
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    let parent = std::fs::symlink_metadata(path.parent()?).ok()?;
                    if !parent.is_dir() {
                        return None;
                    }
                    WriteTarget::Absent((&parent).into())
                }
                _ => return None,
            };
            Some(Self { path, target })
        })
        .await
        .ok()
        .flatten()
    }

    fn check_existing(&self, meta: &std::fs::Metadata) -> std::io::Result<()> {
        use std::os::unix::fs::MetadataExt as _;
        match &self.target {
            WriteTarget::Existing(stamp) if meta.nlink() == 1 && *stamp == meta.into() => Ok(()),
            _ => Err(bound_denied("file changed after tool approval")),
        }
    }

    fn check_parent(&self, meta: &std::fs::Metadata) -> std::io::Result<()> {
        match &self.target {
            WriteTarget::Absent(stamp) if *stamp == meta.into() => Ok(()),
            _ => Err(bound_denied("file or parent changed after tool approval")),
        }
    }
}

impl ApprovedTarget {
    fn permits(&self, canonical: &Path, protected: &super::protected::ProtectedPaths) -> bool {
        match self {
            Self::Within { roots, home, write } => {
                roots.iter().any(|root| canonical.starts_with(root))
                    && !crate::approval::rules::is_state_path(canonical, protected, home.as_deref())
                    && !(*write && crate::approval::rules::exec_bearing_canonical(canonical))
            }
            Self::Exact(target) => canonical == target,
            Self::RetryWrite(pin) => canonical == pin.path,
        }
    }
}

tokio::task_local! {
    static APPROVED: Option<ApprovedTarget>;
}

/// Runs one dispatched tool call bound to what its approval judged.
pub async fn with_approved_target<F: std::future::Future>(
    target: Option<ApprovedTarget>,
    fut: F,
) -> F::Output {
    APPROVED.scope(target, fut).await
}

#[derive(Clone)]
struct RetryWindow {
    expires: tokio::time::Instant,
    interrupt: tokio::sync::watch::Receiver<Option<crate::interrupt::InterruptCause>>,
    active: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

tokio::task_local! {
    static RETRY_WINDOW: RetryWindow;
}

/// The blocking filesystem task may outlive its dispatch future. Revoking
/// this window on drop lets the actual mutation check stop/expiry itself.
pub(crate) async fn with_retry_window<F: std::future::Future>(
    expires: tokio::time::Instant,
    interrupt: tokio::sync::watch::Receiver<Option<crate::interrupt::InterruptCause>>,
    fut: F,
) -> F::Output {
    struct Revoke(std::sync::Arc<std::sync::atomic::AtomicBool>);
    impl Drop for Revoke {
        fn drop(&mut self) {
            self.0.store(false, std::sync::atomic::Ordering::Release);
        }
    }
    let active = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
    let _revoke = Revoke(active.clone());
    RETRY_WINDOW
        .scope(
            RetryWindow {
                expires,
                interrupt,
                active,
            },
            fut,
        )
        .await
}

/// The path policy an agent file tool re-applies to the inode it opens.
#[derive(Clone)]
pub(crate) struct OpenPolicy {
    pub sandbox: super::sandbox::SandboxPolicy,
    pub protected: super::protected::ProtectedPaths,
    pub approved: Option<ApprovedTarget>,
    retry: Option<RetryWindow>,
}

impl OpenPolicy {
    pub(crate) fn of(ctx: &super::ToolContext<'_>) -> Self {
        // The gate resolves in the core view; a managed worker view differs.
        let approved = APPROVED
            .try_with(Clone::clone)
            .ok()
            .flatten()
            .filter(|scope| {
                matches!(scope, ApprovedTarget::RetryWrite(_))
                    || super::agent_ns::managed_config().is_none()
            });
        Self {
            sandbox: ctx.sandbox.clone(),
            protected: ctx.protected_paths.clone(),
            approved,
            retry: RETRY_WINDOW.try_with(Clone::clone).ok(),
        }
    }

    fn check_retry_window(&self) -> std::io::Result<()> {
        if matches!(&self.approved, Some(ApprovedTarget::RetryWrite(_)))
            && !self.retry.as_ref().is_some_and(|window| {
                window.active.load(std::sync::atomic::Ordering::Acquire)
                    && window.interrupt.has_changed().is_ok()
                    && window.interrupt.borrow().is_none()
                    && tokio::time::Instant::now() < window.expires
            })
        {
            return Err(bound_denied("tool approval expired or was cancelled"));
        }
        Ok(())
    }

    /// Re-applies every layer to `canonical`, the exact path about to be opened.
    fn check(&self, canonical: &Path) -> std::io::Result<()> {
        self.check_retry_window()?;
        super::protected::validate_tool_path(&self.sandbox, &self.protected, canonical, "accessed")
            .map_err(|e| bound_denied(&e))?;
        match &self.approved {
            Some(approved) if !approved.permits(canonical, &self.protected) => Err(bound_denied(
                "path no longer resolves to the target auto mode approved",
            )),
            _ => Ok(()),
        }
    }
}

fn bound_denied(why: &str) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::PermissionDenied, why.to_string())
}

/// Opens `path` bound to what the policy checked: the canonical path is
/// validated, then opened with no symlink in any component (a swap after the
/// check fails), and a hard-linked inode must not belong to a protected root.
fn open_bound(
    path: &Path,
    policy: &OpenPolicy,
    access: libc::c_int,
) -> std::io::Result<std::fs::File> {
    let canonical = super::sandbox::safe_canonicalize(path)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::NotFound, e.to_string()))?;
    policy.check(&canonical)?;
    let file = open_no_symlinks(&canonical, access)?;
    require_regular(&file)?;
    use std::os::unix::fs::MetadataExt as _;
    let meta = file.metadata()?;
    if let Some(ApprovedTarget::RetryWrite(pin)) = &policy.approved {
        pin.check_existing(&meta)?;
    }
    if meta.nlink() > 1 && policy.protected.holds_inode(meta.dev(), meta.ino()) {
        return Err(bound_denied("file is a hard link to a protected path"));
    }
    Ok(file)
}

const READ: libc::c_int = libc::O_RDONLY;
const WRITE: libc::c_int = libc::O_WRONLY | libc::O_CREAT;

fn open_flags(access: libc::c_int) -> libc::c_int {
    libc::O_CLOEXEC | libc::O_NOCTTY | libc::O_NONBLOCK | access
}

fn open_mode(access: libc::c_int) -> libc::c_uint {
    if access & libc::O_CREAT == 0 {
        0
    } else {
        0o666
    }
}

/// Opens absolute `path`, refusing a symlink anywhere along it.
fn open_no_symlinks(path: &Path, access: libc::c_int) -> std::io::Result<std::fs::File> {
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::FromRawFd;
        use std::os::unix::ffi::OsStrExt;
        #[repr(C)]
        struct OpenHow {
            flags: u64,
            mode: u64,
            resolve: u64,
        }
        const RESOLVE_NO_MAGICLINKS: u64 = 0x02;
        const RESOLVE_NO_SYMLINKS: u64 = 0x04;
        let raw = std::ffi::CString::new(path.as_os_str().as_bytes())
            .map_err(|_| bound_denied("path contains NUL"))?;
        let how = OpenHow {
            flags: open_flags(access) as u64,
            mode: open_mode(access) as u64,
            resolve: RESOLVE_NO_SYMLINKS | RESOLVE_NO_MAGICLINKS,
        };
        // SAFETY: `raw` and `how` outlive the call; size matches the struct.
        let fd = unsafe {
            libc::syscall(
                libc::SYS_openat2,
                libc::AT_FDCWD,
                raw.as_ptr(),
                &how,
                std::mem::size_of::<OpenHow>(),
            )
        };
        if fd >= 0 {
            // SAFETY: the kernel returned a fresh descriptor we now own.
            return Ok(unsafe { std::fs::File::from_raw_fd(fd as i32) });
        }
        let error = std::io::Error::last_os_error();
        if !matches!(
            error.raw_os_error(),
            Some(libc::ENOSYS | libc::EPERM | libc::E2BIG)
        ) {
            return Err(error);
        }
    }
    open_walk(path, access)
}

/// Component-by-component `openat` with `O_NOFOLLOW`, for kernels without
/// `openat2`; `path` must be absolute and free of `.`/`..`.
fn open_walk(path: &Path, access: libc::c_int) -> std::io::Result<std::fs::File> {
    use std::os::fd::AsRawFd;
    use std::os::unix::ffi::OsStrExt;
    use std::path::Component;
    let mut names = Vec::new();
    for component in path.components() {
        match component {
            Component::RootDir => {}
            Component::Normal(name) => names.push(
                std::ffi::CString::new(name.as_bytes())
                    .map_err(|_| bound_denied("path contains NUL"))?,
            ),
            _ => return Err(bound_denied("path is not absolute and normalized")),
        }
    }
    let last = names
        .pop()
        .ok_or_else(|| bound_denied("path names no file"))?;
    let dir_flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    let mut dir = open_at(libc::AT_FDCWD, c"/", dir_flags, 0)?;
    for name in &names {
        dir = open_at(dir.as_raw_fd(), name, dir_flags, 0)?;
    }
    open_at(
        dir.as_raw_fd(),
        &last,
        open_flags(access) | libc::O_NOFOLLOW,
        open_mode(access),
    )
}

// Search refuses links, including swaps after directory enumeration.
pub(super) fn open_search(
    path: &Path,
    policy: &OpenPolicy,
    dir: bool,
) -> std::io::Result<std::fs::File> {
    use crate::approval::rules::{is_credential_store, is_state_path};
    use std::os::unix::fs::MetadataExt;
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
    if policy.sandbox.enabled
        && !policy
            .sandbox
            .allowed_roots
            .iter()
            .any(|root| path.starts_with(root))
    {
        return Err(bound_denied("search outside sandbox"));
    }
    if is_state_path(path, &policy.protected, home.as_deref()) || is_credential_store(path) {
        return Err(bound_denied("search excludes state and credential stores"));
    }
    policy.check(path)?;
    let file = open_no_symlinks(path, if dir { READ | libc::O_DIRECTORY } else { READ })?;
    if !dir {
        require_regular(&file)?;
        if file.metadata()?.nlink() != 1 {
            return Err(bound_denied("search excludes hard links"));
        }
    }
    Ok(file)
}

/// [`read_regular`] through [`open_bound`].
pub(crate) fn read_bound(path: &Path, policy: &OpenPolicy) -> std::io::Result<Vec<u8>> {
    use std::io::Read;
    let mut file = open_bound(path, policy, READ)?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(bytes)
}

pub(crate) fn read_bound_text(path: &Path, policy: &OpenPolicy) -> std::io::Result<String> {
    String::from_utf8(read_bound(path, policy)?)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))
}

/// A payload-capped read through [`open_bound`].
pub(crate) fn read_bound_limited(
    path: &Path,
    policy: &OpenPolicy,
    limit: u64,
) -> std::io::Result<Vec<u8>> {
    let file = open_bound(path, policy, READ)?;
    if file.metadata()?.len() > limit {
        return Err(binary_limit_error(limit));
    }
    read_limited_payload(file, limit)
}

/// A truncating write through [`open_bound`], after the inode is known regular.
#[cfg(test)]
pub(crate) fn write_bound(path: &Path, policy: &OpenPolicy, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut file = open_bound(path, policy, WRITE)?;
    file.set_len(0)?;
    file.write_all(bytes)
}

/// The bytes and inode an optimistic-concurrency check verified.
#[derive(Debug)]
pub(crate) struct Verified {
    pub contents: String,
    dev: u64,
    ino: u64,
}

/// [`read_bound_text`] that also records which inode was read.
pub(crate) fn read_bound_verified(path: &Path, policy: &OpenPolicy) -> std::io::Result<Verified> {
    use std::io::Read;
    use std::os::unix::fs::MetadataExt as _;
    let mut file = open_bound(path, policy, READ)?;
    let meta = file.metadata()?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    let contents = String::from_utf8(bytes)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
    Ok(Verified {
        contents,
        dev: meta.dev(),
        ino: meta.ino(),
    })
}

fn changed_since_read() -> std::io::Error {
    std::io::Error::other("File has changed since you read it. Re-read the file.")
}

/// Overwrites `verified` only while it is still the inode at `path` and still
/// holds the verified bytes, both checked under the descriptor that writes.
pub(crate) fn write_bound_replace(
    path: &Path,
    policy: &OpenPolicy,
    verified: &Verified,
    bytes: &[u8],
) -> std::io::Result<()> {
    use std::io::{Read, Seek, Write};
    use std::os::unix::fs::MetadataExt as _;
    let mut file = match open_bound(path, policy, libc::O_RDWR) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(changed_since_read())
        }
        opened => opened?,
    };
    let meta = file.metadata()?;
    if (meta.dev(), meta.ino()) != (verified.dev, verified.ino) {
        return Err(changed_since_read());
    }
    let mut current = Vec::new();
    file.read_to_end(&mut current)?;
    if current != verified.contents.as_bytes() {
        return Err(changed_since_read());
    }
    file.rewind()?;
    if let Some(ApprovedTarget::RetryWrite(pin)) = &policy.approved {
        pin.check_existing(&file.metadata()?)?;
    }
    policy.check_retry_window()?;
    file.set_len(0)?;
    file.write_all(bytes)
}

/// Writes a new file: the canonical path is checked, then missing parents
/// are made under held directory descriptors that never follow a symlink.
pub(crate) fn write_bound_new(
    path: &Path,
    policy: &OpenPolicy,
    bytes: &[u8],
) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::fd::AsRawFd;
    use std::os::unix::ffi::OsStrExt;
    let canonical = super::sandbox::safe_canonicalize(path)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::NotFound, e.to_string()))?;
    policy.check(&canonical)?;
    #[cfg(test)]
    seam::run("parents", path);
    let (Some(parent), Some(name)) = (canonical.parent(), canonical.file_name()) else {
        return Err(bound_denied("path names no file"));
    };
    let dir = if let Some(ApprovedTarget::RetryWrite(pin)) = &policy.approved {
        let dir = open_no_symlinks(parent, READ | libc::O_DIRECTORY)?;
        pin.check_parent(&dir.metadata()?)?;
        dir
    } else {
        open_dir_creating(parent)?
    };
    let name =
        std::ffi::CString::new(name.as_bytes()).map_err(|_| bound_denied("path contains NUL"))?;
    let flags = open_flags(WRITE) | libc::O_EXCL | libc::O_NOFOLLOW;
    policy.check_retry_window()?;
    let mut file = match open_at(dir.as_raw_fd(), &name, flags, open_mode(WRITE)) {
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                "File already exists. Provide expected_hash from a read_file call.",
            ))
        }
        opened => opened?,
    };
    file.write_all(bytes)
}

/// Opens absolute, normalized `dir`, creating missing components with
/// `mkdirat`; every component is opened `O_NOFOLLOW` beneath its parent.
fn open_dir_creating(dir: &Path) -> std::io::Result<std::fs::File> {
    use std::os::fd::AsRawFd;
    use std::os::unix::ffi::OsStrExt;
    use std::path::Component;
    let dir_flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    let mut current = open_at(libc::AT_FDCWD, c"/", dir_flags, 0)?;
    for component in dir.components() {
        let name = match component {
            Component::RootDir => continue,
            Component::Normal(name) => std::ffi::CString::new(name.as_bytes())
                .map_err(|_| bound_denied("path contains NUL"))?,
            _ => return Err(bound_denied("path is not absolute and normalized")),
        };
        current = match open_at(current.as_raw_fd(), &name, dir_flags, 0) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                // SAFETY: `name` is a valid C string; `current` is an open directory.
                if unsafe { libc::mkdirat(current.as_raw_fd(), name.as_ptr(), 0o777) } != 0 {
                    let error = std::io::Error::last_os_error();
                    if error.kind() != std::io::ErrorKind::AlreadyExists {
                        return Err(error);
                    }
                }
                open_at(current.as_raw_fd(), &name, dir_flags, 0)?
            }
            opened => opened?,
        };
    }
    Ok(current)
}

fn open_at(
    dir: libc::c_int,
    name: &std::ffi::CStr,
    flags: libc::c_int,
    mode: libc::c_uint,
) -> std::io::Result<std::fs::File> {
    use std::os::fd::FromRawFd;
    // SAFETY: `name` is a valid C string; `dir` is an open descriptor.
    let fd = unsafe { libc::openat(dir, name.as_ptr(), flags, mode) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: the kernel returned a fresh descriptor we now own.
    Ok(unsafe { std::fs::File::from_raw_fd(fd) })
}

/// Deterministic check-to-use interleavings for race regression tests.
#[cfg(test)]
pub(crate) mod seam {
    use std::path::{Path, PathBuf};
    type Hook = Box<dyn FnOnce() + Send>;
    static HOOKS: std::sync::Mutex<Vec<(&'static str, PathBuf, Hook)>> =
        std::sync::Mutex::new(Vec::new());

    /// Runs `hook` once when `stage` is reached for `path`.
    pub(crate) fn before(stage: &'static str, path: &Path, hook: impl FnOnce() + Send + 'static) {
        let mut hooks = HOOKS.lock().unwrap();
        hooks.push((stage, path.to_path_buf(), Box::new(hook)));
    }

    pub(crate) fn run(stage: &'static str, path: &Path) {
        let due: Vec<Hook> = {
            let mut hooks = HOOKS.lock().unwrap();
            let (due, kept): (Vec<_>, Vec<_>) = std::mem::take(&mut *hooks)
                .into_iter()
                .partition(|(s, p, _)| *s == stage && p == path);
            *hooks = kept;
            due.into_iter().map(|(_, _, hook)| hook).collect()
        };
        for hook in due {
            hook();
        }
    }
}

fn regular_flags(options: &mut std::fs::OpenOptions) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY);
    }
}

fn require_regular(file: &std::fs::File) -> std::io::Result<()> {
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "only regular files can be consumed or written",
        ));
    }
    Ok(())
}

/// Directory-relative, kernel-contained open of an upload. Canonicalization is
/// only for compatible alias resolution; openat2 enforces containment AT OPEN.
/// There is no unsupported-kernel fallback in the production Linux guest.
fn open_upload(root: &Path, path: &Path, write: bool) -> std::io::Result<std::fs::File> {
    let canonical_root = std::fs::canonicalize(root)?;
    let relative = upload_relative(root, &canonical_root, path, write)?;
    if relative.as_os_str().is_empty() {
        return Err(upload_denied());
    }
    open_beneath(&canonical_root, &relative, write)
}

fn upload_relative(
    root: &Path,
    canonical_root: &Path,
    path: &Path,
    write: bool,
) -> std::io::Result<PathBuf> {
    if !write {
        let canonical_path = std::fs::canonicalize(path)?;
        let relative = canonical_path.strip_prefix(canonical_root);
        return Ok(relative.map_err(|_| upload_denied())?.to_path_buf());
    }
    let requested = match path.is_absolute() {
        true => path.strip_prefix(root).map_err(|_| upload_denied())?,
        false => path,
    };
    if requested
        .components()
        .any(|part| !matches!(part, std::path::Component::Normal(_)))
    {
        return Err(upload_denied());
    }
    Ok(requested.to_path_buf())
}

fn open_beneath(
    canonical_root: &Path,
    relative: &Path,
    write: bool,
) -> std::io::Result<std::fs::File> {
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::{AsRawFd, FromRawFd};
        use std::os::unix::ffi::OsStrExt;
        #[repr(C)]
        struct OpenHow {
            flags: u64,
            mode: u64,
            resolve: u64,
        }
        let directory = std::fs::File::open(canonical_root)?;
        let relative =
            std::ffi::CString::new(relative.as_os_str().as_bytes()).map_err(|_| upload_denied())?;
        let how = OpenHow {
            flags: (libc::O_CLOEXEC
                | libc::O_NOCTTY
                | libc::O_NONBLOCK
                | if write {
                    libc::O_WRONLY | libc::O_CREAT
                } else {
                    libc::O_RDONLY
                }) as u64,
            mode: if write { 0o600 } else { 0 },
            // BENEATH | NO_MAGICLINKS; writes additionally forbid ANY symlink.
            resolve: 0x08 | 0x02 | if write { 0x04 } else { 0 },
        };
        let fd = unsafe {
            libc::syscall(
                libc::SYS_openat2,
                directory.as_raw_fd(),
                relative.as_ptr(),
                &how,
                std::mem::size_of::<OpenHow>(),
            )
        };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let file = unsafe { std::fs::File::from_raw_fd(fd as i32) };
        require_regular(&file)?;
        Ok(file)
    }
    #[cfg(not(target_os = "linux"))]
    {
        // Test-only compatibility: production agent runtime is always Linux VM.
        if super::agent_ns::managed_config().is_some() {
            return Err(upload_denied());
        }
        let mut options = std::fs::OpenOptions::new();
        options.read(!write).write(write).create(write);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY);
        }
        let file = options.open(canonical_root.join(relative))?;
        require_regular(&file)?;
        Ok(file)
    }
}

fn upload_denied() -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::PermissionDenied,
        "upload path is not safely contained",
    )
}

pub(crate) fn read_upload(root: &Path, path: &Path) -> std::io::Result<Vec<u8>> {
    use std::io::Read;
    let mut file = open_upload(root, path, false)?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// [`read_upload`] for an agent: the opened inode must not be protected.
pub(crate) fn read_upload_protected(
    root: &Path,
    path: &Path,
    protected: &super::protected::ProtectedPaths,
) -> std::io::Result<Vec<u8>> {
    use std::io::Read;
    use std::os::unix::fs::MetadataExt as _;
    let mut file = open_upload(root, path, false)?;
    if protected.is_protected_canonical(&std::fs::canonicalize(path)?) {
        return Err(bound_denied("upload path is protected"));
    }
    let meta = file.metadata()?;
    if meta.nlink() > 1 && protected.holds_inode(meta.dev(), meta.ino()) {
        return Err(bound_denied("file is a hard link to a protected path"));
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(bytes)
}

pub(crate) fn write_upload(root: &Path, path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut file = open_upload(root, path, true)?;
    file.set_len(0)?;
    file.write_all(bytes)
}

pub async fn validate_domain(config: &crate::config::BashConfig) -> Result<(), String> {
    let ns = super::agent_ns::require_from_bash_config(config)?;
    #[cfg(target_os = "linux")]
    {
        let expected_pid = ns.pid_namespace_name()?;
        tokio::task::spawn_blocking(move || {
            let _domain = FilesystemDomain::enter(&ns)?;
            let actual = std::fs::read_link("/proc/1/ns/pid").map_err(|e| e.to_string())?;
            if actual != expected_pid {
                return Err("agent procfs exposes the core PID domain".into());
            }
            let mut stat: libc::statfs = unsafe { std::mem::zeroed() };
            if unsafe { libc::statfs(c"/proc".as_ptr(), &mut stat) } != 0
                || stat.f_type != libc::PROC_SUPER_MAGIC
            {
                return Err("agent procfs is not a private proc mount".into());
            }
            Ok(())
        })
        .await
        .map_err(|e| e.to_string())?
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = ns;
        Err("agent files require the managed Linux VM".into())
    }
}

// Raw syscalls deliberately affect only this thread; libc credential wrappers
// can signal all threads and must not be used here.
#[cfg(target_os = "linux")]
struct SupplementaryGroups(Vec<libc::gid_t>);
#[cfg(target_os = "linux")]
impl SupplementaryGroups {
    fn read() -> Result<Vec<libc::gid_t>, String> {
        let count =
            unsafe { libc::syscall(libc::SYS_getgroups, 0, std::ptr::null::<libc::gid_t>()) };
        if count < 0 {
            return Err(std::io::Error::last_os_error().to_string());
        }
        let mut groups = vec![0; count as usize];
        if unsafe { libc::syscall(libc::SYS_getgroups, count, groups.as_mut_ptr()) } != count {
            return Err(std::io::Error::last_os_error().to_string());
        }
        Ok(groups)
    }
    fn clear() -> Result<Self, String> {
        let original = Self::read()?;
        if unsafe { libc::syscall(libc::SYS_setgroups, 0, std::ptr::null::<libc::gid_t>()) } != 0 {
            return Err(std::io::Error::last_os_error().to_string());
        }
        let guard = Self(original);
        if !Self::read()?.is_empty() {
            return Err("supplementary groups were not cleared".into());
        }
        Ok(guard)
    }
}
#[cfg(target_os = "linux")]
impl Drop for SupplementaryGroups {
    fn drop(&mut self) {
        if unsafe { libc::syscall(libc::SYS_setgroups, self.0.len(), self.0.as_ptr()) } != 0
            || Self::read().ok().as_ref() != Some(&self.0)
        {
            std::process::abort();
        }
    }
}
#[cfg(target_os = "linux")]
#[repr(C)]
struct CapHeader {
    version: u32,
    pid: i32,
}
#[cfg(target_os = "linux")]
#[derive(Clone, Copy, Default, PartialEq, Eq)]
#[repr(C)]
struct CapData {
    effective: u32,
    permitted: u32,
    inheritable: u32,
}
#[cfg(target_os = "linux")]
struct EffectiveCapabilities([CapData; 2]);
#[cfg(target_os = "linux")]
impl EffectiveCapabilities {
    fn read() -> Result<[CapData; 2], String> {
        let mut header = CapHeader {
            version: 0x20080522,
            pid: 0,
        };
        let mut data = [CapData::default(); 2];
        if unsafe { libc::syscall(libc::SYS_capget, &mut header, data.as_mut_ptr()) } != 0 {
            return Err(std::io::Error::last_os_error().to_string());
        }
        Ok(data)
    }
    fn write(data: &[CapData; 2]) -> Result<(), String> {
        let header = CapHeader {
            version: 0x20080522,
            pid: 0,
        };
        if unsafe { libc::syscall(libc::SYS_capset, &header, data.as_ptr()) } != 0 {
            return Err(std::io::Error::last_os_error().to_string());
        }
        Ok(())
    }
    fn clear() -> Result<Self, String> {
        let original = Self::read()?;
        let guard = Self(original);
        let mut reduced = original;
        for part in &mut reduced {
            part.effective = 0;
        }
        Self::write(&reduced)?;
        if Self::read()? != reduced {
            return Err("file-operation capabilities were not cleared".into());
        }
        Ok(guard)
    }
}
#[cfg(target_os = "linux")]
impl Drop for EffectiveCapabilities {
    fn drop(&mut self) {
        if Self::write(&self.0).is_err() || Self::read().ok().as_ref() != Some(&self.0) {
            std::process::abort();
        }
    }
}

/// Worker filesystem view under the agent fs identity, without groups or
/// effective capabilities. Fields drop in declaration order: reverse of entry.
#[cfg(target_os = "linux")]
struct ManagedFsDomain {
    _capabilities: EffectiveCapabilities,
    _groups: SupplementaryGroups,
    _identity: FsIdGuard,
    _domain: FilesystemDomain,
}

#[cfg(target_os = "linux")]
impl ManagedFsDomain {
    fn enter(namespace: &super::agent_ns::AgentNs, uid: u32, gid: u32) -> Result<Self, String> {
        let domain = FilesystemDomain::enter(namespace)?;
        let identity = switch_fs_identity(uid, gid)?;
        let groups = SupplementaryGroups::clear()?;
        let capabilities = EffectiveCapabilities::clear()?;
        Ok(Self {
            _capabilities: capabilities,
            _groups: groups,
            _identity: identity,
            _domain: domain,
        })
    }
}

#[cfg(target_os = "linux")]
struct FilesystemDomain {
    root: std::fs::File,
    cwd: std::fs::File,
    mount: std::fs::File,
    changed_mount: bool,
}

#[cfg(target_os = "linux")]
impl FilesystemDomain {
    fn enter(namespace: &super::agent_ns::AgentNs) -> Result<Self, String> {
        Self::enter_checked(namespace, || Ok(()))
    }

    fn enter_checked(
        namespace: &super::agent_ns::AgentNs,
        after_mount: impl FnOnce() -> Result<(), String>,
    ) -> Result<Self, String> {
        let open = |path| {
            std::fs::File::open(path).map_err(|e| format!("cannot pin core filesystem: {e}"))
        };
        let mut guard = Self {
            root: open("/")?,
            cwd: open(".")?,
            mount: open("/proc/thread-self/ns/mnt")?,
            changed_mount: false,
        };
        if unsafe { libc::unshare(libc::CLONE_FS) } != 0 {
            return Err(format!(
                "cannot isolate thread filesystem: {}",
                std::io::Error::last_os_error()
            ));
        }
        if unsafe { libc::setns(namespace.mount_fd()?, libc::CLONE_NEWNS) } != 0 {
            return Err(format!(
                "cannot enter agent filesystem: {}",
                std::io::Error::last_os_error()
            ));
        }
        guard.changed_mount = true;
        after_mount()?;
        if unsafe { libc::fchdir(namespace.root_fd()?) } != 0 {
            return Err(std::io::Error::last_os_error().to_string());
        }
        if unsafe { libc::chroot(c".".as_ptr()) } != 0 {
            return Err(std::io::Error::last_os_error().to_string());
        }
        if unsafe { libc::chdir(c"/".as_ptr()) } != 0 {
            return Err(std::io::Error::last_os_error().to_string());
        }
        Ok(guard)
    }
}

#[cfg(target_os = "linux")]
impl Drop for FilesystemDomain {
    fn drop(&mut self) {
        use std::os::fd::AsRawFd;
        // A failed restore must never return a worker view to a pooled core thread.
        unsafe {
            if self.changed_mount && libc::setns(self.mount.as_raw_fd(), libc::CLONE_NEWNS) != 0 {
                std::process::abort();
            }
            // setns(mnt) itself changes root AND cwd, even before our chroot.
            if self.changed_mount
                && (libc::fchdir(self.root.as_raw_fd()) != 0 || libc::chroot(c".".as_ptr()) != 0)
            {
                std::process::abort();
            }
            if self.changed_mount && libc::fchdir(self.cwd.as_raw_fd()) != 0 {
                std::process::abort();
            }
            // Inspect the calling thread, not /proc/self (the thread-group leader).
            let current_mount = std::fs::File::open("/proc/thread-self/ns/mnt");
            let current_root = std::fs::File::open("/");
            let current_cwd = std::fs::File::open(".");
            let same = |a: &std::fs::File, b: &std::fs::File| {
                use std::os::unix::fs::MetadataExt;
                match (a.metadata(), b.metadata()) {
                    (Ok(a), Ok(b)) => a.dev() == b.dev() && a.ino() == b.ino(),
                    _ => false,
                }
            };
            if !current_mount
                .as_ref()
                .is_ok_and(|file| same(file, &self.mount))
                || !current_root
                    .as_ref()
                    .is_ok_and(|file| same(file, &self.root))
                || !current_cwd.as_ref().is_ok_and(|file| same(file, &self.cwd))
            {
                std::process::abort();
            }
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "mandatory disposable Docker kernel gate explicitly runs this test"]
    async fn managed_file_threads_restore_after_error_and_panic() {
        let config = crate::config::BashConfig {
            user: Some("agent".into()),
            namespace_pid_file: Some(
                std::env::var("SATURN_DOMAIN_TEST_MANIFEST")
                    .expect("real kernel manifest required"),
            ),
            namespace_root: Some("/data/agentroot/merged".into()),
            ..Default::default()
        };
        validate_domain(&config).await.unwrap();
        let ns = super::super::agent_ns::require_from_bash_config(&config).unwrap();
        // Inject the exact early-error interval and inspect restoration on the
        // SAME OS thread, not a subsequently scheduled arbitrary pool task.
        std::thread::spawn(move || {
            let cwd = std::env::current_dir().unwrap();
            let mount = std::fs::read_link("/proc/thread-self/ns/mnt").unwrap();
            let error = FilesystemDomain::enter_checked(&ns, || Err("injected-after-setns".into()));
            assert!(matches!(error, Err(ref error) if error == "injected-after-setns"));
            assert_eq!(std::env::current_dir().unwrap(), cwd);
            assert_eq!(
                std::fs::read_link("/proc/thread-self/ns/mnt").unwrap(),
                mount
            );
            assert!(std::path::Path::new("/app/Caddyfile").exists());
        })
        .join()
        .unwrap();
        crate::executor::managed_probe::run(config.clone()).await;
        let before = std::fs::read("/app/Caddyfile").unwrap();
        let marker = format!("/run/core-file-probe-{}", std::process::id());
        std::fs::write(&marker, b"core-only").unwrap();
        let mut tasks = Vec::new();
        for _ in 0..32 {
            let cfg = config.clone();
            let marker = marker.clone();
            tasks.push(tokio::spawn(async move {
                with_agent_fs_config(&cfg, move || {
                    assert!(SupplementaryGroups::read().unwrap().is_empty());
                    assert!(EffectiveCapabilities::read()
                        .unwrap()
                        .iter()
                        .all(|part| part.effective == 0));
                    assert!(!std::path::Path::new(&marker).exists());
                    assert!(!std::path::Path::new("/data/state").exists());
                    std::fs::read("/missing-probe-file")
                })
                .await
                .unwrap()
                .unwrap_err();
            }));
        }
        while tasks.iter().any(|task| !task.is_finished()) {
            assert_eq!(std::fs::read(&marker).unwrap(), b"core-only");
            tokio::task::yield_now().await;
        }
        for task in tasks {
            task.await.unwrap();
        }
        assert!(with_agent_fs_config(&config, || -> () {
            panic!("restoration probe");
        })
        .await
        .is_err());
        let marker_copy = marker.clone();
        tokio::task::spawn_blocking(move || {
            assert_eq!(std::fs::read(marker_copy).unwrap(), b"core-only");
            assert_eq!(unsafe { libc::setfsuid(u32::MAX) } as u32, unsafe {
                libc::geteuid()
            });
            assert_eq!(unsafe { libc::setfsgid(u32::MAX) } as u32, unsafe {
                libc::getegid()
            });
        })
        .await
        .unwrap();
        assert_eq!(std::fs::read("/app/Caddyfile").unwrap(), before);
        std::fs::remove_file(marker).unwrap();
        println!("SATURN_FILE_THREAD_RESTORE_PROBE=PASS");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn upload_open_pins_regular_inode_and_rejects_replaced_paths() {
        let temporary = tempfile::tempdir().unwrap();
        let root = temporary.path().join("uploads");
        std::fs::create_dir(&root).unwrap();
        let file = root.join("queued.txt");
        let outside = temporary.path().join("private.txt");
        std::fs::write(&outside, b"private sentinel").unwrap();
        write_upload(&root, &file, b"positive attachment").unwrap();
        assert_eq!(read_upload(&root, &file).unwrap(), b"positive attachment");
        std::fs::remove_file(&file).unwrap();
        std::os::unix::fs::symlink(&outside, &file).unwrap();
        assert!(read_upload(&root, &file).is_err());
        assert!(write_upload(&root, &file, b"must not replace private bytes").is_err());
        assert_eq!(std::fs::read(&outside).unwrap(), b"private sentinel");
        let link = root.join("directory");
        std::os::unix::fs::symlink(temporary.path(), &link).unwrap();
        assert!(write_upload(&root, &link.join("private.txt"), b"denied").is_err());
        let fifo = root.join("pipe");
        use std::os::unix::ffi::OsStrExt;
        let fifo_name = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(fifo_name.as_ptr(), 0o600) }, 0);
        assert!(read_upload(&root, &fifo).is_err());
        assert!(read_regular(Path::new("/dev/null")).is_err());
        println!("SATURN_PINNED_UPLOAD_OPEN_PROBE=PASS");
    }

    #[test]
    fn hard_links_into_private_shell_artifacts_are_refused() {
        let artifact = std::sync::Arc::new(tempfile::tempdir().unwrap());
        super::super::shell_sessions::track_artifact_for_test(&artifact);
        let output = artifact.path().join("output");
        std::fs::write(&output, "PRIVATE").unwrap();
        let ws = tempfile::tempdir_in(artifact.path().parent().unwrap()).unwrap();
        let linked = std::fs::canonicalize(ws.path()).unwrap().join("peek");
        std::fs::hard_link(&output, &linked).unwrap();
        let policy = OpenPolicy {
            sandbox: Default::default(),
            protected: Default::default(),
            approved: None,
            retry: None,
        };
        assert!(read_bound(&linked, &policy).is_err());
    }

    #[test]
    fn bound_opens_reject_paths_swapped_after_the_check() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let (ws, state) = (root.join("ws"), root.join("state"));
        std::fs::create_dir_all(ws.join("sub")).unwrap();
        std::fs::create_dir_all(&state).unwrap();
        let secret = state.join("db");
        std::fs::write(&secret, "SECRET").unwrap();
        let policy = OpenPolicy {
            sandbox: Default::default(),
            protected: super::super::protected::ProtectedPaths::from_config(&[state
                .display()
                .to_string()]),
            approved: None,
            retry: None,
        };
        let note = ws.join("note.txt");
        std::fs::write(&note, "ok").unwrap();
        assert_eq!(read_bound(&note, &policy).unwrap(), b"ok");
        let checked = super::super::protected::validate_tool_path(
            &policy.sandbox,
            &policy.protected,
            &note,
            "accessed",
        );
        assert!(checked.is_ok());
        std::fs::remove_file(&note).unwrap();
        std::os::unix::fs::symlink(&secret, &note).unwrap();
        assert_eq!(read_regular(&note).unwrap(), b"SECRET");
        assert!(read_bound(&note, &policy).is_err());
        assert!(read_bound_text(&note, &policy).is_err());
        assert!(read_bound_limited(&note, &policy, 64).is_err());
        assert!(write_bound(&note, &policy, b"x").is_err());
        assert_eq!(std::fs::read(&secret).unwrap(), b"SECRET");
        assert!(open_no_symlinks(&note, READ).is_err());
        assert!(open_walk(&note, READ).is_err());
        std::fs::write(ws.join("sub/db"), "ok").unwrap();
        assert!(open_walk(&ws.join("sub/db"), READ).is_ok());
        std::fs::rename(ws.join("sub"), root.join("moved")).unwrap();
        std::os::unix::fs::symlink(&state, ws.join("sub")).unwrap();
        assert!(read_bound(&ws.join("sub/db"), &policy).is_err());
        assert!(open_no_symlinks(&ws.join("sub/db"), READ).is_err());
        assert!(open_walk(&ws.join("sub/db"), READ).is_err());
        let linked = ws.join("hard");
        std::fs::hard_link(&secret, &linked).unwrap();
        assert!(read_bound(&linked, &policy).is_err());
        assert!(write_bound(&linked, &policy, b"x").is_err());
        assert_eq!(std::fs::read(&secret).unwrap(), b"SECRET");
        let fresh = ws.join("fresh.txt");
        write_bound(&fresh, &policy, b"new").unwrap();
        assert_eq!(read_bound_text(&fresh, &policy).unwrap(), "new");
    }

    #[test]
    fn bound_opens_keep_the_target_auto_mode_approved() {
        use crate::approval::rules;
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let (ws, host) = (root.join("ws"), root.join("host"));
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(&host).unwrap();
        let (key, judged) = (host.join("id_key"), host.join("judged.txt"));
        std::fs::write(&key, "HOST KEY").unwrap();
        std::fs::write(&judged, "judged").unwrap();
        let protected = Default::default();
        let roots = rules::Roots::new([ws.clone()], Some(ws.clone()), &protected);
        let note = ws.join("note.txt");
        std::fs::write(&note, "ok").unwrap();
        let rules = rules::Rules::default();
        let (verdict, within) =
            rules::evaluate_scoped("write_file", &json_args(&note), &rules, &roots);
        assert_eq!(verdict, rules::Verdict::Allow);
        let (verdict, exact) =
            rules::evaluate_scoped("read_file", &json_args(&judged), &rules, &roots);
        assert_eq!(verdict, rules::Verdict::Allow);
        assert_eq!(exact, Some(ApprovedTarget::Exact(judged.clone())));
        let (verdict, judged_write) =
            rules::evaluate_scoped("write_file", &json_args(&judged), &rules, &roots);
        assert!(matches!(verdict, rules::Verdict::Judge(_)));
        assert_eq!(judged_write, Some(ApprovedTarget::Exact(judged.clone())));
        let policy = |approved| OpenPolicy {
            sandbox: Default::default(),
            protected: Default::default(),
            approved,
            retry: None,
        };
        assert_eq!(read_bound(&note, &policy(within.clone())).unwrap(), b"ok");
        assert_eq!(
            read_bound(&judged, &policy(exact.clone())).unwrap(),
            b"judged"
        );
        std::fs::remove_file(&note).unwrap();
        std::os::unix::fs::symlink(&key, &note).unwrap();
        assert_eq!(read_bound(&note, &policy(None)).unwrap(), b"HOST KEY");
        assert!(read_bound(&note, &policy(within.clone())).is_err());
        assert!(write_bound(&note, &policy(within), b"x").is_err());
        std::fs::remove_file(&judged).unwrap();
        std::os::unix::fs::symlink(&key, &judged).unwrap();
        assert!(read_bound(&judged, &policy(exact)).is_err());
        assert_eq!(std::fs::read(&key).unwrap(), b"HOST KEY");
    }

    fn json_args(path: &Path) -> serde_json::Value {
        serde_json::json!({ "path": path })
    }

    #[test]
    fn limited_regular_reads_reject_oversized_metadata_and_bound_growth() {
        use std::io::{Seek, Write};
        let temporary = tempfile::tempdir().unwrap();
        let path = temporary.path().join("bounded.bin");
        std::fs::write(&path, b"abcd").unwrap();
        assert_eq!(read_regular_limited(&path, 4).unwrap(), b"abcd");
        assert_eq!(
            read_regular_limited(&path, 3).unwrap_err().kind(),
            std::io::ErrorKind::InvalidData
        );
        // Small sparse file: rejection is decided on the opened inode metadata,
        // before allocating its payload. This is not an OOM-sized test.
        std::fs::File::create(&path)
            .unwrap()
            .set_len(1024 * 1024)
            .unwrap();
        assert!(read_regular_limited(&path, 16).is_err());
        std::fs::write(&path, b"abcd").unwrap();
        let mut pinned = std::fs::File::open(&path).unwrap();
        assert_eq!(pinned.metadata().unwrap().len(), 4);
        // Deterministic model of growth after the metadata gate, on the SAME
        // handle. Renaming the pathname must not change which inode is read.
        let old = temporary.path().join("pinned.bin");
        std::fs::rename(&path, &old).unwrap();
        std::fs::write(&path, b"replacement").unwrap();
        let mut writer = std::fs::OpenOptions::new().append(true).open(&old).unwrap();
        writer.write_all(b"efgh").unwrap();
        pinned.rewind().unwrap();
        assert!(read_limited_payload(pinned, 4).is_err());
        struct Counted<'a>(&'a mut usize);
        impl std::io::Read for Counted<'_> {
            fn read(&mut self, bytes: &mut [u8]) -> std::io::Result<usize> {
                *self.0 += bytes.len();
                bytes.fill(1);
                Ok(bytes.len())
            }
        }
        let mut consumed = 0;
        assert!(read_limited_payload(Counted(&mut consumed), 4).is_err());
        assert_eq!(
            consumed, 5,
            "even a continuously growing source reads only limit+1"
        );
        #[cfg(unix)]
        assert!(read_regular_limited(Path::new("/dev/null"), 16).is_err());
    }

    #[test]
    fn resolve_ids_parses_current_user() {
        // The invoking user always resolves; uid/gid match libc's view.
        let name = std::process::Command::new("/usr/bin/id")
            .arg("-un")
            .output()
            .ok()
            .and_then(|o| String::from_utf8(o.stdout).ok())
            .map(|s| s.trim().to_string())
            .expect("id -un");
        let (uid, gid) = resolve_agent_ids(&name).expect("resolve current user");
        // SAFETY: getuid/getgid are always-successful, thread-safe reads.
        assert_eq!(uid, unsafe { libc::getuid() });
        assert_eq!(gid, unsafe { libc::getgid() });
    }

    #[test]
    fn resolve_ids_unknown_user_is_none() {
        assert_eq!(resolve_agent_ids("nope_no_such_user_zzz_12345"), None);
    }

    #[tokio::test]
    async fn passthrough_runs_closure_when_user_unset() {
        let out = with_agent_fs(None, || 41 + 1).await.expect("passthrough");
        assert_eq!(out, 42);
    }

    #[tokio::test]
    async fn passthrough_when_non_root_even_with_user() {
        // Under an unprivileged CI uid this exercises the non-root passthrough;
        // as root it would error on an unresolvable user, so guard on euid.
        if is_root() {
            return;
        }
        let out = with_agent_fs(Some("nobody"), || "ran".to_string())
            .await
            .expect("non-root passthrough ignores user");
        assert_eq!(out, "ran");
    }

    // Root-only: proves files created through with_agent_fs are agent-owned.
    // CI runs unprivileged and skips this visibly; boot validation / a root
    // shell exercises it.
    #[tokio::test]
    async fn ownership_switches_to_agent_uid_when_root() {
        if !is_root() {
            eprintln!("SKIP ownership_switches_to_agent_uid_when_root: not root");
            return;
        }
        let Some((uid, gid)) = resolve_agent_ids("nobody") else {
            eprintln!("SKIP ownership_switches_to_agent_uid_when_root: no 'nobody' user");
            return;
        };
        // The target uid must traverse the parent even with a private TMPDIR.
        let dir = tempfile::Builder::new()
            .prefix("saturn-agentfs-")
            .tempdir_in("/tmp")
            .unwrap();
        std::os::unix::fs::chown(dir.path(), Some(uid), Some(gid)).unwrap();
        let path = dir.path().join("owned.txt");
        let p = path.clone();
        with_agent_fs(Some("nobody"), move || {
            std::fs::write(&p, b"hi").unwrap();
        })
        .await
        .expect("write under agent fs identity");

        use std::os::unix::fs::MetadataExt;
        let owner = std::fs::metadata(&path).unwrap().uid();
        assert_eq!(owner, uid, "file should be owned by the agent uid");
    }
}
