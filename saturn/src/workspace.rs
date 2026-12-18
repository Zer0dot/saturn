//! Workspace-directory setup and reaping. Saturn often runs as root in a
//! container (bash `runuser`s down to `agent`), so dirs it creates default to
//! root-owned — the bash tool can't write into them ("permission denied").
//! Call [`ensure_agent_owned_dir`] for any dir the agent user must own; the
//! chown is skipped when `bash_user` is `None`. Removal runs as root over
//! agent-writable data: never follow a symlink, always bound `git`.

use crate::config::WorkspaceConfig;
use sqlx::SqlitePool;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};

/// Coordinates termination cleanup with restore for the same agent id.
/// Weak entries avoid retaining one lock per historical agent forever.
pub async fn lock_agent_workspace(agent_id: &str) -> OwnedMutexGuard<()> {
    static LOCKS: OnceLock<Mutex<std::collections::HashMap<String, Weak<AsyncMutex<()>>>>> =
        OnceLock::new();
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
                tracing::warn!("workspace reap: worktree detach timed out, removing anyway");
                return;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
        }
    }
}

/// Takes the dir away from a still-live agent, so it can't swap a child for a
/// symlink between the file-type check below and git's own path resolution.
#[cfg(unix)]
fn seal_against_swaps(dir: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::os::unix::fs::chown(dir, Some(0), Some(0));
    let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
}

#[cfg(not(unix))]
fn seal_against_swaps(_dir: &Path) {}

/// Deregisters worktrees the agent added directly under its dir (depth 1, the
/// `$WS/<repo>` layout agents are told to use), so the repo they came from
/// doesn't keep entries pointing at a path about to vanish.
fn detach_worktrees(agent_dir: &Path) {
    let Ok(root) = agent_dir.canonicalize() else {
        return;
    };
    let Ok(entries) = std::fs::read_dir(&root) else {
        return;
    };
    for child in entries.flatten() {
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
fn mount_safe(dir: &Path) -> bool {
    match std::fs::read_to_string("/proc/self/mountinfo") {
        Ok(info) => !has_nested_mount(dir, &info),
        Err(e) => {
            tracing::warn!(error = %e, "workspace reap: cannot verify mounts");
            false
        }
    }
}

#[cfg(target_os = "macos")]
fn macos_has_nested_mount(dir: &Path, mountpoints: &[PathBuf]) -> bool {
    mountpoints.iter().any(|mount| mount.starts_with(dir))
}

#[cfg(target_os = "macos")]
fn mount_safe(dir: &Path) -> bool {
    use std::os::unix::ffi::OsStringExt;
    let Ok(dir) = dir.canonicalize() else {
        return false;
    };
    // SAFETY: getfsstat writes at most bufsize bytes into the allocated buffer.
    let count = unsafe { libc::getfsstat(std::ptr::null_mut(), 0, libc::MNT_NOWAIT) };
    if count <= 0 {
        return false;
    }
    let capacity = count as usize + 16;
    let Some(bytes) = capacity
        .checked_mul(std::mem::size_of::<libc::statfs>())
        .and_then(|n| i32::try_from(n).ok())
    else {
        return false;
    };
    let mut mounts: Vec<libc::statfs> = Vec::with_capacity(capacity);
    // SAFETY: `mounts` reserves `capacity` statfs slots; only `n` initialized.
    let n = unsafe { libc::getfsstat(mounts.as_mut_ptr(), bytes, libc::MNT_NOWAIT) };
    if n <= 0 || n as usize >= capacity {
        return false;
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
    !macos_has_nested_mount(&dir, &mountpoints)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn mount_safe(_dir: &Path) -> bool {
    false
}

/// Runtime-owned container. Only the leaf is agent-owned.
pub fn ensure_agents_container(root: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    let dir = root.join("agents");
    std::fs::create_dir_all(&dir)?;
    if !std::fs::symlink_metadata(&dir)?.is_dir() {
        return Err(std::io::Error::other("agents container is not a directory"));
    }
    #[cfg(unix)]
    {
        // SAFETY: geteuid/getegid are thread-safe and infallible.
        let (uid, gid) = unsafe { (libc::geteuid(), libc::getegid()) };
        std::os::unix::fs::chown(&dir, Some(uid), Some(gid))?;
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755))?;
    }
    Ok(())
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
#[cfg(unix)]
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

#[cfg(not(unix))]
fn protected_ancestry(_dir: &Path) -> bool {
    true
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

/// Removes an agent's workspace dir; true only if it is gone afterwards.
/// Blocking on purpose: callers run it where an async await would be cancelled.
pub fn remove_agent_dir(agent_dir: &Path, agent_id: &str) -> bool {
    // symlink_metadata, not is_dir(): a symlinked agent dir would aim the
    // worktree detach at whatever it points to.
    if !matches!(std::fs::symlink_metadata(agent_dir), Ok(m) if m.is_dir()) {
        return false;
    }
    if !protected_ancestry(agent_dir.parent().unwrap_or(agent_dir)) {
        tracing::warn!(
            agent_id,
            "workspace reap: writable or untrusted ancestor; retry required"
        );
        return false;
    }
    // The agent can never turn the agents/ container into an indirection
    // toward unrelated workspace or user data.
    if !matches!(agent_dir.parent().and_then(|p| std::fs::symlink_metadata(p).ok()), Some(m) if m.is_dir())
    {
        tracing::warn!(agent_id, "workspace reap: agents parent is not a directory");
        return false;
    }
    let actual_dir = match agent_dir.canonicalize() {
        Ok(dir) => dir,
        Err(e) => {
            tracing::warn!(agent_id, error = %e, "workspace reap: cannot resolve target");
            return false;
        }
    };
    if !mount_safe(&actual_dir) {
        tracing::warn!(
            agent_id,
            "workspace reap: mount inside workspace; cleanup requires operator action"
        );
        return false;
    }
    // Repo config and hooks execute only in the worker, before root seals the leaf.
    detach_worktrees(&actual_dir);
    seal_against_swaps(&actual_dir);
    match std::fs::remove_dir_all(&actual_dir) {
        Ok(()) => true,
        Err(e) => {
            tracing::warn!("Failed to clean up workspace for {}: {}", agent_id, e);
            false
        }
    }
}

/// True for the exact id spelling `Uuid::new_v4().to_string()` produces —
/// `parse_str` also accepts braced, urn, uppercase and unhyphenated forms,
/// none of which Saturn ever creates.
fn is_agent_id(name: &str) -> bool {
    uuid::Uuid::parse_str(name)
        .map(|u| u.hyphenated().to_string() == name)
        .unwrap_or(false)
}

#[cfg(unix)]
fn device_of(path: &Path) -> Option<u64> {
    use std::os::unix::fs::MetadataExt;
    std::fs::symlink_metadata(path).ok().map(|m| m.dev())
}

#[cfg(not(unix))]
fn device_of(_path: &Path) -> Option<u64> {
    None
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
            use std::os::unix::ffi::OsStrExt;
            let name = std::ffi::CString::new(name.as_bytes())?;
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
    use super::{on_same_device, seal_against_swaps};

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
        use std::os::unix::fs::MetadataExt;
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

    #[cfg(unix)]
    #[test]
    fn agents_container_is_runtime_owned_and_not_agent_writable() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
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

    #[cfg(unix)]
    #[test]
    fn sealing_drops_every_non_owner_permission() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::TempDir::new().unwrap();
        let dir = tmp.path().join("agent");
        std::fs::create_dir(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o777)).unwrap();

        seal_against_swaps(&dir);

        let mode = std::fs::metadata(&dir).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700, "group/other must lose all access");
    }
}
