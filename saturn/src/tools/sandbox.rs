//! Sandbox for agent tool execution.
//!
//! Provides filesystem path validation (cross-platform) and OS-level process
//! sandboxing: Landlock on Linux, Seatbelt/sandbox-exec on macOS.

use crate::config::SandboxConfig;
use std::path::{Path, PathBuf};
use thiserror::Error;
use tokio::process::Command;

/// Allowlist for `oneshot` children: shell + locale + timezone only;
/// PATH-resolved tooling reaches its runtime through PATH alone.
pub const SAFE_ENV_FORWARD_ONESHOT: &[&str] = &[
    "PATH",     // shell needs this to resolve `git`, `gh`, `npm`, etc.
    "HOME",     // many tools read ~/.gitconfig, ~/.npmrc, etc.
    "LANG",     // UTF-8 locale handling
    "LC_ALL",   // overrides for above
    "LC_CTYPE", // character encoding
    "TERM",     // terminal type for tools that probe it
    "TZ",       // timezone for tools that format dates
];

/// Allowlist for MCP children: oneshot list + language-runtime vars MCP
/// servers need to resolve their interpreter (e.g. `NVM_DIR` for npx-Node).
/// Per-integration secrets land in `spec.env`, applied after this scrub.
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

/// Clear inherited env on `cmd`, re-inject only vars in `allowlist`
/// ([`SAFE_ENV_FORWARD_ONESHOT`]/[`SAFE_ENV_FORWARD_MCP`]). Caller env
/// (credentials, integration config) must be added after this call.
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
    /// Build a SandboxPolicy from config; canonicalizes paths, defaults to
    /// cwd if `allowed_paths` is empty.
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

    /// Validate `path` falls within an allowed root (non-existent files:
    /// canonicalize the parent, then append the filename).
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

/// Canonicalize `path`; for non-existent files, canonicalize the nearest
/// existing ancestor and re-append the missing suffix. The suffix cannot hold
/// symlinks (it doesn't exist), but `..` would escape lexically — rejected.
pub(crate) fn safe_canonicalize(path: &Path) -> Result<PathBuf, SandboxError> {
    let err = match std::fs::canonicalize(path) {
        Ok(p) => return Ok(p),
        Err(e) => e,
    };
    for ancestor in path.ancestors().skip(1) {
        let Ok(canonical) = std::fs::canonicalize(ancestor) else {
            continue;
        };
        let suffix = path.strip_prefix(ancestor).expect("ancestor prefixes path");
        if suffix
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
        {
            return Err(SandboxError::PathOutsideRoot {
                path: path.display().to_string(),
            });
        }
        return Ok(canonical.join(suffix));
    }
    Err(SandboxError::Canonicalize {
        path: path.display().to_string(),
        source: err,
    })
}

#[cfg(target_os = "linux")]
pub fn apply_landlock(policy: &SandboxPolicy) -> Result<(), SandboxError> {
    use landlock::{
        AccessFs, PathBeneath, PathFd, Ruleset, RulesetAttr, RulesetCreatedAttr, RulesetStatus,
    };

    // Restrict writes only — full read/exec deny breaks nonstandard lib layouts.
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

    // Writable: allowed roots, /tmp, tool caches — blocks system writes only.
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

        let new_file = dir.path().join("new_file.txt");
        assert!(policy.validate_path(&new_file).is_ok());
    }

    #[test]
    fn new_file_in_missing_nested_dirs_ok() {
        // write_file creates parent dirs, so validation must accept a path
        // whose immediate parent doesn't exist yet.
        let dir = tempfile::tempdir().unwrap();
        let policy = policy_with_root(dir.path());

        let nested = dir.path().join("a").join("b").join("c").join("new.html");
        assert!(policy.validate_path(&nested).is_ok());
    }

    #[test]
    fn safe_canonicalize_missing_nested_suffix_joins_existing_ancestor() {
        let dir = tempfile::tempdir().unwrap();
        let nested = dir.path().join("windtunnel").join("index.html");
        let canonical = safe_canonicalize(&nested).unwrap();
        let expected = std::fs::canonicalize(dir.path())
            .unwrap()
            .join("windtunnel")
            .join("index.html");
        assert_eq!(canonical, expected);
    }

    #[test]
    fn safe_canonicalize_resolves_symlinked_ancestor_of_missing_path() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real");
        std::fs::create_dir(&real).unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();

        let via_link = link.join("new").join("file.txt");
        let canonical = safe_canonicalize(&via_link).unwrap();
        let expected = std::fs::canonicalize(&real)
            .unwrap()
            .join("new")
            .join("file.txt");
        assert_eq!(canonical, expected);
    }

    #[test]
    fn safe_canonicalize_rejects_parent_dir_in_missing_suffix() {
        let dir = tempfile::tempdir().unwrap();
        let escape = dir.path().join("missing").join("..").join("evil.txt");
        assert!(safe_canonicalize(&escape).is_err());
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
