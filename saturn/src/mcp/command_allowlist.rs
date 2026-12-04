//! Which binaries an agent may register as a stdio MCP server: the operator's
//! `[mcp] command_allowlist`, plus absolute paths the user approved in chat
//! (selfhost only). Checked at create and again before every spawn. Shells,
//! interpreters and launchers are never allowed via approval, and a binary
//! must live where agents cannot write.

use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

/// Settings key holding the user-approved paths as a JSON array.
pub const SETTING_KEY: &str = "mcp_command_allowlist";

/// Callback purpose for an approval prompt; stable wire value.
pub const PURPOSE: &str = "mcp_command_approval";

/// Prefix of a `last_error` set when a spawn-time recheck refuses a server.
pub const REFUSED_MARKER: &str = "[mcp-command-refused]";

/// One binary the user approved, by canonical absolute path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovedCommand {
    pub path: String,
    pub added_at: i64,
}

/// Whether a refused binary may be offered to the user for approval. Hosted
/// tenants keep the operator list only.
pub fn user_approval_enabled() -> bool {
    !cfg!(feature = "hosted")
}

/// Shells, interpreters and launchers: each runs whatever it is handed, so
/// no approval or argument check can make one a fixed MCP server.
const NEVER: &[&str] = &[
    "sh",
    "bash",
    "rbash",
    "zsh",
    "dash",
    "fish",
    "ksh",
    "mksh",
    "csh",
    "tcsh",
    "ash",
    "yash",
    "nu",
    "elvish",
    "xonsh",
    "env",
    "busybox",
    "toybox",
    "coreutils",
    "sudo",
    "doas",
    "su",
    "runuser",
    "pkexec",
    "nohup",
    "setsid",
    "timeout",
    "nice",
    "ionice",
    "chrt",
    "taskset",
    "xargs",
    "find",
    "awk",
    "gawk",
    "mawk",
    "nawk",
    "sed",
    "nsenter",
    "unshare",
    "chroot",
    "capsh",
    "setpriv",
    "systemd-run",
    "flatpak-spawn",
    "script",
    "expect",
    "tclsh",
    "wish",
    "strace",
    "ltrace",
    "gdb",
    "python",
    "pypy",
    "perl",
    "ruby",
    "irb",
    "php",
    "lua",
    "luajit",
    "node",
    "nodejs",
    "deno",
    "bun",
    "tsx",
    "ts-node",
    "osascript",
    "pwsh",
    "powershell",
    "rscript",
    "julia",
    "guile",
    "racket",
    "sbcl",
    "jshell",
    "groovy",
    "emacs",
    "vim",
    "vi",
    "nvim",
    "ex",
    "make",
    "ssh",
    "git",
    "nix",
    "nix-shell",
    "nix-env",
    "npm",
    "pnpm",
    "yarn",
    "uv",
    "pip",
    "pipx",
    "cargo",
    "go",
    "java",
    "stdbuf",
    "time",
    "flock",
    "bwrap",
    "socat",
    "firejail",
    "docker",
    "podman",
    "nix-build",
    "nix-store",
    "jupyter",
    "ipython",
];

/// Runners whose first positional argument names what they run.
const RUNNERS: &[&str] = &["npx", "uvx", "pnpx", "bunx"];

/// Runner flags that run inline shell code.
const RUNNER_INLINE: &[&str] = &["-c", "--call", "--node-options", "--shell"];

/// Lowercased file name without Nix wrapper decoration or a version suffix
/// (`.python3.12m-wrapped` → `python`).
fn family(path: &Path) -> String {
    let name = path
        .file_name()
        .and_then(OsStr::to_str)
        .unwrap_or_default()
        .to_ascii_lowercase();
    let name = name.strip_prefix('.').unwrap_or(&name);
    let name = name.strip_suffix("-wrapped").unwrap_or(name);
    let name = name.strip_suffix(".exe").unwrap_or(name);
    let version = |c: char| c.is_ascii_digit() || ".-_".contains(c);
    let name = name.trim_end_matches(version);
    let abi = name.trim_end_matches(|c: char| "dmu".contains(c));
    match abi.ends_with(|c: char| c.is_ascii_digit()) {
        true => abi.trim_end_matches(version).to_string(),
        false => name.to_string(),
    }
}

fn launcher_family(name: &str) -> bool {
    NEVER.contains(&name) || name.starts_with("ld-") || name.starts_with("ld.so")
}

fn called(command: &str) -> String {
    Path::new(command)
        .file_name()
        .and_then(OsStr::to_str)
        .unwrap_or(command)
        .to_string()
}

/// Why `command` (or its canonical file) can never run as an MCP server.
pub fn never_allowed(command: &str, canonical: &Path, args: &[String]) -> Option<String> {
    for path in [Path::new(command), canonical] {
        let name = family(path);
        if launcher_family(&name) {
            return Some(format!("'{name}' is a shell, interpreter or launcher"));
        }
    }
    let runner = [Path::new(command), canonical]
        .iter()
        .map(|p| family(p))
        .find(|n| RUNNERS.contains(&n.as_str()))?;
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        if !arg.starts_with('-') {
            let bare = arg.split('@').find(|s| !s.is_empty()).unwrap_or(arg);
            return launcher_family(&family(Path::new(bare)))
                .then(|| format!("'{runner} {arg}' runs a shell, interpreter or launcher"));
        }
        let inline = RUNNER_INLINE
            .iter()
            .any(|f| arg == f || arg.starts_with(&format!("{f}=")))
            || (arg.starts_with("-c") && !arg.starts_with("--"));
        if inline {
            return Some(format!("'{runner} {arg}' runs inline shell code"));
        }
        if matches!(arg.as_str(), "-p" | "--package" | "--from" | "--with") {
            rest.next();
        }
    }
    None
}

/// True when `path` is root-owned and, unless a symlink, writable by no one
/// else (sticky group-writable dirs like `/nix/store` pass). Not followed.
fn entry_trusted(path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return false;
    };
    let mode = meta.mode();
    let sticky = mode & 0o1000 != 0;
    meta.uid() == 0 && (meta.file_type().is_symlink() || mode & 0o022 == 0 || sticky)
}

/// Resolves `path` component by component; every directory, symlink hop and
/// the target must pass `trust`. Returns the canonical file.
fn walk(path: &Path, trust: fn(&Path) -> bool) -> Option<PathBuf> {
    use std::path::Component;
    if !path.is_absolute() || !trust(Path::new("/")) {
        return None;
    }
    let mut pending: Vec<std::ffi::OsString> = path
        .components()
        .rev()
        .filter_map(|c| match c {
            Component::Normal(n) => Some(n.to_os_string()),
            Component::ParentDir => Some("..".into()),
            _ => None,
        })
        .collect();
    let mut resolved = PathBuf::from("/");
    let mut hops = 0;
    while let Some(part) = pending.pop() {
        if part == ".." {
            resolved.pop();
            continue;
        }
        let next = resolved.join(&part);
        if !trust(&next) {
            return None;
        }
        let meta = std::fs::symlink_metadata(&next).ok()?;
        if !meta.file_type().is_symlink() {
            resolved = next;
            continue;
        }
        hops += 1;
        let target = std::fs::read_link(&next).ok()?;
        if hops > 40 || target.as_os_str().is_empty() {
            return None;
        }
        if target.is_absolute() {
            resolved = PathBuf::from("/");
        }
        for c in target.components().rev() {
            match c {
                Component::Normal(n) => pending.push(n.to_os_string()),
                Component::ParentDir => pending.push("..".into()),
                _ => {}
            }
        }
    }
    resolved.is_file().then_some(resolved)
}

/// True when `path`, every directory and symlink on the way to it, and the
/// file it names are root-owned and not writable by others.
pub fn trusted(path: &Path) -> bool {
    walk(path, entry_trusted).is_some()
}

/// The only directories a bare command name is looked up in; the runtime and
/// agent `PATH` are never consulted.
pub fn system_dirs() -> Vec<PathBuf> {
    let mut dirs = vec![PathBuf::from("/run/current-system/sw/bin")];
    if let Some(user) = std::env::var_os("USER") {
        dirs.push(Path::new("/etc/profiles/per-user").join(user).join("bin"));
    }
    for dir in [
        "/usr/local/bin",
        "/usr/bin",
        "/bin",
        "/usr/local/sbin",
        "/usr/sbin",
        "/sbin",
        "/opt/homebrew/bin",
    ] {
        dirs.push(PathBuf::from(dir));
    }
    dirs
}

/// Where bare names are looked up and which locations count as agent-writable.
pub struct Resolver {
    pub system_dirs: Vec<PathBuf>,
    /// Directories agents can write; nothing under them is ever allowed.
    pub agent_writable: Vec<PathBuf>,
    /// Per-entry check, not followed: applied to every path component.
    pub trust: fn(&Path) -> bool,
}

impl Resolver {
    /// The fixed system directories with real ownership checks.
    pub fn system(agent_writable: Vec<PathBuf>) -> Self {
        Self {
            system_dirs: system_dirs(),
            agent_writable,
            trust: entry_trusted,
        }
    }

    fn outside_agent_dirs(&self, canonical: &Path) -> bool {
        !self
            .agent_writable
            .iter()
            .filter_map(|d| std::fs::canonicalize(d).ok())
            .any(|d| canonical.starts_with(d))
    }

    /// The trusted canonical file `command` runs: an absolute path as given,
    /// or a bare name in the first system directory holding it.
    fn resolve(&self, command: &str) -> Result<PathBuf, String> {
        let path = if Path::new(command).is_absolute() {
            PathBuf::from(command)
        } else if command.contains('/') || command.is_empty() {
            return Err("is neither an absolute path nor a bare name".into());
        } else {
            let dirs = &self.system_dirs;
            dirs.iter()
                .map(|dir| dir.join(command))
                .find(|p| std::fs::symlink_metadata(p).is_ok())
                .ok_or_else(|| format!("was not found in the system directories {dirs:?}"))?
        };
        let canonical = walk(&path, self.trust).ok_or_else(|| {
            format!(
                "resolves through {path:?}, where a directory, symlink or the file is not \
                 root-owned and locked against other writers"
            )
        })?;
        if !self.outside_agent_dirs(&canonical) {
            return Err(format!(
                "resolves to {canonical:?}, inside a directory agents write"
            ));
        }
        Ok(canonical)
    }
}

/// Outcome of checking an agent-supplied command.
#[derive(Debug, PartialEq, Eq)]
pub enum Verdict {
    /// Run this canonical file.
    Allowed(PathBuf),
    /// Not allowlisted, but the user may approve this canonical path.
    NeedsApproval(PathBuf),
    Refused(String),
}

/// Steers the agent away from wrapper commands.
pub const WRAPPER_HINT: &str = "For a server whose URL carries a token, use \
     create_remote_mcp_integration with `{credential:NAME}` in the url path; otherwise \
     call the server's runner (e.g. npx, uvx) directly, without a shell.";

const INSTALL_HINT: &str = "Ask the user to install it system-wide with their package \
     manager (on NixOS, so it appears under /run/current-system/sw/bin), then call it by \
     its bare name.";

/// Checks `command` against the deny-list, location trust, the operator
/// list (called by the entry's own name; a bare entry, or any entry's name
/// in native mode, also resolves in the system directories), then the
/// user-approved list.
pub fn check(
    command: &str,
    args: &[String],
    config: &crate::config::McpConfig,
    approved: &[ApprovedCommand],
    resolver: &Resolver,
) -> Verdict {
    let allowlist = &config.command_allowlist;
    let candidate = match resolver.resolve(command) {
        Ok(candidate) => candidate,
        Err(why) => {
            if let Some(why) = never_allowed(command, Path::new(command), args) {
                return Verdict::Refused(format!(
                    "MCP command '{command}' is refused: {why}. Shells, interpreters and \
                     launchers are never allowed as MCP servers. {WRAPPER_HINT}"
                ));
            }
            return Verdict::Refused(format!(
                "MCP command '{command}' {why}, so it can neither run nor be approved. \
                 {INSTALL_HINT}"
            ));
        }
    };
    if let Some(why) = never_allowed(command, &candidate, args) {
        return Verdict::Refused(format!(
            "MCP command '{command}' (resolved to {candidate:?}) is refused: {why}. Shells, \
             interpreters and launchers are never allowed as MCP servers, even with user \
             approval. {WRAPPER_HINT}"
        ));
    }
    let called = called(command);
    for entry in allowlist {
        let entry_path = Path::new(entry);
        let mut targets = Vec::new();
        if entry_path.is_absolute() {
            targets.extend(std::fs::canonicalize(entry_path).ok());
        }
        if !entry_path.is_absolute() || config.native {
            let name = entry_path.file_name().and_then(OsStr::to_str);
            targets.extend(name.and_then(|n| resolver.resolve(n).ok()));
        }
        if !targets.contains(&candidate) {
            continue;
        }
        if Some(called.as_str()) == entry_path.file_name().and_then(OsStr::to_str) {
            return Verdict::Allowed(candidate);
        }
        return Verdict::Refused(format!(
            "MCP command '{command}' is an alias of allowlisted '{entry}'; \
             call it by that name so auto mode can see what it runs."
        ));
    }
    if approved.iter().any(|a| Path::new(&a.path) == candidate) {
        return Verdict::Allowed(candidate);
    }
    if user_approval_enabled() && candidate.starts_with("/nix/store") {
        return Verdict::Refused(format!(
            "MCP command '{command}' is a direct Nix store path, which anyone can add, so it \
             cannot be offered for approval. {INSTALL_HINT}"
        ));
    }
    if user_approval_enabled() {
        return Verdict::NeedsApproval(candidate);
    }
    Verdict::Refused(format!(
        "MCP command '{command}' (resolved to {candidate:?}) is not in the configured \
         allowlist {allowlist:?}. Use `install_common_integration` for catalog entries, \
         or create_remote_mcp_integration for a server reachable by URL; the operator \
         can add binaries to `[mcp] command_allowlist`."
    ))
}

/// Directories agents can write outside their own workspace: uploads, the
/// temp dir and, in native mode, the runtime user's home.
pub fn shared_agent_writable(native: bool, uploads_dir: Option<&str>) -> Vec<PathBuf> {
    let mut dirs = vec![std::env::temp_dir()];
    dirs.extend(uploads_dir.map(PathBuf::from));
    if native {
        dirs.extend(std::env::var_os("HOME").map(PathBuf::from));
    }
    dirs
}

/// The user-approved paths; unreadable or absent settings read as none.
pub async fn load(pool: &SqlitePool) -> Result<Vec<ApprovedCommand>, sqlx::Error> {
    let raw = crate::db::get_setting(pool, SETTING_KEY).await?;
    Ok(raw
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default())
}

/// Adds `path` (idempotent); returns whether it was new.
pub async fn add(pool: &SqlitePool, path: &str) -> Result<bool, sqlx::Error> {
    edit(pool, |entries| {
        if entries.iter().any(|e| e.path == path) {
            return false;
        }
        entries.push(ApprovedCommand {
            path: path.to_string(),
            added_at: chrono::Utc::now().timestamp(),
        });
        true
    })
    .await
}

/// Removes `path`; returns whether it was present.
pub async fn remove(pool: &SqlitePool, path: &str) -> Result<bool, sqlx::Error> {
    edit(pool, |entries| {
        let before = entries.len();
        entries.retain(|e| e.path != path);
        entries.len() != before
    })
    .await
}

async fn edit(
    pool: &SqlitePool,
    change: impl FnOnce(&mut Vec<ApprovedCommand>) -> bool,
) -> Result<bool, sqlx::Error> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let raw: Option<String> = sqlx::query_scalar("SELECT value FROM settings WHERE key = ?")
        .bind(SETTING_KEY)
        .fetch_optional(&mut *tx)
        .await?;
    let mut entries: Vec<ApprovedCommand> = raw
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default();
    if !change(&mut entries) {
        return Ok(false);
    }
    let value = serde_json::to_string(&entries).unwrap_or_else(|_| "[]".into());
    sqlx::query("INSERT OR REPLACE INTO settings (key, value) VALUES (?, ?)")
        .bind(SETTING_KEY)
        .bind(value)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;

    fn fake_bin(dir: &Path, name: &str) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, "#!/bin/false\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::canonicalize(path).unwrap()
    }

    fn config(entries: &[&str], native: bool) -> crate::config::McpConfig {
        crate::config::McpConfig {
            command_allowlist: entries.iter().map(|e| e.to_string()).collect(),
            native,
            ..Default::default()
        }
    }

    /// Everything trusted except paths under a dir named `agent-home`.
    fn not_agent_home(path: &Path) -> bool {
        !path.components().any(|c| c.as_os_str() == "agent-home")
    }

    fn sys(dirs: &[&Path]) -> Resolver {
        Resolver {
            system_dirs: dirs.iter().map(|d| d.to_path_buf()).collect(),
            agent_writable: Vec::new(),
            trust: not_agent_home,
        }
    }

    #[test]
    fn bare_names_resolve_only_in_system_dirs_never_path() {
        let root = tempfile::tempdir().unwrap();
        let system = root.path().join("sys");
        let home_bin = root.path().join("agent-home/.local/bin");
        std::fs::create_dir_all(&system).unwrap();
        std::fs::create_dir_all(&home_bin).unwrap();
        let real = fake_bin(&system, "npx");
        let other = fake_bin(&system, "mcp-tool");
        std::os::unix::fs::symlink(&other, home_bin.join("npx")).unwrap();
        let defaults = config(&["/usr/bin/npx"], true);
        assert_eq!(
            check("npx", &[], &defaults, &[], &sys(&[&system])),
            Verdict::Allowed(real)
        );
        let path_first = sys(&[&home_bin, &system]);
        let verdict = check("npx", &[], &defaults, &[], &path_first);
        assert!(matches!(verdict, Verdict::Refused(_)), "{verdict:?}");
    }

    #[test]
    fn a_planted_link_to_a_trusted_binary_is_refused() {
        let root = tempfile::tempdir().unwrap();
        let system = root.path().join("sys");
        let home = root.path().join("agent-home");
        std::fs::create_dir_all(&system).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        let real = fake_bin(&system, "mcp-tool");
        let link = home.join("npx");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let approved = [ApprovedCommand {
            path: real.to_str().unwrap().into(),
            added_at: 0,
        }];
        let list = config(&["npx"], true);
        let verdict = check(
            link.to_str().unwrap(),
            &[],
            &list,
            &approved,
            &sys(&[&system]),
        );
        assert!(matches!(verdict, Verdict::Refused(_)), "{verdict:?}");
        assert_eq!(
            check(
                real.to_str().unwrap(),
                &[],
                &list,
                &approved,
                &sys(&[&system])
            ),
            Verdict::Allowed(real)
        );
    }

    #[test]
    fn a_trusted_dir_linking_into_an_untrusted_one_is_refused() {
        let root = tempfile::tempdir().unwrap();
        let system = root.path().join("sys");
        let home = root.path().join("agent-home");
        std::fs::create_dir_all(&system).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        let planted = fake_bin(&home, "mcp-tool");
        std::os::unix::fs::symlink(&planted, system.join("mcp-tool")).unwrap();
        let verdict = check("mcp-tool", &[], &config(&[], false), &[], &sys(&[&system]));
        assert!(matches!(verdict, Verdict::Refused(_)), "{verdict:?}");
    }

    #[test]
    fn real_ownership_rejects_user_owned_files() {
        let dir = tempfile::tempdir().unwrap();
        let bin = fake_bin(dir.path(), "mcp-tool");
        assert!(!trusted(&bin));
        let resolver = Resolver::system(Vec::new());
        let verdict = check(
            bin.to_str().unwrap(),
            &[],
            &config(&[], false),
            &[],
            &resolver,
        );
        assert!(matches!(verdict, Verdict::Refused(_)), "{verdict:?}");
    }

    #[test]
    fn direct_nix_store_paths_are_never_offered_for_approval() {
        let resolver = Resolver {
            system_dirs: Vec::new(),
            agent_writable: Vec::new(),
            trust: |_| true,
        };
        let Some(store_bin) = std::fs::read_dir("/nix/store").ok().and_then(|entries| {
            entries
                .filter_map(|e| e.ok())
                .map(|e| e.path().join("bin/cmp"))
                .find(|p| p.is_file())
        }) else {
            return;
        };
        let rel = store_bin
            .strip_prefix("/nix/store")
            .unwrap()
            .display()
            .to_string();
        for spelled in [
            store_bin.display().to_string(),
            format!("/nix//store/{rel}"),
            format!("/nix/var/../store/{rel}"),
        ] {
            let verdict = check(&spelled, &[], &config(&[], false), &[], &resolver);
            if user_approval_enabled() {
                assert!(
                    matches!(&verdict, Verdict::Refused(m) if m.contains("Nix store")),
                    "{spelled}: {verdict:?}"
                );
            }
        }
    }

    #[test]
    fn allowlisted_name_linked_to_a_shell_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let bash = fake_bin(dir.path(), "bash");
        std::os::unix::fs::symlink(&bash, dir.path().join("npx")).unwrap();
        let verdict = check(
            "npx",
            &[],
            &config(&["npx"], true),
            &[],
            &sys(&[dir.path()]),
        );
        assert!(matches!(verdict, Verdict::Refused(m) if m.contains("never allowed")));
    }

    #[test]
    fn interpreters_are_refused_whatever_the_arguments() {
        let dir = tempfile::tempdir().unwrap();
        for name in [
            "sh",
            "bash",
            ".bash-wrapped",
            "python3.12",
            "python3.12m",
            "python",
            "node24",
            "nodejs",
            "perl5.38",
            "awk",
            "find",
            "timeout",
            "setsid",
            "nice",
            "nsenter",
            "unshare",
            "pwsh",
            "osascript",
            "ld-linux-x86-64.so.2",
            "coreutils",
            "env",
            "stdbuf",
            "time",
            "flock",
            "bwrap",
            "socat",
            "docker",
            "nix-store",
            "ipython3",
        ] {
            let bin = fake_bin(dir.path(), name);
            let approved = [ApprovedCommand {
                path: bin.to_str().unwrap().into(),
                added_at: 0,
            }];
            let verdict = check(
                bin.to_str().unwrap(),
                &["server.js".to_string()],
                &config(&[], false),
                &approved,
                &sys(&[]),
            );
            assert!(
                matches!(&verdict, Verdict::Refused(m) if m.contains("create_remote_mcp_integration")),
                "{name}: {verdict:?}"
            );
        }
    }

    #[test]
    fn runner_inline_shell_flags_and_launcher_packages_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let npx = fake_bin(dir.path(), "npx");
        let resolver = sys(&[dir.path()]);
        let list = config(&["npx"], false);
        for args in [
            vec!["-c", "sh"],
            vec!["-cecho"],
            vec!["--call=sh"],
            vec!["-y", "node"],
            vec!["bash"],
        ] {
            let args: Vec<String> = args.into_iter().map(String::from).collect();
            assert!(
                matches!(
                    check("npx", &args, &list, &[], &resolver),
                    Verdict::Refused(_)
                ),
                "{args:?}"
            );
        }
        let ok = ["-y".to_string(), "@scope/server-slack".to_string()];
        assert_eq!(
            check("npx", &ok, &list, &[], &resolver),
            Verdict::Allowed(npx)
        );
    }

    #[test]
    fn unlisted_binary_needs_approval_only_without_hosted() {
        let dir = tempfile::tempdir().unwrap();
        let tool = fake_bin(dir.path(), "mcp-server");
        let verdict = check(
            tool.to_str().unwrap(),
            &[],
            &config(&[], false),
            &[],
            &sys(&[]),
        );
        if user_approval_enabled() {
            assert_eq!(verdict, Verdict::NeedsApproval(tool));
        } else {
            assert!(
                matches!(verdict, Verdict::Refused(m) if m.contains("create_remote_mcp_integration"))
            );
        }
    }

    #[tokio::test]
    async fn approved_list_round_trips_through_settings() {
        let options = sqlx::sqlite::SqliteConnectOptions::new()
            .filename(":memory:")
            .create_if_missing(true);
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await
            .unwrap();
        crate::db::run_migrations(&pool).await.unwrap();
        assert!(add(&pool, "/opt/a").await.unwrap());
        assert!(!add(&pool, "/opt/a").await.unwrap());
        assert!(add(&pool, "/opt/b").await.unwrap());
        let paths: Vec<String> = load(&pool)
            .await
            .unwrap()
            .into_iter()
            .map(|e| e.path)
            .collect();
        assert_eq!(paths, ["/opt/a", "/opt/b"]);
        assert!(remove(&pool, "/opt/a").await.unwrap());
        assert!(!remove(&pool, "/opt/a").await.unwrap());
        assert_eq!(load(&pool).await.unwrap().len(), 1);
    }
}
