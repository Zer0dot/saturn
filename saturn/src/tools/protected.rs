//! Protected paths — a simple deny-list for agent file tools.
//!
//! Resolves configured paths to absolute, canonical form at startup, then
//! answers `is_protected(path)` at tool-invocation time. Used by read_file,
//! write_file, edit_file, and the bash tool's working_dir validation to
//! carve out areas (notably Saturn's own `data/` directory) that agents must
//! not touch, even when the process sandbox is disabled.
//!
//! Path traversal and symlink escapes are handled by canonicalizing the
//! target path before comparison (see `safe_canonicalize`). bash shell
//! commands can't be validated this way — filesystem permissions
//! (`[tools.bash] user = "..."`) are the enforcement mechanism there.
//
// Why two layers (sandbox + protected_paths)?
// - SandboxPolicy is OS-level (Landlock on Linux, sandbox-exec on macOS):
//   it constrains every process the agent spawns, including bash subshells,
//   and is the primary defense.
// - ProtectedPaths is a tool-layer overlay: it only runs inside the tool
//   dispatcher and exists so Docker deployments — where filesystem perms
//   already protect `/app/data` from the agent UID — still have an
//   in-process check, and so test/dev configs with `sandbox.enabled = false`
//   aren't left unguarded.
// Both call `safe_canonicalize` independently; the redundant resolution is
// intentional — neither layer should trust the other to have done it.

use crate::tools::sandbox::safe_canonicalize;
use crate::tools::sandbox::SandboxPolicy;
use std::path::{Path, PathBuf};

/// Filesystem roots that are denied to file tools unconditionally, regardless
/// of operator config. `/proc/self/environ` leaks `SATURN_CREDENTIALS__KEY` and
/// `SATURN_SESSION__SECRET` to in-process file tools (which run as the Saturn UID,
/// outside any Landlock policy); `/sys` and `/dev` are the same family of
/// kernel-backed paths. Agents legitimately needing `/dev/urandom` or
/// `/proc/cpuinfo` can route through bash, which drops to `bash.user` and is
/// sandboxed properly.
const BUILTIN_DENY: &[&str] = &["/proc", "/sys", "/dev"];

/// True if `canonical` falls under any `BUILTIN_DENY` root. Caller is
/// responsible for canonicalizing first — the prefix match is component-based
/// (`PathBuf::starts_with`), so symlink traversal must be resolved before this
/// runs to be effective.
pub(crate) fn is_builtin_denied(canonical: &Path) -> bool {
    BUILTIN_DENY.iter().any(|root| canonical.starts_with(root))
}

#[derive(Debug, Clone, Default)]
pub struct ProtectedPaths {
    /// Canonicalized absolute paths that are off-limits.
    paths: Vec<PathBuf>,
}

impl ProtectedPaths {
    /// Build from a list of (possibly relative) path strings. Each entry is
    /// canonicalized via `safe_canonicalize`, which falls back to canonicalizing
    /// the parent directory and appending the filename when the path itself
    /// doesn't exist yet (e.g. SQLite WAL/SHM sidecars before the first write).
    /// Entries that still fail (parent also missing) are logged and skipped.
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

    /// Return true if `path` is denied — either by the unconditional
    /// `BUILTIN_DENY` list (`/proc`, `/sys`, `/dev`) or by a configured
    /// protected root. Uses `safe_canonicalize` so symlink and `..` traversal
    /// resolve before matching.
    pub fn is_protected(&self, path: &Path) -> bool {
        let canonical = match safe_canonicalize(path) {
            Ok(p) => p,
            // If we can't canonicalize (parent missing too), deny by
            // default — safer than letting a weird path slip through.
            Err(_) => return true,
        };
        if is_builtin_denied(&canonical) {
            return true;
        }
        self.paths.iter().any(|root| canonical.starts_with(root))
    }
}

/// Run both validation layers (sandbox + protected_paths) for a tool-supplied
/// path and produce a ready-to-surface error string on failure. `verb` is the
/// past-participle the tool uses in its protected-path message
/// ("accessed", "edited", "written") so callers stay distinguishable.
///
/// `path` should already be the absolute, resolve_path-d form the caller
/// will use as a DB key — we deliberately do not return a canonicalized
/// PathBuf here so file_reads keys remain stable across reads/edits/writes.
pub(crate) fn validate_tool_path(
    sandbox: &SandboxPolicy,
    protected: &ProtectedPaths,
    path: &Path,
    verb: &str,
) -> Result<(), String> {
    if let Err(e) = sandbox.validate_path(path) {
        return Err(format!("Sandbox: {}", e));
    }
    if protected.is_protected(path) {
        return Err(format!(
            "Path is protected and cannot be {} by agents: {}",
            verb,
            path.to_string_lossy()
        ));
    }
    Ok(())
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
        // Critical: the default-dev config (`protected_paths = []`) must
        // still refuse /proc/self/environ. This is the load-bearing
        // invariant for Crit #2.
        let protected = ProtectedPaths::from_config(&[]);
        assert!(protected.is_protected(Path::new("/proc/self/environ")));
        assert!(protected.is_protected(Path::new("/sys/kernel/hostname")));
        assert!(protected.is_protected(Path::new("/dev/null")));
    }

    #[test]
    fn empty_protected_allows_non_builtin_paths() {
        let protected = ProtectedPaths::from_config(&[]);
        // Use a path we know exists so canonicalize succeeds and the
        // builtin-deny check is the only thing in play.
        assert!(!protected.is_protected(Path::new("/etc")));
        assert!(!protected.is_protected(Path::new("/tmp")));
    }

    /// `validate_tool_path` is what `read_file`/`edit_file`/`write_file`
    /// call. Lock the load-bearing property that all three verbs land on
    /// the deny when the path resolves to `/proc/self/environ` — even
    /// with an empty operator config (the Crit #2 default-dev case).
    /// Also assert the error message itself does NOT leak file contents.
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
            // Critical: error must not include file contents. The path is
            // intentionally included for diagnosis, but env-var bodies are
            // exactly what the deny exists to keep out of agent context.
            assert!(
                !err.contains("HOME=")
                    && !err.contains("PATH=")
                    && !err.contains("SATURN_CREDENTIALS"),
                "error appears to contain env-var content (leak): {}",
                err
            );
        }
    }

    /// Source-level regression lock for Crit #2: `read_file`, `edit_file`,
    /// and `write_file` must each route through `validate_tool_path`
    /// before touching the filesystem. A future refactor that accidentally
    /// drops that call from one of the three tools would silently re-open
    /// the `/proc/self/environ` exfil path; this assertion catches it.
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
                src.contains("validate_tool_path"),
                "{} no longer calls validate_tool_path — \
                 BUILTIN_DENY would be bypassed; restore the call before merging",
                tool
            );
        }
    }
}
