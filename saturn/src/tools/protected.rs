//! Protected paths — deny-list for agent file tools (read/write/edit + bash
//! working_dir), enforced even when the process sandbox is disabled. Both
//! sides canonicalize (`safe_canonicalize`) so symlink/`..` traversal can't
//! bypass it. bash itself isn't checked here — `[tools.bash] user` perms
//! cover that. Two layers by design: SandboxPolicy is the OS-level primary
//! defense, this is the in-process overlay; neither trusts the other.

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
    if let Err(e) = sandbox.validate_path(path) {
        return Err(format!("Sandbox: {}", e));
    }
    let canonical = match safe_canonicalize(path) {
        Ok(p) => p,
        Err(e) => {
            return Err(format!(
                "Cannot resolve path '{}': {}",
                path.to_string_lossy(),
                e
            ))
        }
    };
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
    fn builtin_deny_catches_proc_paths() {
        assert!(is_builtin_denied(Path::new("/proc")));
        assert!(is_builtin_denied(Path::new("/proc/self/environ")));
        assert!(is_builtin_denied(Path::new("/proc/1/environ")));
        assert!(is_builtin_denied(Path::new("/proc/cpuinfo")));
        assert!(is_builtin_denied(Path::new("/proc/sys/kernel/hostname")));
    }

    #[test]
    fn builtin_deny_catches_sys_and_dev() {
        assert!(is_builtin_denied(Path::new("/sys")));
        assert!(is_builtin_denied(Path::new("/sys/kernel/hostname")));
        assert!(is_builtin_denied(Path::new("/dev")));
        assert!(is_builtin_denied(Path::new("/dev/null")));
        assert!(is_builtin_denied(Path::new("/dev/sda")));
        assert!(is_builtin_denied(Path::new("/dev/urandom")));
    }

    #[test]
    fn builtin_deny_allows_other_paths() {
        assert!(!is_builtin_denied(Path::new("/etc/passwd")));
        assert!(!is_builtin_denied(Path::new("/home/user/file.txt")));
        assert!(!is_builtin_denied(Path::new("/tmp/foo")));
        assert!(!is_builtin_denied(Path::new("/var/log/syslog")));
        // Substring of "/proc" but not the same component:
        assert!(!is_builtin_denied(Path::new("/processes/foo")));
        assert!(!is_builtin_denied(Path::new("/system/lib")));
        assert!(!is_builtin_denied(Path::new("/devel/notes")));
    }

    #[test]
    fn empty_protected_still_blocks_builtin_deny() {
        // Empty protected_paths must still refuse /proc/self/environ.
        let protected = ProtectedPaths::from_config(&[]);
        assert!(protected.is_protected(Path::new("/proc/self/environ")));
        assert!(protected.is_protected(Path::new("/sys/kernel/hostname")));
        assert!(protected.is_protected(Path::new("/dev/null")));
    }

    #[test]
    fn empty_protected_allows_non_builtin_paths() {
        let protected = ProtectedPaths::from_config(&[]);
        // Existing paths canonicalize fine; only builtin-deny is in play here.
        assert!(!protected.is_protected(Path::new("/etc")));
        assert!(!protected.is_protected(Path::new("/tmp")));
    }

    /// All three file-tool verbs must deny /proc/self/environ even with an
    /// empty operator config, and the error must not leak file contents.
    #[test]
    fn validate_tool_path_blocks_proc_self_environ_for_all_verbs() {
        let sandbox = SandboxPolicy::default();
        let protected = ProtectedPaths::from_config(&[]);
        let proc_path = Path::new("/proc/self/environ");

        for verb in ["accessed", "edited", "written"] {
            let result = validate_tool_path(&sandbox, &protected, proc_path, verb);
            let err = result.expect_err("validate_tool_path must deny /proc/self/environ");
            assert!(
                err.contains("protected"),
                "error should mention 'protected': {}",
                err
            );
            assert!(
                err.contains(verb),
                "error should contain verb '{}': {}",
                verb,
                err
            );
            // Path in the error is fine; env-var bodies are what the deny keeps out.
            assert!(
                !err.contains("HOME=")
                    && !err.contains("PATH=")
                    && !err.contains("SATURN_CREDENTIALS"),
                "error appears to contain env-var content (leak): {}",
                err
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

    /// Regression: a write into not-yet-existing nested dirs under a clean
    /// root must pass — it used to deny with a bogus "protected" error.
    #[test]
    fn missing_nested_dirs_under_clean_root_allowed() {
        let dir = tempfile::tempdir().unwrap();
        let protected = ProtectedPaths::from_config(&[]);
        let sandbox = SandboxPolicy::default();

        let nested = dir.path().join("windtunnel").join("index.html");
        assert!(!protected.is_protected(&nested));
        assert!(validate_tool_path(&sandbox, &protected, &nested, "written").is_ok());
    }

    #[test]
    fn missing_nested_dirs_under_protected_root_denied() {
        let dir = tempfile::tempdir().unwrap();
        let protected = ProtectedPaths::from_config(&[dir.path().to_string_lossy().to_string()]);
        let sandbox = SandboxPolicy::default();

        let nested = dir.path().join("new").join("deep").join("file.txt");
        assert!(protected.is_protected(&nested));
        let err = validate_tool_path(&sandbox, &protected, &nested, "written").unwrap_err();
        assert!(err.contains("protected"), "expected protected error: {err}");
    }

    #[test]
    fn parent_dir_in_missing_suffix_reports_unresolvable_not_protected() {
        let dir = tempfile::tempdir().unwrap();
        let protected = ProtectedPaths::from_config(&[]);
        let sandbox = SandboxPolicy::default();

        let escape = dir.path().join("missing").join("..").join("evil.txt");
        let err = validate_tool_path(&sandbox, &protected, &escape, "written").unwrap_err();
        assert!(
            err.contains("Cannot resolve path"),
            "expected resolve error, got: {err}"
        );
        assert!(
            !err.contains("protected"),
            "must not claim protected: {err}"
        );
        // The bool surface stays fail-closed for un-resolvable paths.
        assert!(protected.is_protected(&escape));
    }

    /// Source-level lock: read_file/edit_file/write_file must each call
    /// `validate_tool_path` — dropping it reopens the /proc/self/environ exfil.
    #[test]
    fn file_tools_invoke_validate_tool_path() {
        let read_src = include_str!("read_file.rs");
        let edit_src = include_str!("edit_file.rs");
        let write_src = include_str!("write_file.rs");
        for (tool, src) in [
            ("read_file", read_src),
            ("edit_file", edit_src),
            ("write_file", write_src),
        ] {
            assert!(
                src.contains("validate_agent_tool_path"),
                "{} no longer calls validate_tool_path — \
                 BUILTIN_DENY would be bypassed; restore the call before merging",
                tool
            );
        }
        assert!(read_src.contains("read_bound_text") && read_src.contains("write_bound"));
    }
}
