//! `run_oneshot` — sandboxed command execution; the single enforcement point
//! for the agent-process boundary (`bash::exec` + watcher poll loop).
//!
//! Owns: sandbox-exec/Landlock, namespace join or `runuser` drop, secret scrub (else
//! `printenv SATURN_CREDENTIALS__KEY` leaks), process-group kill (`kill_on_drop`
//! alone orphans grandchildren). Not owned: path validation, output decoding/wrapping.

use super::sandbox::{self, SandboxPolicy};
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;
use tokio::process::Command;

/// Scrubs Saturn env, forwarding only the safe list (see `tools::sandbox`).
fn apply_safe_env(cmd: &mut Command) {
    sandbox::apply_safe_env(cmd, sandbox::SAFE_ENV_FORWARD_ONESHOT);
}

/// Inputs to a single sandboxed command run.
pub struct OneshotOpts<'a> {
    /// Shell command, run via `bash -c` — poll_commands/bash tool rely on bashisms.
    pub command: &'a str,
    /// Hard wall-clock cap; on timeout, drop kills the leader and group-kills the tree.
    pub timeout: Duration,
    /// Working directory; caller must validate against sandbox/protected-path rules first.
    pub working_dir: Option<&'a Path>,
    /// When `enabled`, drives sandbox-exec (macOS) / Landlock pre_exec (Linux).
    pub sandbox: &'a SandboxPolicy,
    /// If set, wrap in `runuser -u <user>` so the child drops to that UID.
    pub run_as_user: Option<&'a str>,
    /// If set, join the agent's persistent user namespace instead — the agent is
    /// uid 0 in there, so `run_as_user` is redundant and ignored.
    pub agent_ns: Option<&'a super::agent_ns::AgentNs>,
    /// Env vars added *after* the safe-env scrub — intentional caller injects.
    pub extra_env: &'a [(&'a str, &'a str)],
    /// Bytes piped to stdin then closed (EOF); `None` inherits stdin, avoiding argv leak.
    pub stdin: Option<&'a [u8]>,
}

/// Result of a spawn-and-wait; raw bytes — caller decides encoding/truncation.
pub struct OneshotOutput {
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub exit_code: i32,
}

#[derive(thiserror::Error, Debug)]
pub enum OneshotError {
    #[error("Failed to spawn command: {0}")]
    Spawn(std::io::Error),
    #[error("Command timed out after {0:?}")]
    Timeout(Duration),
    #[error("I/O error during wait: {0}")]
    Wait(std::io::Error),
}

/// RAII group-killer: SIGKILLs the process group on drop unless disarmed, reaping every
/// descendant. Disarmed after a clean wait (avoids signaling a reused pid); intentional
/// backgrounding survives.
#[cfg(unix)]
struct GroupKill {
    pgid: i32,
    armed: bool,
}

#[cfg(unix)]
impl GroupKill {
    fn new(leader_pid: u32) -> Self {
        Self {
            pgid: leader_pid as i32,
            armed: true,
        }
    }
    fn disarm(&mut self) {
        self.armed = false;
    }
}

#[cfg(unix)]
impl Drop for GroupKill {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        // Negative pid targets the whole group; ESRCH no-op if already gone.
        // SAFETY: `kill` is async-signal-safe; only state is our own pgid.
        unsafe {
            libc::kill(-self.pgid, libc::SIGKILL);
        }
    }
}

/// Namespace join, else uid drop, else a bare shell. Split out so the choice is
/// assertable without spawning.
#[cfg(not(target_os = "macos"))]
fn build_command(opts: &OneshotOpts<'_>) -> Command {
    let mut cmd = select_command(opts);
    // The namespace path carries cwd inside the chroot (`env --chdir`); a parent
    // chdir would resolve against the host root and be discarded by chroot.
    if let (Some(dir), None) = (opts.working_dir, opts.agent_ns) {
        cmd.current_dir(dir);
    }
    cmd
}

#[cfg(not(target_os = "macos"))]
fn select_command(opts: &OneshotOpts<'_>) -> Command {
    if let Some(ns) = opts.agent_ns {
        let argv = ns.argv(opts.command, opts.working_dir);
        let mut c = Command::new(&argv[0]);
        c.args(&argv[1..]);
        c
    } else if let Some(user) = opts.run_as_user {
        let mut c = Command::new("runuser");
        c.arg("-u")
            .arg(user)
            .arg("--")
            .arg("bash")
            .arg("-c")
            .arg(opts.command);
        c
    } else {
        let mut c = Command::new("bash");
        c.arg("-c").arg(opts.command);
        c
    }
}

/// Spawn a shell command with the full sandbox stack and collect its output.
pub async fn run_oneshot(opts: OneshotOpts<'_>) -> Result<OneshotOutput, OneshotError> {
    // Namespace join, uid drop, or a bare shell; macOS adds sandbox-exec.
    #[cfg(target_os = "macos")]
    let mut cmd = if opts.sandbox.enabled {
        let dir_str = opts.working_dir.and_then(|p| p.to_str());
        let profile = sandbox::generate_seatbelt_profile(opts.sandbox, dir_str);
        let mut c = Command::new("/usr/bin/sandbox-exec");
        c.arg("-p")
            .arg(&profile)
            .arg("bash")
            .arg("-c")
            .arg(opts.command);
        c
    } else if let Some(user) = opts.run_as_user {
        let mut c = Command::new("runuser");
        c.arg("-u")
            .arg(user)
            .arg("--")
            .arg("bash")
            .arg("-c")
            .arg(opts.command);
        c
    } else {
        let mut c = Command::new("bash");
        c.arg("-c").arg(opts.command);
        c
    };

    #[cfg(not(target_os = "macos"))]
    let mut cmd = build_command(&opts);

    #[cfg(target_os = "macos")]
    if let Some(dir) = opts.working_dir {
        cmd.current_dir(dir);
    }

    apply_safe_env(&mut cmd);

    for (key, val) in opts.extra_env {
        cmd.env(*key, *val);
    }

    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());
    if opts.stdin.is_some() {
        cmd.stdin(Stdio::piped());
    }
    cmd.kill_on_drop(true);

    // Own process group so timeout reaps the WHOLE tree; else grandchildren orphan to init.
    #[cfg(unix)]
    cmd.process_group(0);

    // Landlock applies in the forked child pre-exec; closure owns its clone.
    #[cfg(target_os = "linux")]
    {
        if opts.sandbox.enabled {
            let policy = opts.sandbox.clone();
            unsafe {
                cmd.pre_exec(move || {
                    sandbox::apply_landlock(&policy).map_err(std::io::Error::other)
                });
            }
        }
    }

    let mut child = cmd.spawn().map_err(OneshotError::Spawn)?;

    // Arm the group-killer (pgid == leader pid) for mid-flight drops.
    #[cfg(unix)]
    let mut group_kill = child.id().map(GroupKill::new);

    // Feeds stdin from a detached task, avoiding deadlock if the child fills stdout first;
    // EPIPE fails the write silently.
    if let Some(input) = opts.stdin {
        if let Some(mut sin) = child.stdin.take() {
            let buf = input.to_vec();
            tokio::spawn(async move {
                use tokio::io::AsyncWriteExt;
                let _ = sin.write_all(&buf).await;
                let _ = sin.shutdown().await;
            });
        }
    }

    let result = tokio::time::timeout(opts.timeout, child.wait_with_output()).await;

    // Clean wait: skip group-kill of a possibly-reused pid; backgrounding survives intact.
    #[cfg(unix)]
    if matches!(result, Ok(Ok(_))) {
        if let Some(g) = group_kill.as_mut() {
            g.disarm();
        }
    }

    match result {
        Ok(Ok(out)) => Ok(OneshotOutput {
            stdout: out.stdout,
            stderr: out.stderr,
            exit_code: out.status.code().unwrap_or(-1),
        }),
        Ok(Err(e)) => Err(OneshotError::Wait(e)),
        Err(_) => Err(OneshotError::Timeout(opts.timeout)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn disabled_policy() -> SandboxPolicy {
        SandboxPolicy {
            enabled: false,
            allowed_roots: Vec::new(),
        }
    }

    /// Saturn secrets must never leak via env inheritance; canary SATURN_* stays invisible.
    #[tokio::test]
    async fn safe_env_strips_ams_secrets() {
        let var = "SATURN_LEAK_CANARY_ONESHOT_TEST";
        // SAFETY: single setter / single reader, distinctive name.
        unsafe {
            std::env::set_var(var, "should-not-leak");
        }

        let mut cmd = Command::new("printenv");
        apply_safe_env(&mut cmd);
        cmd.arg(var);
        let out = cmd.output().await.expect("printenv spawn");

        unsafe {
            std::env::remove_var(var);
        }

        // `printenv VAR` exits 0 if the var exists, 1 if it doesn't.
        assert!(
            !out.status.success(),
            "{} leaked into spawned shell env: stdout={}",
            var,
            String::from_utf8_lossy(&out.stdout)
        );
    }

    /// Counter-test: PATH must still cross the boundary.
    #[tokio::test]
    async fn safe_env_preserves_path() {
        let mut cmd = Command::new("printenv");
        apply_safe_env(&mut cmd);
        cmd.arg("PATH");
        let out = cmd.output().await.expect("printenv spawn");

        assert!(out.status.success(), "PATH was stripped");
        let path = String::from_utf8_lossy(&out.stdout);
        assert!(!path.trim().is_empty(), "PATH was empty");
    }

    #[cfg(not(target_os = "macos"))]
    fn opts_for<'a>(
        sandbox: &'a SandboxPolicy,
        user: Option<&'a str>,
        ns: Option<&'a crate::tools::agent_ns::AgentNs>,
        working_dir: Option<&'a std::path::Path>,
    ) -> OneshotOpts<'a> {
        OneshotOpts {
            command: "echo hi",
            timeout: Duration::from_secs(5),
            working_dir,
            sandbox,
            run_as_user: user,
            agent_ns: ns,
            stdin: None,
            extra_env: &[],
        }
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn namespace_wins_over_uid_drop() {
        let policy = disabled_policy();
        let ns =
            crate::tools::agent_ns::AgentNs::for_test(42, "/data/agentroot/merged", Some("/home"));
        // Both configured: the namespace must win, or agents silently lose root
        // while the runuser path quietly claims to be sandboxing them.
        let cmd = build_command(&opts_for(&policy, Some("agent"), Some(&ns), None));
        assert_eq!(cmd.as_std().get_program(), "nsenter");
        let args: Vec<_> = cmd.as_std().get_args().collect();
        assert!(args.iter().any(|a| *a == "--user=/proc/42/ns/user"));
        assert!(!args.iter().any(|a| *a == "runuser"));
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn without_an_anchor_the_command_drops_to_runuser_never_bare_root() {
        let policy = disabled_policy();
        let ns = crate::tools::agent_ns::AgentNs::load(
            std::path::Path::new("/nonexistent/anchor.pid"),
            std::path::Path::new("/data/agentroot/merged"),
            None,
        );
        assert!(ns.is_none(), "a missing pid file must yield no namespace");
        let cmd = build_command(&opts_for(&policy, Some("agent"), None, None));
        assert_eq!(cmd.as_std().get_program(), "runuser");

        // Without a configured user either, a bare shell is the only option.
        let cmd = build_command(&opts_for(&policy, None, None, None));
        assert_eq!(cmd.as_std().get_program(), "bash");
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn namespace_path_does_not_set_a_parent_cwd() {
        let policy = disabled_policy();
        let ns = crate::tools::agent_ns::AgentNs::for_test(42, "/data/agentroot/merged", None);
        let dir = std::path::Path::new("/data/workspace/a1");
        // A parent chdir resolves against the host root and chroot discards it;
        // the cwd has to ride inside the argv instead.
        let opts = opts_for(&policy, None, Some(&ns), Some(dir));
        let cmd = build_command(&opts);
        assert!(cmd.as_std().get_current_dir().is_none());
        assert!(cmd
            .as_std()
            .get_args()
            .any(|a| a == "--chdir=/data/workspace/a1"));
    }

    #[tokio::test]
    async fn run_oneshot_round_trips_stdout_and_exit_code() {
        let policy = disabled_policy();
        let out = run_oneshot(OneshotOpts {
            command: "printf 'hello'",
            timeout: Duration::from_secs(5),
            working_dir: None,
            sandbox: &policy,
            run_as_user: None,
            agent_ns: None,
            stdin: None,
            extra_env: &[],
        })
        .await
        .expect("run_oneshot must succeed");
        assert_eq!(out.exit_code, 0);
        assert_eq!(out.stdout, b"hello");
        assert!(out.stderr.is_empty());
    }

    #[tokio::test]
    async fn run_oneshot_propagates_extra_env() {
        let policy = disabled_policy();
        let out = run_oneshot(OneshotOpts {
            command: "printenv ONESHOT_TEST_VAR",
            timeout: Duration::from_secs(5),
            working_dir: None,
            sandbox: &policy,
            run_as_user: None,
            agent_ns: None,
            stdin: None,
            extra_env: &[("ONESHOT_TEST_VAR", "wired-in")],
        })
        .await
        .expect("run_oneshot must succeed");
        assert_eq!(out.exit_code, 0);
        assert_eq!(out.stdout, b"wired-in\n");
    }

    #[tokio::test]
    async fn run_oneshot_pipes_stdin_to_child() {
        // stdin bytes must round-trip and EOF must arrive (so `cat` exits).
        let policy = disabled_policy();
        let body = b"{\"result\":[{\"update_id\":42}]}";
        let out = run_oneshot(OneshotOpts {
            command: "cat",
            timeout: Duration::from_secs(5),
            working_dir: None,
            sandbox: &policy,
            run_as_user: None,
            agent_ns: None,
            extra_env: &[],
            stdin: Some(body),
        })
        .await
        .expect("run_oneshot must succeed");
        assert_eq!(out.exit_code, 0);
        assert_eq!(out.stdout, body);
    }

    #[tokio::test]
    async fn run_oneshot_kills_child_on_timeout() {
        let policy = disabled_policy();
        let start = std::time::Instant::now();
        let result = run_oneshot(OneshotOpts {
            command: "sleep 30",
            timeout: Duration::from_millis(200),
            working_dir: None,
            sandbox: &policy,
            run_as_user: None,
            agent_ns: None,
            stdin: None,
            extra_env: &[],
        })
        .await;
        let elapsed = start.elapsed();
        assert!(matches!(result, Err(OneshotError::Timeout(_))));
        // Should return roughly when the timeout fires, not after sleep 30.
        assert!(
            elapsed < Duration::from_secs(2),
            "timeout did not preempt the sleep: {:?}",
            elapsed
        );
    }

    /// bash forks its children, and `kill_on_drop` SIGKILLs only the leader —
    /// the group-kill must also reap the grandchild (orphan-leak regression).
    #[cfg(unix)]
    #[tokio::test]
    async fn run_oneshot_group_kill_reaps_grandchild_on_timeout() {
        let policy = disabled_policy();
        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("gc.pid");
        // Background a grandchild, record its pid, block so timeout fires.
        let command = format!("sleep 30 & echo $! > {}; wait", pidfile.display());
        let result = run_oneshot(OneshotOpts {
            command: &command,
            timeout: Duration::from_millis(300),
            working_dir: None,
            sandbox: &policy,
            run_as_user: None,
            agent_ns: None,
            stdin: None,
            extra_env: &[],
        })
        .await;
        assert!(matches!(result, Err(OneshotError::Timeout(_))));

        let pid: i32 = std::fs::read_to_string(&pidfile)
            .expect("grandchild must have recorded its pid before the timeout")
            .trim()
            .parse()
            .expect("pid parses");

        // kill(pid,0) probes existence (nonzero=gone); polls since reap-by-init is async.
        let mut alive = true;
        for _ in 0..150 {
            if unsafe { libc::kill(pid, 0) } != 0 {
                alive = false;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(
            !alive,
            "grandchild pid {} survived the group-kill (orphan leak)",
            pid
        );
    }

    /// Must run under `bash -c`, not `sh -c` (dash lacks `${VAR:N:M}`); regression guard.
    #[tokio::test]
    async fn run_oneshot_supports_bash_substring_expansion() {
        let policy = disabled_policy();
        let out = run_oneshot(OneshotOpts {
            command: "RESP=abcdefghij; printf '%s' \"${RESP:0:5}\"",
            timeout: Duration::from_secs(5),
            working_dir: None,
            sandbox: &policy,
            run_as_user: None,
            agent_ns: None,
            stdin: None,
            extra_env: &[],
        })
        .await
        .expect("run_oneshot must succeed");
        assert_eq!(
            out.exit_code,
            0,
            "stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(out.stdout, b"abcde");
    }

    /// Second bash-only canary (`[[ ... ]]`) on the bash-vs-sh contract.
    #[tokio::test]
    async fn run_oneshot_supports_bash_double_bracket_test() {
        let policy = disabled_policy();
        let out = run_oneshot(OneshotOpts {
            command: "if [[ 'foo' == 'foo' ]]; then printf 'match'; fi",
            timeout: Duration::from_secs(5),
            working_dir: None,
            sandbox: &policy,
            run_as_user: None,
            agent_ns: None,
            stdin: None,
            extra_env: &[],
        })
        .await
        .expect("run_oneshot must succeed");
        assert_eq!(
            out.exit_code,
            0,
            "stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(out.stdout, b"match");
    }

    #[tokio::test]
    async fn run_oneshot_scrubs_ams_secrets_end_to_end() {
        let var = "SATURN_LEAK_CANARY_ONESHOT_E2E";
        unsafe {
            std::env::set_var(var, "should-not-leak");
        }

        let policy = disabled_policy();
        let out = run_oneshot(OneshotOpts {
            command: &format!("printenv {} || echo MISSING", var),
            timeout: Duration::from_secs(5),
            working_dir: None,
            sandbox: &policy,
            run_as_user: None,
            agent_ns: None,
            stdin: None,
            extra_env: &[],
        })
        .await
        .expect("spawn ok");

        unsafe {
            std::env::remove_var(var);
        }

        assert_eq!(out.stdout, b"MISSING\n");
    }
}
