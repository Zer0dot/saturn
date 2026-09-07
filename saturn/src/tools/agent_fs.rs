//! Run file-tool I/O under the configured agent user's filesystem identity.
//!
//! The file tools (read/write/edit) do their I/O in-process as the Saturn
//! process, which in a container is root (uid 0). An idmapped bind mount that
//! maps only the agent uid (e.g. 1001) has no mapping for root, so an
//! in-process write fails at the filesystem layer while the bash tool — which
//! `runuser`s down to that uid — succeeds. This helper switches the per-thread
//! fsuid/fsgid to the agent user for the duration of one std::fs closure, then
//! restores them (blocking threads are pooled, so restore is mandatory).

#[cfg(target_os = "linux")]
use std::collections::HashMap;
#[cfg(target_os = "linux")]
use std::sync::{OnceLock, RwLock};

/// Cache of resolved `(uid, gid)` (or `None` when unresolvable) per user name.
#[cfg(target_os = "linux")]
type IdCache = RwLock<HashMap<String, Option<(u32, u32)>>>;

#[cfg(target_os = "linux")]
fn id_cache() -> &'static IdCache {
    static CACHE: OnceLock<IdCache> = OnceLock::new();
    CACHE.get_or_init(|| RwLock::new(HashMap::new()))
}

/// Whether this process runs as root (euid 0); computed once.
#[cfg(target_os = "linux")]
fn is_root() -> bool {
    static IS_ROOT: OnceLock<bool> = OnceLock::new();
    // SAFETY: geteuid is always-successful and thread-safe.
    *IS_ROOT.get_or_init(|| unsafe { libc::geteuid() } == 0)
}

/// Resolve `user` to `(uid, gid)` via `id -u` / `id -g`, memoized per name.
/// Mirrors workspace.rs's shell-out chown (no nss crate). `None` on failure.
#[cfg(target_os = "linux")]
fn resolve_agent_ids(user: &str) -> Option<(u32, u32)> {
    if let Some(cached) = id_cache().read().ok().and_then(|m| m.get(user).copied()) {
        return cached;
    }
    let resolved = resolve_agent_ids_uncached(user);
    if let Ok(mut m) = id_cache().write() {
        m.insert(user.to_string(), resolved);
    }
    resolved
}

#[cfg(target_os = "linux")]
fn resolve_agent_ids_uncached(user: &str) -> Option<(u32, u32)> {
    let run = |flag: &str| -> Option<u32> {
        let out = std::process::Command::new("id")
            .arg(flag)
            .arg(user)
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        String::from_utf8(out.stdout)
            .ok()?
            .trim()
            .parse::<u32>()
            .ok()
    };
    Some((run("-u")?, run("-g")?))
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
            libc::setfsgid(self.prev_gid);
            libc::setfsuid(self.prev_uid);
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
        if cur_uid != uid {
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
pub async fn with_agent_fs<T, F>(user: Option<&str>, f: F) -> Result<T, String>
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

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn resolve_ids_parses_current_user() {
        // The invoking user always resolves; uid/gid match libc's view.
        let name = std::process::Command::new("id")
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
