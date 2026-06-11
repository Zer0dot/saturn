//! Sandbox for agent tool execution.
//!
//! Provides filesystem path validation (cross-platform) and OS-level process
//! sandboxing: Landlock on Linux, Seatbelt/sandbox-exec on macOS.

use crate::config::SandboxConfig;
use std::path::{Path, PathBuf};
use thiserror::Error;
use tokio::process::Command;

// =============================================================================
// Safe-env forward lists — used by `apply_safe_env` to clear inherited env on
// spawned children, then re-inject only the listed vars. Anything not listed
// (notably `SATURN_CREDENTIALS__KEY`, `SATURN_SESSION__SECRET`, provider API keys)
// must NOT cross the boundary.
//
// Per-integration env (GitHub tokens, watcher metadata, MCP credentials) is
// always injected by the caller via `.env(...)` *after* this scrub, so the
// scrub guarantees Saturn process secrets are gone while leaving room for the
// caller's intentional additions.
// =============================================================================

/// Allowlist for `oneshot` (bash subshell, watchers, one-shot agent commands).
/// Smallest viable set: shell + locale + timezone. Tooling-specific env
/// (PATH-resolved binaries, language runtimes) is reached through PATH alone.
pub const SAFE_ENV_FORWARD_ONESHOT: &[&str] = &[
    "PATH",     // shell needs this to resolve `git`, `gh`, `npm`, etc.
    "HOME",     // many tools read ~/.gitconfig, ~/.npmrc, etc.
    "LANG",     // UTF-8 locale handling
    "LC_ALL",   // overrides for above
    "LC_CTYPE", // character encoding
    "TERM",     // terminal type for tools that probe it
    "TZ",       // timezone for tools that format dates
];

/// Allowlist for MCP children. Extends the oneshot list with language-runtime
/// env vars that MCP servers need to resolve their interpreter. Without
/// `NVM_DIR` for instance, an `npx`-launched MCP server can fail to find the
/// right Node binary when Saturn was started from an nvm-managed shell.
/// Per-MCP-integration secrets land in `spec.env` (per-integration overlay
/// after this scrub).
pub const SAFE_ENV_FORWARD_MCP: &[&str] = &[
    "PATH",
    "HOME",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "TERM",
    "TZ",
    // Language-runtime resolution (Node):
    "NODE_PATH",
    "NPM_CONFIG_PREFIX",
    "NVM_DIR",
    "PNPM_HOME",
    // Language-runtime resolution (Python):
    "PYTHONPATH",
    "VIRTUAL_ENV",
];

/// Clear inherited env on a child `Command` and re-inject only the vars listed
/// in `allowlist`. The two production allowlists are
/// [`SAFE_ENV_FORWARD_ONESHOT`] and [`SAFE_ENV_FORWARD_MCP`]; callers pick the
/// shape matching their child's runtime needs. Intentional caller env
/// (credentials, integration-specific config) must be added *after* this call.
pub fn apply_safe_env(cmd: &mut Command, allowlist: &[&str]) {
    cmd.env_clear();
    for var in allowlist {
        if let Ok(val) = std::env::var(var) {
            cmd.env(var, val);
        }
    }
}

#[derive(Error, Debug)]
pub enum SandboxError {
    #[error("Path '{path}' is outside allowed roots")]
    PathOutsideRoot { path: String },
    #[error("Failed to canonicalize path '{path}': {source}")]
    Canonicalize {
        path: String,
        source: std::io::Error,
    },
    #[error("Sandbox setup failed: {0}")]
    Setup(String),
}

#[derive(Debug, Clone, Default)]
pub struct SandboxPolicy {
    pub enabled: bool,
    pub allowed_roots: Vec<PathBuf>,
}

impl SandboxPolicy {
    /// Build a SandboxPolicy from config. Canonicalizes all paths.
    /// If `allowed_paths` is empty, defaults to the current working directory.
    pub fn from_config(config: &SandboxConfig) -> Result<Self, SandboxError> {
        if !config.enabled {
            return Ok(Self {
                enabled: false,
                allowed_roots: Vec::new(),
            });
        }

        let mut roots = Vec::new();

        if config.allowed_paths.is_empty() {
            let cwd = std::env::current_dir().map_err(|e| SandboxError::Canonicalize {
                path: ".".into(),
                source: e,
            })?;
            roots.push(cwd);
        } else {
            for p in &config.allowed_paths {
                let canonical =
                    std::fs::canonicalize(p).map_err(|e| SandboxError::Canonicalize {
                        path: p.clone(),
                        source: e,
                    })?;
                roots.push(canonical);
            }
        }

        Ok(Self {
            enabled: true,
            allowed_roots: roots,
        })
    }

    /// Validate that a path falls within one of the allowed roots.
    /// Uses safe canonicalization: for non-existent files, canonicalize the
    /// parent directory and append the filename.
    pub fn validate_path(&self, path: &Path) -> Result<(), SandboxError> {
        if !self.enabled {
            return Ok(());
        }

        let canonical = safe_canonicalize(path)?;

        for root in &self.allowed_roots {
            if canonical.starts_with(root) {
                return Ok(());
            }
        }

        Err(SandboxError::PathOutsideRoot {
            path: path.display().to_string(),
        })
    }
}

/// Canonicalize a path, handling non-existent files by canonicalizing the
/// parent directory and appending the filename.
pub(crate) fn safe_canonicalize(path: &Path) -> Result<PathBuf, SandboxError> {
    match std::fs::canonicalize(path) {
        Ok(p) => Ok(p),
        Err(_) => {
            // File doesn't exist yet — canonicalize parent, append filename
            let parent = path.parent().unwrap_or(Path::new("."));
            let filename = path
                .file_name()
                .ok_or_else(|| SandboxError::PathOutsideRoot {
                    path: path.display().to_string(),
                })?;
            let canonical_parent =
                std::fs::canonicalize(parent).map_err(|e| SandboxError::Canonicalize {
                    path: parent.display().to_string(),
                    source: e,
                })?;
            Ok(canonical_parent.join(filename))
        }
    }
}

// =============================================================================
// Linux: Landlock
// =============================================================================

#[cfg(target_os = "linux")]
pub fn apply_landlock(policy: &SandboxPolicy) -> Result<(), SandboxError> {
    use landlock::{
        AccessFs, PathBeneath, PathFd, Ruleset, RulesetAttr, RulesetCreatedAttr, RulesetStatus,
    };

    // Only restrict write operations. Reads and executes are left unhandled
    // (unrestricted) so commands can freely run binaries and read system files.
    // This avoids the fragile deny-default-for-reads approach which breaks on
    // systems with non-standard library/binary paths.
    let write_access = AccessFs::WriteFile
        | AccessFs::RemoveFile
        | AccessFs::RemoveDir
        | AccessFs::MakeChar
        | AccessFs::MakeDir
        | AccessFs::MakeReg
        | AccessFs::MakeSock
        | AccessFs::MakeFifo
        | AccessFs::MakeBlock
        | AccessFs::MakeSym;

    let mut ruleset = Ruleset::default()
        .handle_access(write_access)
        .map_err(|e| SandboxError::Setup(format!("Failed to create ruleset: {}", e)))?
        .create()
        .map_err(|e| SandboxError::Setup(format!("Failed to create ruleset: {}", e)))?;

    // Allow writes to: allowed roots + /tmp + common tool directories.
    // Development tools (cargo, nix, pip, etc.) need write access to their
    // cache/data directories. Without these, basic `cargo build` or `nix build`
    // fails. The security goal is preventing writes to system files and other
    // users' data, not blocking tool caches.
    let home = std::env::var("HOME").unwrap_or_default();
    let mut extra_paths = vec![PathBuf::from("/tmp")];
    if !home.is_empty() {
        let h = PathBuf::from(&home);
        extra_paths.extend([
            h.join(".cargo"),
            h.join(".rustup"),
            h.join(".cache"),
            h.join(".local"),
        ]);
    }
    // NixOS: nix store and daemon socket
    extra_paths.push(PathBuf::from("/nix"));

    let rw_paths: Vec<PathBuf> = policy
        .allowed_roots
        .iter()
        .cloned()
        .chain(extra_paths)
        .collect();

    for path in &rw_paths {
        if path.exists() {
            let fd = PathFd::new(path)
                .map_err(|e| SandboxError::Setup(format!("Failed to open {:?}: {}", path, e)))?;
            ruleset = ruleset
                .add_rule(PathBeneath::new(fd, write_access))
                .map_err(|e| {
                    SandboxError::Setup(format!("Failed to add write rule for {:?}: {}", path, e))
                })?;
        }
    }

    let status = ruleset
        .restrict_self()
        .map_err(|e| SandboxError::Setup(format!("Failed to enforce Landlock: {}", e)))?;

    match status.ruleset {
        RulesetStatus::FullyEnforced => {}
        RulesetStatus::PartiallyEnforced => {
            tracing::warn!("Landlock: partially enforced (some rules not supported by kernel)");
        }
        RulesetStatus::NotEnforced => {
            tracing::warn!("Landlock: not enforced (kernel does not support Landlock)");
        }
    }

    Ok(())
}

// =============================================================================
// macOS: Seatbelt profile generation
// =============================================================================

#[cfg(target_os = "macos")]
pub fn generate_seatbelt_profile(policy: &SandboxPolicy, working_dir: Option<&str>) -> String {
    let mut profile = String::from(
        r#"(version 1)
(deny default)
(allow process-exec)
(allow process-fork)
(allow signal (target self))
(allow sysctl-read)
(allow mach-lookup)
(allow pseudo-tty)
(allow file-ioctl)
(allow network*)
(allow file-read-metadata)
"#,
    );

    // System read-only directories
    let system_read_dirs = [
        "/usr",
        "/bin",
        "/sbin",
        "/Library",
        "/System",
        "/Applications",
        "/private/etc",
        "/dev",
        "/opt",
        "/private/tmp",
        "/private/var/folders",
        "/var/folders",
    ];

    // Build file-read* rule
    profile.push_str("(allow file-read*");
    for dir in &system_read_dirs {
        profile.push_str(&format!(" (subpath \"{}\")", dir));
    }
    for root in &policy.allowed_roots {
        profile.push_str(&format!(" (subpath \"{}\")", root.display()));
    }
    if let Some(dir) = working_dir {
        profile.push_str(&format!(" (subpath \"{}\")", dir));
    }
    profile.push_str(")\n");

    // Build file-write* rule
    profile.push_str("(allow file-write*");
    for root in &policy.allowed_roots {
        profile.push_str(&format!(" (subpath \"{}\")", root.display()));
    }
    if let Some(dir) = working_dir {
        profile.push_str(&format!(" (subpath \"{}\")", dir));
    }
    profile.push_str(" (subpath \"/private/tmp\") (subpath \"/var/folders\"))\n");

    profile
}

/// Filter out the macOS `sandbox-exec is deprecated` warning from stderr.
#[cfg(target_os = "macos")]
pub fn filter_seatbelt_warnings(stderr: &str) -> String {
    stderr
        .lines()
        .filter(|line| !line.contains("sandbox-exec") || !line.contains("deprecated"))
        .collect::<Vec<_>>()
        .join("\n")
}

// =============================================================================
// Tests
// =============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    fn policy_with_root(root: &Path) -> SandboxPolicy {
        SandboxPolicy {
            enabled: true,
            allowed_roots: vec![root.to_path_buf()],
        }
    }

    #[test]
    fn path_within_root_ok() {
        let dir = tempfile::tempdir().unwrap();
        let policy = policy_with_root(dir.path());
        let file = dir.path().join("test.txt");
        std::fs::write(&file, "hello").unwrap();
        assert!(policy.validate_path(&file).is_ok());
    }

    #[test]
    fn path_outside_root_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let policy = policy_with_root(dir.path());
        let outside = Path::new("/etc/passwd");
        assert!(policy.validate_path(outside).is_err());
    }

    #[test]
    fn symlink_escape_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let policy = policy_with_root(dir.path());

        // Create a symlink inside the root that points outside
        let link_path = dir.path().join("escape");
        std::os::unix::fs::symlink("/etc/passwd", &link_path).unwrap();

        assert!(policy.validate_path(&link_path).is_err());
    }

    #[test]
    fn dot_dot_escape_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let policy = policy_with_root(dir.path());

        let escape_path = dir
            .path()
            .join("subdir")
            .join("..")
            .join("..")
            .join("etc")
            .join("passwd");
        assert!(policy.validate_path(&escape_path).is_err());
    }

    #[test]
    fn new_file_valid_parent_ok() {
        let dir = tempfile::tempdir().unwrap();
        let policy = policy_with_root(dir.path());

        // File doesn't exist but parent is valid
        let new_file = dir.path().join("new_file.txt");
        assert!(policy.validate_path(&new_file).is_ok());
    }

    #[test]
    fn disabled_allows_everything() {
        let policy = SandboxPolicy {
            enabled: false,
            allowed_roots: Vec::new(),
        };
        assert!(policy.validate_path(Path::new("/etc/passwd")).is_ok());
        assert!(policy.validate_path(Path::new("/root/.ssh/id_rsa")).is_ok());
    }

    #[test]
    fn from_config_defaults_to_cwd() {
        let config = SandboxConfig {
            enabled: true,
            allowed_paths: Vec::new(),
        };
        let policy = SandboxPolicy::from_config(&config).unwrap();
        assert!(policy.enabled);
        assert_eq!(policy.allowed_roots.len(), 1);
        assert_eq!(policy.allowed_roots[0], std::env::current_dir().unwrap());
    }

    #[test]
    fn from_config_disabled() {
        let config = SandboxConfig {
            enabled: false,
            allowed_paths: Vec::new(),
        };
        let policy = SandboxPolicy::from_config(&config).unwrap();
        assert!(!policy.enabled);
    }
}
