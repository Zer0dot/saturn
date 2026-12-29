//! Workspace-directory setup and reaping. Saturn often runs as root in a
//! container (bash `runuser`s down to `agent`), so dirs it creates default to
//! root-owned — the bash tool can't write into them ("permission denied").
//! Call [`ensure_agent_owned_dir`] for any dir the agent user must own; the
//! chown is skipped when `bash_user` is `None`. Removal runs as root over
//! agent-writable data: never follow a symlink, always bound `git`.

use crate::config::WorkspaceConfig;
use rustix::fs::{
    fchmod, fstat, openat, renameat, statat, unlinkat, AtFlags, Dir, FileType, Mode, OFlags, Stat,
    CWD,
};
use sqlx::SqlitePool;
use std::collections::{HashMap, HashSet};
use std::ffi::{CStr, CString, OsStr};
use std::io;
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, LazyLock, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};

/// Coordinates termination cleanup with restore for the same agent id.
/// Weak entries avoid retaining one lock per historical agent forever.
pub async fn lock_agent_workspace(agent_id: &str) -> OwnedMutexGuard<()> {
    static LOCKS: OnceLock<Mutex<HashMap<String, Weak<AsyncMutex<()>>>>> = OnceLock::new();
    let lock = {
        let mut locks = LOCKS
            .get_or_init(|| Mutex::new(Default::default()))
            .lock()
            .unwrap();
        locks.retain(|_, lock| lock.strong_count() > 0);
        let lock = locks
            .get(agent_id)
            .and_then(Weak::upgrade)
            .unwrap_or_else(|| {
                let lock = Arc::new(AsyncMutex::new(()));
                locks.insert(agent_id.to_owned(), Arc::downgrade(&lock));
                lock
            });
        lock
    };
    lock.lock_owned().await
}

/// Deregistration is cosmetic, the removal is not: an agent can wedge `git`
/// forever with a FIFO inside its own `.git`, and this thread can't be cancelled.
const DETACH_TIMEOUT: Duration = Duration::from_secs(5);

/// Runs `cmd` with output discarded, killing it past [`DETACH_TIMEOUT`].
fn run_bounded(cmd: &mut std::process::Command) {
    let Ok(mut child) = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return;
    };
    let deadline = Instant::now() + DETACH_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(_)) | Err(_) => return,
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                tracing::debug!("workspace reap: worktree detach timed out, removing anyway");
                return;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
        }
    }
}

/// Takes the dir away from a still-live agent before its tree is removed.
fn seal_against_swaps(dir: impl AsFd) {
    let _ = std::os::unix::fs::fchown(&dir, Some(0), Some(0));
    let _ = fchmod(dir, Mode::RWXU);
}

/// Deregisters worktrees the agent added directly under its dir (depth 1, the
/// `$WS/<repo>` layout agents are told to use), so the repo they came from
/// doesn't keep entries pointing at a path about to vanish.
fn detach_worktrees(agent_dir: &Path, until: Instant) {
    let Ok(root) = agent_dir.canonicalize() else {
        return;
    };
    let Ok(entries) = std::fs::read_dir(&root) else {
        return;
    };
    for child in entries.flatten() {
        if Instant::now() >= until {
            return;
        }
        // Never follow a symlink: `git worktree remove --force` deletes the
        // resolved target, so a link out of the workspace would let an agent
        // aim this at any directory on the host.
        if !matches!(child.file_type(), Ok(t) if t.is_dir()) {
            continue;
        }
        let path = child.path();
        if !path.join(".git").exists() {
            continue;
        }
        // `-C` resolves the parent repo from the worktree, not Saturn's cwd;
        // safe.directory because Saturn is root and the tree is bash.user's.
        let safe_dir = format!("safe.directory={}", path.display());
        let args: Vec<std::ffi::OsString> = ["-c", &safe_dir, "-C"]
            .into_iter()
            .map(std::ffi::OsString::from)
            .chain([path.as_os_str().into()])
            .chain(["worktree", "remove", "--force"].map(std::ffi::OsString::from))
            .chain([path.as_os_str().into()])
            .collect();
        if let Some(mut command) = worktree_remove_command(args) {
            run_bounded(&mut command);
        }
    }
}

/// Managed: the worker's git with a fixed system PATH. Native: the host
/// user's git, HOME and PATH, as their own shell would resolve them.
fn worktree_remove_command(args: Vec<std::ffi::OsString>) -> Option<std::process::Command> {
    let (mut command, home, path) = if let Some(config) = crate::tools::agent_ns::managed_config() {
        let namespace = crate::tools::agent_ns::require_from_bash_config(config).ok()?;
        let argv = namespace.exec_argv(
            Path::new("/usr/bin/nsenter"),
            Path::new("/usr/bin/env"),
            None,
            &[],
            Path::new("/usr/bin/git"),
            &args,
        );
        let mut command = std::process::Command::new(&argv[0]);
        command.args(&argv[1..]);
        namespace.inherit_std_handles(&mut command);
        let home = namespace
            .home()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| "/data/workspace".into());
        (command, home.into_os_string(), "/usr/bin:/bin".into())
    } else {
        let git =
            crate::tools::native_exec::find_on_path("git").unwrap_or_else(|| "/usr/bin/git".into());
        let mut command = std::process::Command::new(git);
        command.args(args);
        let home = std::env::var_os("HOME").unwrap_or_else(|| "/".into());
        let path = std::env::var_os("PATH").unwrap_or_else(|| "/usr/bin:/bin".into());
        (command, home, path)
    };
    command.env_clear().env("PATH", path).env("HOME", home);
    Some(command)
}

#[cfg(target_os = "linux")]
fn has_nested_mount(dir: &Path, mountinfo: &str) -> bool {
    let Ok(dir) = dir.canonicalize() else {
        return true;
    };
    mountinfo.lines().any(|line| {
        let Some(raw) = line.split_whitespace().nth(4) else {
            return true;
        };
        let decoded = raw
            .replace("\\040", " ")
            .replace("\\011", "\t")
            .replace("\\012", "\n")
            .replace("\\134", "\\");
        Path::new(&decoded).starts_with(&dir)
    })
}

#[cfg(target_os = "linux")]
fn contains_mount(dir: &Path) -> io::Result<bool> {
    let mountinfo = std::fs::read_to_string("/proc/self/mountinfo")?;
    Ok(has_nested_mount(dir, &mountinfo))
}

#[cfg(target_os = "macos")]
fn macos_has_nested_mount(dir: &Path, mountpoints: &[PathBuf]) -> bool {
    mountpoints.iter().any(|mount| mount.starts_with(dir))
}

#[cfg(target_os = "macos")]
fn contains_mount(dir: &Path) -> io::Result<bool> {
    use std::os::unix::ffi::OsStringExt;
    let dir = dir.canonicalize()?;
    // SAFETY: getfsstat writes at most bufsize bytes into the allocated buffer.
    let count = unsafe { libc::getfsstat(std::ptr::null_mut(), 0, libc::MNT_NOWAIT) };
    if count <= 0 {
        return Err(io::Error::last_os_error());
    }
    let capacity = count as usize + 16;
    let Some(bytes) = capacity
        .checked_mul(std::mem::size_of::<libc::statfs>())
        .and_then(|n| i32::try_from(n).ok())
    else {
        return Err(io::Error::other("mount table too large"));
    };
    let mut mounts: Vec<libc::statfs> = Vec::with_capacity(capacity);
    // SAFETY: `mounts` reserves `capacity` statfs slots; only `n` initialized.
    let n = unsafe { libc::getfsstat(mounts.as_mut_ptr(), bytes, libc::MNT_NOWAIT) };
    if n <= 0 || n as usize >= capacity {
        return Err(io::Error::other("mount table unreadable or still growing"));
    }
    unsafe { mounts.set_len(n as usize) };
    let mountpoints: Vec<PathBuf> = mounts
        .iter()
        .map(|mount| {
            let name: Vec<u8> = mount
                .f_mntonname
                .iter()
                .take_while(|&&c| c != 0)
                .map(|&c| c as u8)
                .collect();
            macos_system_alias(&PathBuf::from(std::ffi::OsString::from_vec(name)))
        })
        .collect();
    Ok(macos_has_nested_mount(&dir, &mountpoints))
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn contains_mount(_dir: &Path) -> io::Result<bool> {
    Err(io::ErrorKind::Unsupported.into())
}

/// Runtime-owned container. Only the leaf is agent-owned.
pub fn ensure_agents_container(root: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let dir = root.join("agents");
    std::fs::create_dir_all(&dir)?;
    if !std::fs::symlink_metadata(&dir)?.is_dir() {
        return Err(std::io::Error::other("agents container is not a directory"));
    }
    // SAFETY: geteuid/getegid are thread-safe and infallible.
    let (uid, gid) = unsafe { (libc::geteuid(), libc::getegid()) };
    std::os::unix::fs::chown(&dir, Some(uid), Some(gid))?;
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755))
}

#[cfg(target_os = "macos")]
fn macos_system_alias(path: &Path) -> PathBuf {
    use std::os::unix::fs::MetadataExt;
    for (alias, target) in [
        ("/var", "/private/var"),
        ("/tmp", "/private/tmp"),
        ("/etc", "/private/etc"),
    ] {
        let alias = Path::new(alias);
        let Ok(suffix) = path.strip_prefix(alias) else {
            continue;
        };
        let trusted = std::fs::symlink_metadata(alias)
            .is_ok_and(|m| m.file_type().is_symlink() && m.uid() == 0);
        if trusted && std::fs::canonicalize(alias).ok().as_deref() == Some(Path::new(target)) {
            return Path::new(target).join(suffix);
        }
    }
    path.to_path_buf()
}

/// The entire route from `/` to `agents/` must resist agent-side renames.
pub(crate) fn protected_ancestry(dir: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    // SAFETY: geteuid is thread-safe and infallible.
    let owner = unsafe { libc::geteuid() };
    let absolute = if dir.is_absolute() {
        dir.to_path_buf()
    } else {
        match std::env::current_dir() {
            Ok(cwd) => cwd.join(dir),
            Err(_) => return false,
        }
    };
    #[cfg(target_os = "macos")]
    let absolute = macos_system_alias(&absolute);
    let mut child = absolute.as_path();
    loop {
        let Ok(m) = std::fs::symlink_metadata(child) else {
            return false;
        };
        // Root-owned ancestors are normal for a nonroot standalone runtime.
        if !m.is_dir() || (m.uid() != owner && m.uid() != 0) {
            return false;
        }
        if m.mode() & 0o022 != 0 && m.mode() & 0o1000 == 0 {
            return false;
        }
        let Some(parent) = child.parent() else {
            return true;
        };
        if parent == child {
            return true;
        }
        let Ok(p) = std::fs::symlink_metadata(parent) else {
            return false;
        };
        if !p.is_dir() {
            return false;
        }
        // Sticky ancestry protects a runtime- or root-owned child.
        if p.mode() & 0o022 != 0 && !(p.mode() & 0o1000 != 0 && (m.uid() == owner || m.uid() == 0))
        {
            return false;
        }
        child = parent;
    }
}

/// Creates an agent leaf only while its DB row is live. The per-id lock
/// linearizes this against cleanup and restore.
pub async fn ensure_live_agent_dir(
    pool: &SqlitePool,
    dir: &Path,
    agent_id: &str,
    bash_user: Option<&str>,
) -> std::io::Result<bool> {
    let _guard = lock_agent_workspace(agent_id).await;
    match crate::db::get_agent(pool, agent_id).await {
        Ok(Some(agent)) if agent.status != crate::db::AgentStatus::Terminated => {
            ensure_agent_owned_dir(dir, bash_user)?;
            Ok(true)
        }
        Ok(_) => Ok(false),
        Err(e) => Err(std::io::Error::other(e)),
    }
}

const DIR_FLAGS: OFlags = OFlags::DIRECTORY
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

fn owner(stat: &Stat) -> u32 {
    #[cfg(test)]
    if tests::FOREIGN.with_borrow(|inodes| inodes.contains(&stat.st_ino)) {
        return tests::OTHER_UID;
    }
    stat.st_uid
}

/// Root enters and unlocks any directory; any other runtime only its own.
fn check_owner(stat: &Stat, uid: u32) -> io::Result<()> {
    let owner = owner(stat);
    if uid == 0 || owner == uid {
        return Ok(());
    }
    Err(io::Error::other(format!("owned by uid {owner}")))
}

/// Overlayfs gives files their own `st_dev`, so only directories compare it.
fn check_dir(parent: &OwnedFd, stat: &Stat, uid: u32) -> io::Result<()> {
    if stat.st_dev != fstat(parent)?.st_dev {
        return Err(io::Error::other("mount point"));
    }
    check_owner(stat, uid)
}

/// Lets the owner open a directory whose mode denies it, following no symlink.
fn unlock_dir(parent: &OwnedFd, name: &CStr, uid: u32) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        use std::os::{fd::AsRawFd, unix::fs::PermissionsExt};
        let pin = openat(parent, name, DIR_FLAGS | OFlags::PATH, Mode::empty())?;
        check_dir(parent, &fstat(&pin)?, uid)?;
        // fchmod rejects O_PATH; this link resolves only to the pinned inode.
        let pinned = format!("/proc/self/fd/{}", pin.as_raw_fd());
        std::fs::set_permissions(pinned, std::fs::Permissions::from_mode(0o700))
    }
    #[cfg(not(target_os = "linux"))]
    {
        let no_follow = AtFlags::SYMLINK_NOFOLLOW;
        check_dir(parent, &statat(parent, name, no_follow)?, uid)?;
        Ok(rustix::fs::chmodat(parent, name, Mode::RWXU, no_follow)?)
    }
}

/// Pins a real directory under `parent` and makes it readable and writable.
fn open_dir(parent: &OwnedFd, name: &CStr, uid: u32) -> io::Result<OwnedFd> {
    let open = || openat(parent, name, DIR_FLAGS | OFlags::RDONLY, Mode::empty());
    let dir = match open() {
        Err(rustix::io::Errno::ACCESS) => {
            unlock_dir(parent, name, uid)?;
            open()?
        }
        opened => opened?,
    };
    let stat = fstat(&dir)?;
    check_dir(parent, &stat, uid)?;
    let mode = Mode::from_raw_mode(stat.st_mode);
    if owner(&stat) == uid && !mode.contains(Mode::RWXU) {
        fchmod(&dir, mode | Mode::RWXU)?;
    }
    Ok(dir)
}

struct OpenDir {
    name: CString,
    fd: OwnedFd,
    entries: Vec<CString>,
}

impl OpenDir {
    /// Lists no more after `until`, for the entries may never end.
    fn new(name: CString, fd: OwnedFd, until: Instant) -> io::Result<Self> {
        let mut entries = Vec::new();
        for entry in Dir::read_from(&fd)? {
            let entry = entry?.file_name().to_owned();
            if !matches!(entry.as_bytes(), b"." | b"..") {
                entries.push(entry);
            }
            if Instant::now() >= until {
                break;
            }
        }
        // Popped from the end: a stuck tree reports the same entry every time.
        entries.sort_unstable_by(|a, b| b.cmp(a));
        Ok(Self { name, fd, entries })
    }
}

/// Unlinks one entry of a directory that the runtime may write to, whoever
/// owns it; a directory with entries is returned open, still to be emptied.
fn take_entry(parent: &OwnedFd, name: &CStr, uid: u32) -> io::Result<Option<OwnedFd>> {
    let stat = statat(parent, name, AtFlags::SYMLINK_NOFOLLOW)?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::Directory {
        unlinkat(parent, name, AtFlags::empty())?;
        return Ok(None);
    }
    let is_foreign = check_owner(&stat, uid).is_err();
    if is_foreign && unlinkat(parent, name, AtFlags::REMOVEDIR).is_ok() {
        return Ok(None);
    }
    open_dir(parent, name, uid).map(Some)
}

/// Opens the workspace itself, sealed before listing, with its parent.
fn open_root(dir: &Path, uid: u32, until: Instant) -> io::Result<(OwnedFd, OpenDir)> {
    let (Some(parent), Some(name)) = (dir.parent(), dir.file_name()) else {
        return Err(io::Error::other("not a workspace path"));
    };
    let name = CString::new(name.as_bytes())?;
    let parent = openat(CWD, parent, DIR_FLAGS | OFlags::RDONLY, Mode::empty())?;
    let fd = open_dir(&parent, &name, uid)?;
    seal_against_swaps(&fd);
    Ok((parent, OpenDir::new(name, fd, until)?))
}

/// Bounds one attempt. Millions of entries go in this time, and the next
/// attempt has only what is left of a larger tree.
const REMOVAL_LIMIT: Duration = Duration::from_secs(5 * 60);

const UNFINISHED: &str = "not empty in time: very large or still changing";

/// How many nested directories the walk holds open at once.
const MAX_OPEN: usize = 64;

/// Starts the name of a directory moved up to the root because it lay deeper.
const MOVED: &str = ".saturn-reap-";

/// Moves a directory that lies too deep into the root, which keeps the number
/// of open levels bounded without naming anything by path.
fn move_up(parent: &OwnedFd, name: &CStr, root: &mut OpenDir) -> io::Result<()> {
    let moved = CString::new(format!("{MOVED}{}", uuid::Uuid::new_v4()))?;
    renameat(parent, name, &root.fd, &moved)?;
    root.entries.push(moved);
    Ok(())
}

/// The path of `name` in the innermost of `open`, relative to the outermost.
fn relative<'a>(open: &'a [OpenDir], name: &'a CStr) -> PathBuf {
    let outer = open.iter().skip(1).map(|dir| dir.name.as_c_str());
    let names = outer.chain([name]);
    names.map(|it| OsStr::from_bytes(it.to_bytes())).collect()
}

/// Quotes at most 512 characters of `path`; the origin of what was moved up is
/// not known any more, and its name would differ on every attempt.
fn shown(path: &Path) -> String {
    let mut parts = path.components();
    let first = parts.next().map(|it| it.as_os_str());
    let is_moved = first.is_some_and(|it| it.as_bytes().starts_with(MOVED.as_bytes()));
    let path = match is_moved {
        true => Path::new("…").join(parts.as_path()),
        false => path.to_path_buf(),
    };
    crate::util::truncate(&format!("{path:?}"), 512)
}

/// Removes `dir`, naming every entry relative to a pinned parent so nothing
/// swapped in underneath can redirect it. Passes over entries it cannot remove
/// and returns the first, relative to `dir`, with the reason. Gives up at
/// `until`: a process may add directories faster than they go.
fn remove_tree(dir: &Path, until: Instant) -> Result<(), String> {
    // SAFETY: geteuid is thread-safe and infallible.
    let uid = unsafe { libc::geteuid() };
    let (parent, root) = open_root(dir, uid, until).map_err(|error| format!("\".\": {error}"))?;
    let mut open = vec![root];
    let mut first = None;
    while let Some(current) = open.last_mut() {
        if Instant::now() >= until {
            return Err(UNFINISHED.into());
        }
        let Some(name) = current.entries.pop() else {
            let Some(emptied) = open.pop() else { break };
            let parent = open.last().map_or(&parent, |outer| &outer.fd);
            let removed = unlinkat(parent, &emptied.name, AtFlags::REMOVEDIR);
            if let Err(error) = removed {
                note(&mut first, error.into(), || match open.is_empty() {
                    true => ".".into(),
                    false => relative(&open, &emptied.name),
                });
            }
            continue;
        };
        #[cfg(test)]
        crate::tools::agent_fs::seam::run("reap_entry", &dir.join(relative(&open, &name)));
        if let Err(error) = descend(&mut open, &name, uid, until) {
            note(&mut first, error, || relative(&open, &name));
        }
    }
    first.map_or(Ok(()), Err)
}

/// Removes the entry `name` of the innermost directory, or opens it.
fn descend(open: &mut Vec<OpenDir>, name: &CStr, uid: u32, until: Instant) -> io::Result<()> {
    let is_full = open.len() >= MAX_OPEN;
    let Some((current, outer)) = open.split_last_mut() else {
        return Ok(());
    };
    let Some(fd) = take_entry(&current.fd, name, uid)? else {
        return Ok(());
    };
    match outer.first_mut().filter(|_| is_full) {
        Some(root) => move_up(&current.fd, name, root),
        None => {
            open.push(OpenDir::new(name.to_owned(), fd, until)?);
            Ok(())
        }
    }
}

/// Keeps the first failure; an entry that is gone is none.
fn note(first: &mut Option<String>, error: io::Error, path: impl FnOnce() -> PathBuf) {
    if first.is_none() && error.kind() != io::ErrorKind::NotFound {
        *first = Some(format!("{}: {error}", shown(&path())));
    }
}

/// A workspace whose last removal failed.
struct Stuck {
    reason: String,
    failures: u32,
    retry_at: tokio::time::Instant,
}

static STUCK: LazyLock<Mutex<HashMap<String, Stuck>>> = LazyLock::new(Default::default);

/// One minute, doubling with each consecutive failure up to an hour.
fn retry_delay(failures: u32) -> Duration {
    Duration::from_secs(3600.min(60 << failures.saturating_sub(1).min(6)))
}

/// Schedules the next retry; true when the reason is new and worth a warning.
fn record_failure(agent_id: &str, reason: &str) -> bool {
    let mut stuck = STUCK.lock().unwrap();
    let last = stuck.remove(agent_id);
    let failures = last.as_ref().map_or(0, |last| last.failures) + 1;
    let retry_at = tokio::time::Instant::now() + retry_delay(failures);
    let entry = Stuck {
        reason: reason.to_owned(),
        failures,
        retry_at,
    };
    stuck.insert(agent_id.to_owned(), entry);
    last.is_none_or(|last| last.reason != reason)
}

/// False while a workspace that failed to go waits out its retry delay.
pub(crate) fn removal_due(agent_id: &str) -> bool {
    let stuck = STUCK.lock().unwrap();
    stuck
        .get(agent_id)
        .is_none_or(|last| tokio::time::Instant::now() >= last.retry_at)
}

/// True when nothing is left to remove, which also ends any recorded failure.
pub(crate) fn already_gone(agent_dir: &Path, agent_id: &str) -> bool {
    let gone = matches!(std::fs::symlink_metadata(agent_dir),
        Err(e) if e.kind() == io::ErrorKind::NotFound);
    if gone {
        STUCK.lock().unwrap().remove(agent_id);
    }
    gone
}

/// Removes an agent's workspace dir; true only if it is gone afterwards.
/// Blocking on purpose: callers run it where an async await would be cancelled.
pub fn remove_agent_dir(agent_dir: &Path, agent_id: &str) -> bool {
    let Err(reason) = try_remove_agent_dir(agent_dir, REMOVAL_LIMIT) else {
        STUCK.lock().unwrap().remove(agent_id);
        return true;
    };
    if record_failure(agent_id, &reason) {
        tracing::warn!(agent_id, %reason, "workspace cleanup failed");
    } else {
        tracing::debug!(agent_id, %reason, "workspace cleanup failed again");
    }
    false
}

fn try_remove_agent_dir(agent_dir: &Path, limit: Duration) -> Result<(), String> {
    // symlink_metadata, not is_dir(): a symlinked agent dir would aim the
    // worktree detach at whatever it points to.
    match std::fs::symlink_metadata(agent_dir) {
        Ok(m) if m.is_dir() => {}
        Ok(_) => return Err("not a directory".into()),
        Err(e) => return Err(e.to_string()),
    }
    let parent = agent_dir.parent().unwrap_or(agent_dir);
    if !protected_ancestry(parent) {
        return Err("writable or untrusted ancestor".into());
    }
    // The agent can never turn the agents/ container into an indirection
    // toward unrelated workspace or user data.
    if !matches!(std::fs::symlink_metadata(parent), Ok(m) if m.is_dir()) {
        return Err("agents parent is not a directory".into());
    }
    let actual_dir = agent_dir
        .canonicalize()
        .map_err(|e| format!("cannot resolve target: {e}"))?;
    if contains_mount(&actual_dir).map_err(|e| format!("cannot verify mounts: {e}"))? {
        return Err("mount inside workspace; cleanup requires operator action".into());
    }
    // Repo config and hooks execute only in the worker, before root seals the leaf.
    let start = Instant::now();
    detach_worktrees(&actual_dir, start + limit / 2);
    remove_tree(&actual_dir, start + limit)
}

/// True for the exact id spelling `Uuid::new_v4().to_string()` produces —
/// `parse_str` also accepts braced, urn, uppercase and unhyphenated forms,
/// none of which Saturn ever creates.
fn is_agent_id(name: &str) -> bool {
    uuid::Uuid::parse_str(name)
        .map(|u| u.hyphenated().to_string() == name)
        .unwrap_or(false)
}

fn device_of(path: &Path) -> Option<u64> {
    use std::os::unix::fs::MetadataExt;
    std::fs::symlink_metadata(path).ok().map(|m| m.dev())
}

/// A differing device means a mount the operator placed under `agents/`, never
/// a dir Saturn created there. Unknown on either side is not evidence, so the
/// reap proceeds — the id and directory checks are the real gate.
fn on_same_device(agents_dev: Option<u64>, entry_dev: Option<u64>) -> bool {
    match (agents_dev, entry_dev) {
        (Some(a), Some(b)) => a == b,
        _ => true,
    }
}

/// Deletes `<root>/agents/<uuid>` dirs with no live agent row, returning how
/// many are gone. Entries that aren't agent-id-named dirs on the same
/// filesystem are left alone — those are operator data, never Saturn's.
/// Boot-only: a concurrent dispatch would race the live-id snapshot.
pub fn reap_orphan_agent_dirs(root: &str, live_ids: &HashSet<String>) -> usize {
    let agents_dir = PathBuf::from(root).join("agents");
    let entries = match std::fs::read_dir(&agents_dir) {
        Ok(e) => e,
        Err(e) => {
            tracing::warn!(dir = %agents_dir.display(), error = %e, "workspace reap: read_dir failed");
            return 0;
        }
    };
    let agents_dev = device_of(&agents_dir);

    let mut reaped = 0;
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if live_ids.contains(&name) || !is_agent_id(&name) {
            continue;
        }
        // No-follow: a symlink or plain file is not an agent workspace.
        if !matches!(entry.file_type(), Ok(t) if t.is_dir()) {
            continue;
        }
        let path = entry.path();
        if !on_same_device(agents_dev, device_of(&path)) {
            tracing::warn!(agent_id = %name, "workspace reap: skipping foreign filesystem");
            continue;
        }
        tracing::info!(agent_id = %name, "workspace reap: removing orphaned agent dir");
        if remove_agent_dir(&path, &name) {
            reaped += 1;
        }
    }
    reaped
}

/// Boot-time orphan sweep; no-op unless isolation is on. Also a no-op on an
/// empty `agents` table — a fresh or unmounted database would otherwise
/// present every live workspace as an orphan and delete it.
pub async fn reap_orphans_at_boot(
    pool: &SqlitePool,
    workspace: &WorkspaceConfig,
) -> Result<usize, sqlx::Error> {
    if !workspace.enabled {
        return Ok(0);
    }
    if crate::db::count_agents(pool).await? == 0 {
        tracing::info!("workspace reap: no agent rows, skipping sweep");
        return Ok(0);
    }

    let live: HashSet<String> = crate::db::list_live_agent_ids(pool)
        .await?
        .into_iter()
        .collect();
    let root = workspace.root.clone();
    match tokio::task::spawn_blocking(move || reap_orphan_agent_dirs(&root, &live)).await {
        Ok(n) => Ok(n),
        Err(e) => {
            tracing::warn!(error = %e, "workspace reap: sweep task failed");
            Ok(0)
        }
    }
}

/// Creates directories without following agent-controlled symlinks; ownership
/// changes only the pinned leaf, never recursively traverses agent data.
pub fn ensure_agent_owned_dir(path: &Path, bash_user: Option<&str>) -> std::io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::{AsRawFd, FromRawFd};
        let absolute = if path.is_absolute() {
            path.to_path_buf()
        } else {
            std::env::current_dir()?.join(path)
        };
        let mut directory = std::fs::File::open("/")?;
        for component in absolute.components() {
            let name = match component {
                std::path::Component::Normal(name) => name,
                std::path::Component::RootDir | std::path::Component::CurDir => continue,
                _ => return Err(std::io::Error::other("unsafe directory component")),
            };
            let name = CString::new(name.as_bytes())?;
            let mut fd = unsafe {
                libc::openat(
                    directory.as_raw_fd(),
                    name.as_ptr(),
                    libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                )
            };
            if fd < 0 && std::io::Error::last_os_error().kind() == std::io::ErrorKind::NotFound {
                if unsafe { libc::mkdirat(directory.as_raw_fd(), name.as_ptr(), 0o755) } != 0
                    && std::io::Error::last_os_error().kind() != std::io::ErrorKind::AlreadyExists
                {
                    return Err(std::io::Error::last_os_error());
                }
                fd = unsafe {
                    libc::openat(
                        directory.as_raw_fd(),
                        name.as_ptr(),
                        libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                    )
                };
            }
            if fd < 0 {
                return Err(std::io::Error::last_os_error());
            }
            directory = unsafe { std::fs::File::from_raw_fd(fd) };
        }
        if let Some(user) = bash_user {
            let (uid, gid) = crate::tools::agent_fs::resolve_agent_ids(user)
                .ok_or_else(|| std::io::Error::other("unknown agent identity"))?;
            if unsafe { libc::fchown(directory.as_raw_fd(), uid, gid) } != 0 {
                return Err(std::io::Error::last_os_error());
            }
        }
        Ok(())
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = bash_user;
        std::fs::create_dir_all(path)
    }
}

#[cfg(test)]
mod tests {
    use super::{on_same_device, remove_agent_dir, seal_against_swaps, take_entry};
    use std::cell::RefCell;
    use std::collections::HashSet;
    use std::ffi::CStr;
    use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};
    use std::path::Path;
    use std::time::{Duration, Instant};

    pub(super) const OTHER_UID: u32 = 4_000_000;
    thread_local! {
        /// Inodes that this thread takes for ones of [`OTHER_UID`].
        pub(super) static FOREIGN: RefCell<HashSet<u64>> = RefCell::default();
    }

    fn give_away(path: &Path) {
        let inode = std::fs::symlink_metadata(path).unwrap().ino();
        FOREIGN.with_borrow_mut(|inodes| inodes.insert(inode));
    }

    fn chmod(path: &Path, mode: u32) {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    fn mode(path: &Path) -> u32 {
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    fn uid() -> u32 {
        // SAFETY: geteuid is thread-safe and infallible.
        unsafe { libc::geteuid() }
    }

    fn remove_tree(dir: &Path) -> Result<(), String> {
        super::remove_tree(dir, Instant::now() + super::REMOVAL_LIMIT)
    }

    fn pin(dir: &Path) -> std::os::fd::OwnedFd {
        std::fs::File::open(dir).unwrap().into()
    }

    #[test]
    fn no_directory_step_follows_a_symlink() {
        let tmp = tempfile::TempDir::new().unwrap();
        let outside = tmp.path().join("outside");
        let agent = tmp.path().join("agent");
        std::fs::create_dir(&outside).unwrap();
        std::fs::create_dir(&agent).unwrap();
        symlink(&outside, agent.join("dir")).unwrap();
        for denied in [0o555, 0o000] {
            chmod(&outside, denied);
            let _ = super::unlock_dir(&pin(&agent), c"dir", uid());
            assert!(super::open_dir(&pin(&agent), c"dir", uid()).is_err());
            assert_eq!(mode(&outside), denied);
        }
        chmod(&outside, 0o755);
    }

    #[test]
    fn a_directory_swapped_for_a_symlink_mid_walk_redirects_nothing() {
        let tmp = tempfile::TempDir::new().unwrap();
        let outside = tmp.path().join("outside");
        let agent = tmp.path().join("agent");
        let victim = agent.join("victim");
        std::fs::create_dir_all(victim.join("sub")).unwrap();
        std::fs::create_dir_all(outside.join("sub")).unwrap();
        for dir in [&victim, &outside] {
            std::fs::write(dir.join("sub/file"), "data").unwrap();
            chmod(&dir.join("sub"), 0o555);
        }
        let (from, to, target) = (victim.clone(), agent.join("moved"), outside.clone());
        crate::tools::agent_fs::seam::before("reap_entry", &victim.join("sub"), move || {
            std::fs::rename(&from, to).unwrap();
            symlink(target, from).unwrap();
        });

        let blocked = remove_tree(&agent).unwrap_err();

        assert!(blocked.starts_with("\"victim\": "), "{blocked}");
        assert!(!agent.join("moved/sub").exists(), "the pinned tree went");
        assert_eq!(mode(&outside.join("sub")), 0o555);
        assert_eq!(
            std::fs::read_to_string(outside.join("sub/file")).unwrap(),
            "data"
        );
        remove_tree(&agent).unwrap();
        assert!(!agent.exists());
        assert_eq!(mode(&outside.join("sub")), 0o555);
        chmod(&outside.join("sub"), 0o755);
    }

    #[test]
    fn an_undeletable_entry_is_named_relative_to_the_workspace() {
        if uid() == 0 {
            return;
        }
        let tmp = tempfile::TempDir::new().unwrap();
        let agent = tmp.path().join("agent");
        let nested = agent.join("a/b");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(nested.join("stuck"), "x").unwrap();
        std::fs::write(agent.join("z"), "x").unwrap();
        let dir = nested.clone();
        crate::tools::agent_fs::seam::before("reap_entry", &nested.join("stuck"), move || {
            chmod(&dir, 0o555)
        });

        assert_eq!(
            remove_tree(&agent).unwrap_err(),
            "\"a/b/stuck\": Permission denied (os error 13)"
        );
        assert!(nested.join("stuck").exists());
        assert!(!agent.join("z").exists(), "the rest is still reclaimed");
        remove_tree(&agent).unwrap();
        assert!(!agent.exists(), "a later retry recovers");
    }

    #[test]
    fn only_root_enters_a_directory_of_another_user() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dir = tmp.path().join("dir");
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("file"), "x").unwrap();
        for denied in [0o555, 0o000] {
            chmod(&dir, denied);
            let error = take_entry(&pin(tmp.path()), c"dir", uid() + 1).unwrap_err();
            assert_eq!(error.to_string(), format!("owned by uid {}", uid()));
            assert_eq!(mode(&dir), denied);
        }
        chmod(&dir, 0o755);
        assert!(take_entry(&pin(tmp.path()), c"dir", 0).unwrap().is_some());
        assert!(dir.join("file").exists());
    }

    #[test]
    fn entries_of_another_user_go_unless_that_needs_their_directory() {
        if uid() == 0 {
            return;
        }
        let tmp = tempfile::TempDir::new().unwrap();
        let agent = tmp.path().join("agent");
        let full = agent.join("a/full");
        std::fs::create_dir_all(full.join("sub")).unwrap();
        std::fs::create_dir(agent.join("empty")).unwrap();
        for file in ["a/file", "a/full/file", "z"] {
            std::fs::write(agent.join(file), "x").unwrap();
        }
        chmod(&full, 0o555);
        for foreign in ["a/file", "a/full", "empty"] {
            give_away(&agent.join(foreign));
        }

        let blocked = remove_tree(&agent).unwrap_err();

        assert_eq!(blocked, format!("\"a/full\": owned by uid {OTHER_UID}"));
        assert_eq!(mode(&full), 0o555);
        assert!(full.join("sub").exists() && full.join("file").exists());
        let left = |dir: &Path| std::fs::read_dir(dir).unwrap().count();
        assert_eq!((left(&agent), left(&agent.join("a"))), (1, 1));
        assert_eq!(remove_tree(&agent).unwrap_err(), blocked);
        FOREIGN.with_borrow_mut(HashSet::clear);
        remove_tree(&agent).unwrap();
        assert!(!agent.exists());
    }

    /// Makes `levels` nested directories below `dir`; returns the innermost.
    fn nest(dir: &Path, name: &CStr, levels: usize) -> std::os::fd::OwnedFd {
        use rustix::fs::{mkdirat, openat, Mode};
        let mut inner = pin(dir);
        for _ in 0..levels {
            mkdirat(&inner, name, Mode::RWXU).unwrap();
            inner = openat(&inner, name, super::DIR_FLAGS, Mode::empty()).unwrap();
        }
        inner
    }

    /// Reruns itself where few descriptors and little memory are to be had.
    #[test]
    fn a_very_deep_or_wide_tree_is_removed_within_bounds() {
        use std::os::unix::process::CommandExt;
        const TREE: &str = "SATURN_TEST_DEEP_TREE";
        if let Some(tree) = std::env::var_os(TREE) {
            return remove_tree(tree.as_ref()).unwrap();
        }
        let tmp = tempfile::TempDir::new().unwrap();
        let agent = tmp.path().join("agent");
        std::fs::create_dir_all(agent.join("wide")).unwrap();
        let name = std::ffi::CString::new("d".repeat(250)).unwrap();
        nest(&agent, &name, 6_000);
        for n in 0..5_000 {
            std::fs::write(agent.join(format!("wide/{n}")), "").unwrap();
        }
        let mut again = std::process::Command::new(std::env::current_exe().unwrap());
        let this = "workspace::tests::a_very_deep_or_wide_tree_is_removed_within_bounds";
        again.args([this, "--exact"]).env(TREE, &agent);
        let limit = |what, max| {
            let limit = libc::rlimit {
                rlim_cur: max,
                rlim_max: max,
            };
            // SAFETY: setrlimit only reads the struct and is signal-safe.
            match unsafe { libc::setrlimit(what, &limit) } {
                0 => Ok(()),
                _ => Err(std::io::Error::last_os_error()),
            }
        };
        // SAFETY: the hook makes only setrlimit calls.
        unsafe {
            again.pre_exec(move || {
                #[cfg(target_os = "linux")]
                limit(libc::RLIMIT_AS, 1 << 30)?;
                limit(libc::RLIMIT_NOFILE, 128)
            });
        }
        let ran = again.output().unwrap();
        assert!(ran.status.success(), "{ran:?}");
        assert!(!agent.exists());
    }

    /// The process nests directories faster than the walk removes them.
    #[test]
    fn a_workspace_that_a_process_keeps_filling_is_given_up_in_time() {
        use rustix::fs::{mkdirat, openat, Mode};
        let tmp = tempfile::TempDir::new().unwrap();
        let agent = tmp.path().join("agent");
        std::fs::create_dir(&agent).unwrap();
        let mut inner = nest(&agent, c"d", 5_000);
        let (stop, stopped) = std::sync::mpsc::channel::<()>();
        let racer = std::thread::spawn(move || {
            let end = Instant::now() + Duration::from_secs(5);
            while Instant::now() < end && stopped.try_recv().is_err() {
                if mkdirat(&inner, c"d", Mode::RWXU).is_err() {
                    return;
                }
                inner = openat(&inner, c"d", super::DIR_FLAGS, Mode::empty()).unwrap();
            }
        });

        let start = Instant::now();
        let limit = Duration::from_millis(200);
        let given_up = super::remove_tree(&agent, start + limit);
        let took = start.elapsed();
        let _ = stop.send(());
        racer.join().unwrap();
        // First, for the drop of `tmp` overflows the stack on a tree this deep.
        remove_tree(&agent).unwrap();
        assert!(!agent.exists());

        assert_eq!(given_up.unwrap_err(), super::UNFINISHED);
        assert!(took >= limit && took < Duration::from_secs(4), "{took:?}");
    }

    /// Each of these keeps `git` waiting until it is killed.
    #[test]
    fn wedged_worktrees_leave_time_for_the_removal() {
        let tmp = tempfile::TempDir::new().unwrap();
        let agent = tmp.path().join("agent");
        for n in 0..5 {
            let git = agent.join(format!("{n}/.git"));
            for dir in ["objects", "refs"] {
                std::fs::create_dir_all(git.join(dir)).unwrap();
            }
            std::fs::write(git.join("HEAD"), "ref: refs/heads/main\n").unwrap();
            let fifo = std::process::Command::new("mkfifo")
                .arg(git.join("config"))
                .status();
            assert!(fifo.unwrap().success());
        }
        let start = Instant::now();
        super::try_remove_agent_dir(&agent, Duration::from_secs(8)).unwrap();
        assert!(start.elapsed() < Duration::from_secs(12));
        assert!(!agent.exists());
    }

    #[test]
    fn a_stuck_entry_too_deep_to_place_reads_the_same_on_every_attempt() {
        if uid() == 0 {
            return;
        }
        let tmp = tempfile::TempDir::new().unwrap();
        let agent = tmp.path().join("agent");
        std::fs::create_dir(&agent).unwrap();
        let inner = nest(&agent, c"d", super::MAX_OPEN + 2);
        rustix::fs::mkdirat(&inner, c"stuck", rustix::fs::Mode::RWXU).unwrap();
        let stuck = rustix::fs::openat(
            &inner,
            c"stuck",
            super::DIR_FLAGS,
            rustix::fs::Mode::empty(),
        );
        let stuck = stuck.unwrap();
        rustix::fs::mkdirat(&stuck, c"entry", rustix::fs::Mode::RWXU).unwrap();
        let inode = rustix::fs::fstat(&stuck).unwrap().st_ino;
        FOREIGN.with_borrow_mut(|inodes| inodes.insert(inode));
        let expected = format!("\"…/d/d/stuck\": owned by uid {OTHER_UID}");
        for _again in 0..2 {
            assert_eq!(remove_tree(&agent).unwrap_err(), expected);
        }
        FOREIGN.with_borrow_mut(HashSet::clear);
        remove_tree(&agent).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_walk_stops_at_a_mount_point() {
        let error = take_entry(&pin("/".as_ref()), c"proc", uid());
        assert_eq!(error.err().unwrap().to_string(), "mount point");
    }

    #[test]
    fn retries_back_off_to_an_hour_and_only_a_new_reason_warns() {
        let minutes = [1, 2, 3, 4, 5, 6, 7, 99].map(|n| super::retry_delay(n).as_secs() / 60);
        assert_eq!(minutes, [1, 2, 4, 8, 16, 32, 60, 60]);

        let id = uuid::Uuid::new_v4().to_string();
        let warned = ["a", "a", "b", "b"].map(|reason| super::record_failure(&id, reason));
        assert_eq!(warned, [true, false, true, false]);
        assert!(!super::removal_due(&id));
    }

    /// No other test here may fail a removal: a thread without a subscriber
    /// could register these log calls first and mute them.
    #[test]
    fn a_repeated_failure_warns_once_until_the_workspace_is_gone() {
        let tmp = tempfile::TempDir::new().unwrap();
        let log = tmp.path().join("log");
        let file = std::fs::File::create(&log).unwrap();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(file)
            .with_max_level(tracing::Level::DEBUG)
            .with_ansi(false)
            .finish();
        let _guard = tracing::subscriber::set_default(subscriber);
        let id = uuid::Uuid::new_v4().to_string();
        let dir = tmp.path().join(&id);
        let fail_twice = || {
            symlink(tmp.path(), &dir).unwrap();
            assert!(!remove_agent_dir(&dir, &id) && !remove_agent_dir(&dir, &id));
            assert!(!super::removal_due(&id));
            std::fs::remove_file(&dir).unwrap();
        };

        fail_twice();
        std::fs::create_dir(&dir).unwrap();
        assert!(remove_agent_dir(&dir, &id));
        fail_twice();
        assert!(super::already_gone(&dir, &id));
        assert!(super::removal_due(&id));
        fail_twice();

        // One that holds a full directory of another user waits, too.
        if uid() != 0 {
            let theirs = uuid::Uuid::new_v4().to_string();
            let dir = tmp.path().join(&theirs);
            std::fs::create_dir_all(dir.join("full/entry")).unwrap();
            give_away(&dir.join("full"));
            assert!(!remove_agent_dir(&dir, &theirs) && !super::removal_due(&theirs));
            FOREIGN.with_borrow_mut(HashSet::clear);
            assert!(remove_agent_dir(&dir, &theirs) && super::removal_due(&theirs));
        }

        let log = std::fs::read_to_string(log).unwrap();
        let levels: Vec<_> = log
            .lines()
            .filter(|line| line.contains(&id) && line.contains("not a directory"))
            .map(|line| line.split_whitespace().nth(1).unwrap())
            .collect();
        assert_eq!(levels, ["WARN", "DEBUG"].repeat(3));
    }

    #[test]
    fn native_worktree_cleanup_uses_the_host_git_home_and_path() {
        let command = super::worktree_remove_command(vec!["status".into()]).unwrap();
        assert_eq!(
            std::path::Path::new(command.get_program()),
            crate::tools::native_exec::find_on_path("git").unwrap_or_else(|| "/usr/bin/git".into())
        );
        let env: std::collections::HashMap<_, _> = command
            .get_envs()
            .map(|(key, value)| (key.to_owned(), value.map(|v| v.to_owned())))
            .collect();
        assert_eq!(
            env.get(std::ffi::OsStr::new("HOME")).cloned().flatten(),
            std::env::var_os("HOME")
        );
        assert_eq!(
            env.get(std::ffi::OsStr::new("PATH")).cloned().flatten(),
            std::env::var_os("PATH")
        );
        assert_eq!(env.len(), 2);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn agent_directory_setup_rejects_symlinked_leaf_and_parent() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target");
        std::fs::create_dir(&target).unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(super::ensure_agent_owned_dir(&link, None).is_err());
        assert!(super::ensure_agent_owned_dir(&link.join("child"), None).is_err());
        assert!(!target.join("child").exists());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn agent_directory_setup_does_not_recursively_chown_contents() {
        if unsafe { libc::geteuid() } != 0 {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let leaf = dir.path().join("agent");
        std::fs::create_dir(&leaf).unwrap();
        let child = leaf.join("keep-root-owned");
        std::fs::write(&child, b"protected").unwrap();
        let Some((uid, _)) = crate::tools::agent_fs::resolve_agent_ids("nobody") else {
            return;
        };
        super::ensure_agent_owned_dir(&leaf, Some("nobody")).unwrap();
        assert_eq!(std::fs::metadata(&leaf).unwrap().uid(), uid);
        assert_eq!(std::fs::metadata(child).unwrap().uid(), 0);
    }

    #[test]
    fn foreign_device_blocks_the_reap_but_unknowns_do_not() {
        assert!(on_same_device(Some(7), Some(7)));
        assert!(!on_same_device(Some(7), Some(8)));
        assert!(on_same_device(None, Some(8)));
        assert!(on_same_device(Some(7), None));
    }

    #[test]
    fn agents_container_is_runtime_owned_and_not_agent_writable() {
        let tmp = tempfile::TempDir::new().unwrap();
        let agents = tmp.path().join("agents");
        std::fs::create_dir_all(&agents).unwrap();
        std::fs::set_permissions(&agents, std::fs::Permissions::from_mode(0o777)).unwrap();
        super::ensure_agents_container(tmp.path()).unwrap();
        assert_eq!(std::fs::metadata(&agents).unwrap().mode() & 0o777, 0o755);
        // SAFETY: geteuid is thread-safe and infallible.
        assert_eq!(std::fs::metadata(&agents).unwrap().uid(), unsafe {
            libc::geteuid()
        });
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn mountinfo_blocks_nested_and_bind_mounts() {
        use super::has_nested_mount;
        let tmp = tempfile::TempDir::new().unwrap();
        let dir = tmp.path().join("agents/id");
        std::fs::create_dir_all(&dir).unwrap();
        let info = format!(
            "1 2 0:1 / {} rw - ext4 /dev/sda rw\n",
            dir.join("private").display()
        );
        assert!(has_nested_mount(&dir, &info));
        assert!(!has_nested_mount(
            &dir,
            "1 2 0:1 / /unrelated rw - ext4 /dev/sda rw"
        ));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_mountpoints_match_only_the_workspace_subtree() {
        use super::macos_has_nested_mount;
        use std::path::PathBuf;
        let dir = PathBuf::from("/private/var/tmp/agents/id");
        assert!(macos_has_nested_mount(
            &dir,
            &[dir.join("mounted"), PathBuf::from("/Volumes/unrelated")]
        ));
        assert!(macos_has_nested_mount(&dir, std::slice::from_ref(&dir)));
        assert!(!macos_has_nested_mount(
            &dir,
            &[PathBuf::from("/private/var/tmp/agents/id-other")]
        ));
    }

    #[test]
    fn sealing_drops_every_non_owner_permission() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dir = tmp.path().join("agent");
        std::fs::create_dir(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o777)).unwrap();

        seal_against_swaps(std::fs::File::open(&dir).unwrap());

        let mode = std::fs::metadata(&dir).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700, "group/other must lose all access");
    }
}
