//! Enter the agent's persistent user namespace, where it is uid 0.
//!
//! The guest boot forks an anchor process that holds a user+mount namespace with
//! an overlay root the agent owns; commands join it via `nsenter`. Inside, the
//! agent is root and installs packages freely, while the kernel denies it any
//! capability in the parent namespace — PID 1's environ and `/data/state` stay
//! unreadable. No setuid binary participates, so a macOS host's caller-relative
//! rootfs ownership cannot break it; the join itself is Linux-only, matching the
//! guest the runtime always ships in.

use std::path::{Path, PathBuf};

/// A live agent namespace: the anchor holding it open, and the overlay root to
/// chroot into once joined.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentNs {
    anchor_pid: i32,
    root: PathBuf,
    home: Option<PathBuf>,
}

impl AgentNs {
    /// Read the anchor pid from `pid_file`; `None` if absent, unparseable, or the
    /// anchor is gone (a stale file must not silently downgrade to running the
    /// command outside the namespace).
    pub fn load(pid_file: &Path, root: &Path, home: Option<&Path>) -> Option<Self> {
        let pid: i32 = std::fs::read_to_string(pid_file)
            .ok()?
            .trim()
            .parse()
            .ok()?;
        if !plausible_anchor_pid(pid) {
            return None;
        }
        // A dead anchor whose pid got recycled would otherwise be joined blind.
        // The replacement lives in our own user namespace; the anchor never does.
        let theirs = std::fs::read_link(format!("/proc/{pid}/ns/user")).ok()?;
        let ours = std::fs::read_link("/proc/self/ns/user").ok()?;
        if theirs == ours {
            return None;
        }
        Some(Self {
            anchor_pid: pid,
            root: root.to_path_buf(),
            home: home.map(Path::to_path_buf),
        })
    }

    /// Construct without a live anchor, so the join path is assertable.
    #[cfg(test)]
    pub(crate) fn for_test(anchor_pid: i32, root: &str, home: Option<&str>) -> Self {
        Self {
            anchor_pid,
            root: PathBuf::from(root),
            home: home.map(PathBuf::from),
        }
    }

    /// argv that joins the namespace and runs `command` under bash.
    ///
    /// `--setuid 0 --setgid 0` is mandatory: without it the joining process keeps
    /// its outer uid, which is unmapped inside and lands it on the overflow id
    /// with no ownership of anything.
    pub fn argv(&self, command: &str, working_dir: Option<&Path>) -> Vec<String> {
        let pid = self.anchor_pid;
        let mut argv = vec![
            "nsenter".to_string(),
            format!("--user=/proc/{pid}/ns/user"),
            format!("--mount=/proc/{pid}/ns/mnt"),
            "--setuid".to_string(),
            "0".to_string(),
            "--setgid".to_string(),
            "0".to_string(),
            "--".to_string(),
            "chroot".to_string(),
            self.root.display().to_string(),
        ];
        // cwd and HOME are set inside the chroot, not by the parent: the parent's
        // chdir would resolve against the host root and be discarded by chroot,
        // and nsenter (unlike runuser) forwards the runtime's own HOME, which
        // would hide the agent's .gitconfig and its git credential helper.
        let chdir = working_dir.and_then(|d| d.to_str());
        if chdir.is_some() || self.home.is_some() {
            argv.push("env".to_string());
            if let Some(dir) = chdir {
                argv.push(format!("--chdir={dir}"));
            }
            if let Some(home) = self.home.as_ref().and_then(|h| h.to_str()) {
                argv.push(format!("HOME={home}"));
            }
        }
        argv.push("bash".to_string());
        argv.push("-c".to_string());
        argv.push(command.to_string());
        argv
    }
}

/// Resolve the namespace from bash config, re-reading the anchor each call so a
/// restarted anchor is picked up. `None` degrades to the `runuser` path, which is
/// strictly more restrictive — never the other way around.
pub fn from_bash_config(cfg: &crate::config::BashConfig) -> Option<AgentNs> {
    let configured = cfg.namespace_pid_file.as_deref();
    // Both or neither: half a config disables installs, and reading it as
    // "not configured" would swallow the typo that caused it.
    let ns = match (configured, cfg.namespace_root.as_deref()) {
        (Some(pid_file), Some(root)) => {
            let home = cfg.user.as_deref().and_then(agent_home);
            AgentNs::load(Path::new(pid_file), Path::new(root), home.as_deref())
        }
        (None, None) => return None,
        _ => None,
    };
    if ns.is_none() {
        // Configured but absent means agents silently lost package installs,
        // which is otherwise invisible from the runtime side.
        static WARNED: std::sync::Once = std::sync::Once::new();
        WARNED.call_once(|| {
            tracing::warn!(
                pid_file = configured.unwrap_or("<unset>"),
                "agent namespace configured but no live anchor; commands run unprivileged"
            );
        });
    }
    ns
}

/// The anchor is always a forked child, so 1 and below can only be the
/// supervisor's own namespace — where the runtime's secrets live — or nonsense.
fn plausible_anchor_pid(pid: i32) -> bool {
    pid > 1
}

/// Home directory of `user` from the passwd database, memoized per name.
/// Keyed by user, not process-wide: a single slot would pin the first name
/// resolved and cache a transient lookup failure forever.
fn agent_home(user: &str) -> Option<PathBuf> {
    use std::collections::HashMap;
    use std::sync::{OnceLock, RwLock};
    static CACHE: OnceLock<RwLock<HashMap<String, PathBuf>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| RwLock::new(HashMap::new()));
    if let Some(hit) = cache.read().ok().and_then(|m| m.get(user).cloned()) {
        return Some(hit);
    }
    let out = std::process::Command::new("getent")
        .arg("passwd")
        .arg(user)
        .output()
        .ok()?;
    let line = String::from_utf8(out.stdout).ok()?;
    let dir = line.trim_end().split(':').nth(5)?.to_string();
    if dir.is_empty() {
        return None;
    }
    let home = PathBuf::from(dir);
    if let Ok(mut m) = cache.write() {
        m.insert(user.to_string(), home.clone());
    }
    Some(home)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ns() -> AgentNs {
        AgentNs {
            anchor_pid: 42,
            root: PathBuf::from("/data/agentroot/merged"),
            home: None,
        }
    }

    fn ns_with_home() -> AgentNs {
        AgentNs {
            home: Some(PathBuf::from("/data/workspace")),
            ..ns()
        }
    }

    #[test]
    fn argv_joins_both_namespaces_and_becomes_inner_root() {
        let argv = ns().argv("echo hi", None);
        assert_eq!(argv[0], "nsenter");
        // Positional, not `contains`: these must precede `--`, or nsenter reads
        // them as the command to run rather than as its own options.
        let sep = argv.iter().position(|a| a == "--").unwrap();
        let user = argv.iter().position(|a| a == "--user=/proc/42/ns/user");
        let mount = argv.iter().position(|a| a == "--mount=/proc/42/ns/mnt");
        assert!(user.is_some_and(|i| i < sep), "--user must precede --");
        assert!(mount.is_some_and(|i| i < sep), "--mount must precede --");
        // Dropping --setuid/--setgid leaves the joiner on the overflow uid.
        let setuid = argv.iter().position(|a| a == "--setuid").unwrap();
        assert_eq!(argv[setuid + 1], "0");
        let setgid = argv.iter().position(|a| a == "--setgid").unwrap();
        assert_eq!(argv[setgid + 1], "0");
    }

    #[test]
    fn argv_chroots_into_the_overlay_root_before_bash() {
        let argv = ns().argv("echo hi", None);
        let chroot = argv.iter().position(|a| a == "chroot").unwrap();
        assert_eq!(argv[chroot + 1], "/data/agentroot/merged");
        let bash = argv.iter().position(|a| a == "bash").unwrap();
        assert!(chroot < bash, "chroot must precede the shell");
        assert_eq!(argv[bash + 1], "-c");
        assert_eq!(argv[bash + 2], "echo hi");
    }

    #[test]
    fn working_dir_is_applied_inside_the_chroot() {
        let argv = ns().argv("pwd", Some(Path::new("/data/workspace/a1")));
        let chdir = argv
            .iter()
            .position(|a| a == "--chdir=/data/workspace/a1")
            .expect("workdir must ride as env --chdir");
        let chroot = argv.iter().position(|a| a == "chroot").unwrap();
        assert!(chroot < chdir, "chdir must resolve inside the new root");
    }

    #[test]
    fn no_working_dir_or_home_leaves_argv_free_of_env_wrapper() {
        let argv = ns().argv("pwd", None);
        assert!(!argv.iter().any(|a| a == "env"));
    }

    #[test]
    fn home_is_set_inside_the_chroot() {
        // nsenter forwards the runtime's HOME (/root), which would hide the
        // agent's .gitconfig and break git-over-HTTPS auth.
        let argv = ns_with_home().argv("git push", None);
        let home = argv
            .iter()
            .position(|a| a == "HOME=/data/workspace")
            .expect("HOME must be re-pointed at the agent's home");
        let chroot = argv.iter().position(|a| a == "chroot").unwrap();
        let bash = argv.iter().position(|a| a == "bash").unwrap();
        assert!(chroot < home && home < bash);
    }

    #[test]
    fn home_and_working_dir_share_one_env_wrapper() {
        let argv = ns_with_home().argv("pwd", Some(Path::new("/data/workspace/a1")));
        assert_eq!(argv.iter().filter(|a| *a == "env").count(), 1);
        assert!(argv.contains(&"--chdir=/data/workspace/a1".to_string()));
        assert!(argv.contains(&"HOME=/data/workspace".to_string()));
    }

    #[test]
    fn command_is_one_argv_entry_so_shell_metachars_survive() {
        let argv = ns().argv("echo 'a b' && ls | wc -l", None);
        assert!(argv.contains(&"echo 'a b' && ls | wc -l".to_string()));
    }

    #[test]
    fn load_rejects_a_stale_or_bogus_pid_file() {
        let dir = tempfile::tempdir().unwrap();
        let root = Path::new("/data/agentroot/merged");

        let missing = dir.path().join("absent.pid");
        assert_eq!(AgentNs::load(&missing, root, None), None);

        let junk = dir.path().join("junk.pid");
        std::fs::write(&junk, "not-a-pid").unwrap();
        assert_eq!(AgentNs::load(&junk, root, None), None);

        for bogus in ["1", "0", "-1"] {
            let path = dir.path().join(format!("{bogus}.pid"));
            std::fs::write(&path, bogus).unwrap();
            assert_eq!(AgentNs::load(&path, root, None), None, "pid {bogus}");
        }

        // A syntactically valid but dead pid must not yield a namespace.
        let dead = dir.path().join("dead.pid");
        std::fs::write(&dead, "4194304").unwrap();
        assert_eq!(AgentNs::load(&dead, root, None), None);
    }

    #[test]
    fn only_forked_child_pids_are_plausible_anchors() {
        // Pinned separately from `load`: pid 1 is live and in another userns, so
        // the liveness checks pass it and only this bound rejects it.
        assert!(!plausible_anchor_pid(1), "pid 1 is the supervisor");
        assert!(!plausible_anchor_pid(0));
        assert!(!plausible_anchor_pid(-1));
        assert!(plausible_anchor_pid(2));
    }

    #[test]
    fn from_bash_config_needs_both_namespace_paths() {
        let mut cfg = crate::config::BashConfig::default();
        assert!(from_bash_config(&cfg).is_none());
        // Half-configured is a typo, not an opt-out: still no namespace, and
        // it must not be mistaken for "namespace never requested".
        cfg.namespace_pid_file = Some("/nonexistent/anchor.pid".into());
        assert!(from_bash_config(&cfg).is_none(), "root alone is missing");
        cfg.namespace_pid_file = None;
        cfg.namespace_root = Some("/data/agentroot/merged".into());
        assert!(
            from_bash_config(&cfg).is_none(),
            "pid file alone is missing"
        );
        cfg.namespace_pid_file = Some("/nonexistent/anchor.pid".into());
        // Both set but no anchor: still no namespace, so bash drops to runuser.
        assert!(from_bash_config(&cfg).is_none());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn agent_home_reads_the_passwd_database() {
        // `root` is the one account guaranteed present wherever this runs; a
        // silently-None resolver would strip HOME from every namespaced command.
        assert_eq!(agent_home("root"), Some(PathBuf::from("/root")));
        assert_eq!(agent_home("nosuchuser-saturn"), None);
    }

    #[test]
    fn load_rejects_a_pid_sharing_our_own_user_namespace() {
        // Our own pid stands in for a recycled one: same userns as the reader,
        // so it cannot be the anchor and must not be joined.
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("ns.pid");
        std::fs::write(&pid_file, format!("{}\n", std::process::id())).unwrap();
        assert_eq!(
            AgentNs::load(&pid_file, Path::new("/data/agentroot/merged"), None),
            None
        );
    }
}
