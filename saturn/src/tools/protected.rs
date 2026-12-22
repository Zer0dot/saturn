//! Protected paths: the deny-list for agent file tools and bash working_dir,
//! enforced even with the process sandbox disabled. Both sides canonicalize
//! so symlink/`..` traversal can't bypass it. Bash itself relies on the
//! `[tools.bash] user` perms. SandboxPolicy is the OS-level layer; neither
//! layer trusts the other.

use crate::tools::sandbox::safe_canonicalize;
use crate::tools::sandbox::SandboxPolicy;
use std::path::{Path, PathBuf};

/// Roots denied to file tools unconditionally — `/proc/self/environ` leaks
/// SATURN_* secrets outside Landlock (`/sys`/`/dev` likewise); legit access
/// is via sandboxed bash (drops to `bash.user`).
const BUILTIN_DENY: &[&str] = &["/proc", "/sys", "/dev"];

/// True if `canonical` is under a `BUILTIN_DENY` root (component-prefix
/// match); caller MUST canonicalize first or symlinks bypass this.
pub(crate) fn is_builtin_denied(canonical: &Path) -> bool {
    BUILTIN_DENY.iter().any(|root| canonical.starts_with(root))
        || super::shell_sessions::private_artifact(canonical)
}

#[derive(Debug, Clone, Default)]
pub struct ProtectedPaths {
    /// Canonicalized absolute paths that are off-limits.
    paths: Vec<PathBuf>,
}

impl ProtectedPaths {
    /// Build from path strings; `safe_canonicalize` falls back to
    /// parent+filename for not-yet-existing paths (e.g. SQLite WAL/SHM);
    /// failures are logged and skipped.
    pub fn from_config(paths: &[String]) -> Self {
        let mut canonical = Vec::with_capacity(paths.len());
        for p in paths {
            match safe_canonicalize(Path::new(p)) {
                Ok(c) => canonical.push(c),
                Err(e) => {
                    tracing::warn!(
                        "protected_paths: could not canonicalize '{}': {} (skipping)",
                        p,
                        e
                    );
                }
            }
        }
        Self { paths: canonical }
    }

    pub fn is_empty(&self) -> bool {
        self.paths.is_empty()
    }

    pub fn paths(&self) -> &[PathBuf] {
        &self.paths
    }

    /// True if `path` is denied by `BUILTIN_DENY` or a configured root;
    /// canonicalizes first so symlink/`..` traversal can't bypass the match.
    pub fn is_protected(&self, path: &Path) -> bool {
        match safe_canonicalize(path) {
            Ok(p) => self.is_protected_canonical(&p),
            // Un-canonicalizable (no existing ancestor, `..` escape) → deny.
            Err(_) => true,
        }
    }

    /// Deny check for an already-canonicalized path.
    pub(crate) fn is_protected_canonical(&self, canonical: &Path) -> bool {
        if is_builtin_denied(canonical) {
            return true;
        }
        self.paths.iter().any(|root| canonical.starts_with(root))
    }

    /// Whether inode `(dev, ino)` lives under a configured root, so a hard
    /// link elsewhere still reaches it; a root too large to scan counts.
    /// Only roots on `dev` are scanned: a hard link never crosses devices.
    pub(crate) fn holds_inode(&self, dev: u64, ino: u64) -> bool {
        use std::os::unix::fs::MetadataExt as _;
        const SCAN_ENTRIES: usize = 20_000;
        let mut seen = 0usize;
        let mut stack: Vec<PathBuf> = self.paths.clone();
        stack.extend(super::shell_sessions::private_artifact_roots());
        stack.retain(|root| std::fs::symlink_metadata(root).is_ok_and(|m| m.dev() == dev));
        while let Some(path) = stack.pop() {
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.dev() == dev && meta.ino() == ino {
                return true;
            }
            if !meta.is_dir() {
                continue;
            }
            let Ok(entries) = std::fs::read_dir(&path) else {
                return true;
            };
            for entry in entries.flatten() {
                seen += 1;
                if seen > SCAN_ENTRIES {
                    return true;
                }
                stack.push(entry.path());
            }
        }
        false
    }
}

/// Runs both layers (sandbox + protected_paths) on a tool path; `verb` names
/// the caller in the error. Returns no canonicalized path — `path` is the
/// stable file_reads DB key.
pub(crate) fn validate_tool_path(
    sandbox: &SandboxPolicy,
    protected: &ProtectedPaths,
    path: &Path,
    verb: &str,
) -> Result<(), String> {
    sandbox
        .validate_path(path)
        .map_err(|e| format!("Sandbox: {e}"))?;
    let canonical = safe_canonicalize(path)
        .map_err(|e| format!("Cannot resolve path '{}': {e}", path.to_string_lossy()))?;
    if protected.is_protected_canonical(&canonical) {
        return Err(format!(
            "Path is protected and cannot be {} by agents: {}",
            verb,
            path.to_string_lossy()
        ));
    }
    Ok(())
}

pub(crate) async fn validate_agent_tool_path(
    ctx: &super::ToolContext<'_>,
    path: &Path,
    verb: &'static str,
) -> Result<(), String> {
    let sandbox = ctx.sandbox.clone();
    let protected = ctx.protected_paths.clone();
    let path = path.to_path_buf();
    super::agent_fs::with_agent_fs(ctx.config.bash.user.as_deref(), move || {
        validate_tool_path(&sandbox, &protected, &path, verb)
    })
    .await?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_deny_matches_whole_components() {
        for (path, denied) in [
            ("/proc", true),
            ("/proc/self/environ", true),
            ("/proc/1/environ", true),
            ("/proc/cpuinfo", true),
            ("/proc/sys/kernel/hostname", true),
            ("/sys", true),
            ("/sys/kernel/hostname", true),
            ("/dev", true),
            ("/dev/null", true),
            ("/dev/sda", true),
            ("/dev/urandom", true),
            ("/etc/passwd", false),
            ("/home/user/file.txt", false),
            ("/tmp/foo", false),
            ("/var/log/syslog", false),
            ("/processes/foo", false),
            ("/system/lib", false),
            ("/devel/notes", false),
        ] {
            assert_eq!(is_builtin_denied(Path::new(path)), denied, "{path}");
        }
        let empty = ProtectedPaths::from_config(&[]);
        for (path, denied) in [
            ("/proc/self/environ", true),
            ("/sys/kernel/hostname", true),
            ("/dev/null", true),
            ("/etc", false),
            ("/tmp", false),
        ] {
            assert_eq!(empty.is_protected(Path::new(path)), denied, "{path}");
        }
    }

    /// Every file tool denies /proc/self/environ with an empty config, and
    /// the error never carries the file's contents.
    #[tokio::test]
    async fn file_tools_deny_proc_self_environ_without_leaking_it() {
        let pool = crate::test_support::pool().await;
        let rig = crate::tools::test_rig::Rig::new(&pool);
        let environ = "/proc/self/environ";
        for (tool, verb, args) in [
            (
                "read_file",
                "accessed",
                serde_json::json!({"path": environ}),
            ),
            (
                "write_file",
                "written",
                serde_json::json!({"path": environ, "content": "x"}),
            ),
            (
                "edit_file",
                "edited",
                serde_json::json!({"path": environ, "expected_hash": "h", "old_string": "a", "new_string": "b"}),
            ),
        ] {
            let result = crate::tools::execute_tool(&rig.ctx("agent"), tool, &args).await;
            let error = crate::tools::test_rig::err(result);
            assert_eq!(
                error,
                format!("Path is protected and cannot be {verb} by agents: {environ}")
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn inode_scans_skip_roots_on_other_devices_but_fail_closed_on_their_own() {
        use std::os::unix::fs::MetadataExt as _;
        let dir = tempfile::tempdir().unwrap();
        for n in 0..20_001 {
            std::fs::write(dir.path().join(n.to_string()), "").unwrap();
        }
        let protected = ProtectedPaths::from_config(&[dir.path().display().to_string()]);
        let meta = std::fs::metadata(dir.path()).unwrap();
        assert!(!protected.holds_inode(meta.dev().wrapping_add(1), meta.ino()));
        assert!(protected.holds_inode(meta.dev(), u64::MAX));
    }

    #[test]
    fn missing_suffixes_resolve_against_the_nearest_existing_ancestor() {
        let dir = tempfile::tempdir().unwrap();
        let sandbox = SandboxPolicy::default();
        let clean = ProtectedPaths::default();
        let nested = dir.path().join("windtunnel").join("index.html");
        assert!(!clean.is_protected(&nested));
        assert!(validate_tool_path(&sandbox, &clean, &nested, "written").is_ok());

        let escape = dir.path().join("missing").join("..").join("evil.txt");
        let err = validate_tool_path(&sandbox, &clean, &escape, "written").unwrap_err();
        assert!(err.contains("Cannot resolve path"), "{err}");
        assert!(!err.contains("protected"), "{err}");
        assert!(
            clean.is_protected(&escape),
            "un-resolvable paths fail closed"
        );

        let guarded = ProtectedPaths::from_config(&[dir.path().display().to_string()]);
        let deep = dir.path().join("new").join("deep").join("file.txt");
        assert!(guarded.is_protected(&deep));
        let err = validate_tool_path(&sandbox, &guarded, &deep, "written").unwrap_err();
        assert!(err.contains("protected"), "{err}");
    }
}
