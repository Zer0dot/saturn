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
use std::time::{Duration, Instant};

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
        run_bounded(
            std::process::Command::new("git")
                .args(["-c", &safe_dir, "-C"])
                .arg(&path)
                .args(["worktree", "remove", "--force"])
                .arg(&path),
        );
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
    seal_against_swaps(agent_dir);
    detach_worktrees(agent_dir);
    match std::fs::remove_dir_all(agent_dir) {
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

/// Creates `path` (idempotent); chown -R to `bash_user` via shell, no UID-lookup crate.
pub fn ensure_agent_owned_dir(path: &Path, bash_user: Option<&str>) -> std::io::Result<()> {
    std::fs::create_dir_all(path)?;

    if let Some(user) = bash_user {
        let spec = format!("{}:{}", user, user);
        let status = std::process::Command::new("chown")
            .arg("-R")
            .arg(&spec)
            .arg(path)
            .status()?;
        if !status.success() {
            tracing::warn!(
                path = %path.display(),
                user = user,
                "chown for agent workspace dir failed (exit {:?}); git/npm may hit permission errors",
                status.code()
            );
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{on_same_device, seal_against_swaps};

    #[test]
    fn foreign_device_blocks_the_reap_but_unknowns_do_not() {
        assert!(on_same_device(Some(7), Some(7)));
        assert!(!on_same_device(Some(7), Some(8)));
        assert!(on_same_device(None, Some(8)));
        assert!(on_same_device(Some(7), None));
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
