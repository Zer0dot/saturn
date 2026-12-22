//! Sandbox for agent tool execution.
//!
//! Provides filesystem path validation (cross-platform) and OS-level process
//! sandboxing: Landlock on Linux, Seatbelt/sandbox-exec on macOS.

use crate::config::SandboxConfig;
use std::path::{Path, PathBuf};
use thiserror::Error;
use tokio::process::Command;

/// Allowlist for `oneshot` children; tooling reaches its runtime via PATH.
pub const SAFE_ENV_FORWARD_ONESHOT: &[&str] =
    &["PATH", "HOME", "LANG", "LC_ALL", "LC_CTYPE", "TERM", "TZ"];

/// Allowlist for MCP children: the oneshot list plus the Node and Python
/// variables servers need to find their interpreter.
pub const SAFE_ENV_FORWARD_MCP: &[&str] = &[
    "PATH",
    "HOME",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "TERM",
    "TZ",
    "NODE_PATH",
    "NPM_CONFIG_PREFIX",
    "NVM_DIR",
    "PNPM_HOME",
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
            return Ok(Self::default());
        }
        let canonicalize_error = |path: &str, source| SandboxError::Canonicalize {
            path: path.to_string(),
            source,
        };
        let allowed_roots = if config.allowed_paths.is_empty() {
            vec![std::env::current_dir().map_err(|e| canonicalize_error(".", e))?]
        } else {
            config
                .allowed_paths
                .iter()
                .map(|p| std::fs::canonicalize(p).map_err(|e| canonicalize_error(p, e)))
                .collect::<Result<_, _>>()?
        };
        Ok(Self {
            enabled: true,
            allowed_roots,
        })
    }

    /// Validate `path` falls within an allowed root (non-existent files:
    /// canonicalize the parent, then append the filename).
    pub fn validate_path(&self, path: &Path) -> Result<(), SandboxError> {
        if !self.enabled {
            return Ok(());
        }

        let canonical = safe_canonicalize(path)?;
        if self
            .allowed_roots
            .iter()
            .any(|root| canonical.starts_with(root))
        {
            return Ok(());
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
        .map_err(|e| SandboxError::Setup(format!("Failed to create ruleset: {e}")))?
        .create()
        .map_err(|e| SandboxError::Setup(format!("Failed to create ruleset: {e}")))?;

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
                .map_err(|e| SandboxError::Setup(format!("Failed to open {path:?}: {e}")))?;
            ruleset = ruleset
                .add_rule(PathBeneath::new(fd, write_access))
                .map_err(|e| {
                    SandboxError::Setup(format!("Failed to add write rule for {path:?}: {e}"))
                })?;
        }
    }

    let status = ruleset
        .restrict_self()
        .map_err(|e| SandboxError::Setup(format!("Failed to enforce Landlock: {e}")))?;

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

    #[test]
    fn validate_path_keeps_paths_inside_the_allowed_roots() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let policy = SandboxPolicy {
            enabled: true,
            allowed_roots: vec![root.to_path_buf()],
        };
        std::fs::write(root.join("test.txt"), "hello").unwrap();
        std::os::unix::fs::symlink("/etc/passwd", root.join("escape")).unwrap();
        for (path, allowed) in [
            (root.join("test.txt"), true),
            (root.join("new_file.txt"), true),
            (root.join("a/b/c/new.html"), true),
            (PathBuf::from("/etc/passwd"), false),
            (root.join("escape"), false),
            (root.join("subdir/../../etc/passwd"), false),
        ] {
            assert_eq!(policy.validate_path(&path).is_ok(), allowed, "{path:?}");
        }
        let disabled = SandboxPolicy::default();
        for path in ["/etc/passwd", "/root/.ssh/id_rsa"] {
            assert!(disabled.validate_path(Path::new(path)).is_ok(), "{path}");
        }
    }

    #[test]
    fn safe_canonicalize_joins_a_missing_suffix_to_its_resolved_ancestor() {
        let dir = tempfile::tempdir().unwrap();
        let real = std::fs::canonicalize(dir.path()).unwrap();
        std::fs::create_dir(real.join("real")).unwrap();
        std::os::unix::fs::symlink(real.join("real"), dir.path().join("link")).unwrap();
        for (path, expected) in [
            ("windtunnel/index.html", real.join("windtunnel/index.html")),
            ("link/new/file.txt", real.join("real/new/file.txt")),
        ] {
            assert_eq!(safe_canonicalize(&dir.path().join(path)).unwrap(), expected);
        }
        let escape = dir.path().join("missing").join("..").join("evil.txt");
        assert!(safe_canonicalize(&escape).is_err());
    }

    #[test]
    fn from_config_defaults_to_cwd_and_stays_off_when_disabled() {
        let mut config = SandboxConfig {
            enabled: true,
            allowed_paths: Vec::new(),
        };
        let policy = SandboxPolicy::from_config(&config).unwrap();
        assert!(policy.enabled);
        assert_eq!(policy.allowed_roots, [std::env::current_dir().unwrap()]);
        config.enabled = false;
        assert!(!SandboxPolicy::from_config(&config).unwrap().enabled);
    }
}
