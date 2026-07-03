//! `run_oneshot` — sandboxed command execution; the single enforcement point
//! for the agent-process boundary (`bash::exec` + watcher poll loop).
//!
//! Owns: sandbox-exec/Landlock, `runuser` privilege drop, secret scrub (else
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

/// Spawn a shell command with the full sandbox stack and collect its output.
pub async fn run_oneshot(opts: OneshotOpts<'_>) -> Result<OneshotOutput, OneshotError> {
    // Three flavors: sandbox-exec (macOS+sandbox), runuser, or bare bash -c.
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
    let mut cmd = if let Some(user) = opts.run_as_user {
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

    #[tokio::test]
    async fn run_oneshot_round_trips_stdout_and_exit_code() {
        let policy = disabled_policy();
        let out = run_oneshot(OneshotOpts {
            command: "printf 'hello'",
            timeout: Duration::from_secs(5),
            working_dir: None,
            sandbox: &policy,
            run_as_user: None,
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
