//! `run_oneshot` — sandboxed run-and-collect command execution.
//!
//! Single point of enforcement for the agent-process boundary, used by:
//! - **`bash::exec`** (agent-facing tool) — wraps the result in
//!   `ToolResult`, adds GitHub env injection, applies macOS-warning
//!   filter + 50K stdout truncation.
//! - **Watcher poll loop** — uses raw bytes to write the 4KB-inline +
//!   overflow-file split; treats non-empty stdout on exit 0 as a "fire"
//!   signal.
//!
//! Sandbox responsibilities owned here (i.e., a caller cannot accidentally
//! skip them):
//! - macOS sandbox-exec wrap when `SandboxPolicy.enabled`.
//! - Linux Landlock `pre_exec` hook when `SandboxPolicy.enabled`.
//! - `runuser` privilege drop when caller passes `run_as_user`.
//! - **Saturn process secret scrub** via `apply_safe_env` — without this an
//!   agent's command could `printenv SATURN_CREDENTIALS__KEY` and exfiltrate
//!   the encryption key for stored integration credentials. Both callers
//!   route through here so the env-scrub test guards both surfaces.
//! - Process-group isolation + group-kill so a timeout/cancel reaps the
//!   command's WHOLE tree, not just the leader. `kill_on_drop` alone SIGKILLs
//!   only the direct child (`bash`); a forked grandchild (`curl` in a `bash -c
//!   'curl | jq'` poll pipeline) would orphan to init and run on. Each run is
//!   its own process group; on timeout/drop the group is `killpg`'d.
//!
//! NOT owned here (caller's call):
//! - Path validation against `SandboxPolicy::validate_path` /
//!   `ProtectedPaths::is_protected` — `protected_paths` is a tool-only
//!   concept; watchers run inside the agent's already-isolated workspace.
//! - Output decoding / truncation / `ToolResult` wrapping.

use super::sandbox::{self, SandboxPolicy};
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;
use tokio::process::Command;

/// Local alias keeping the historical "scrub Saturn env, forward only the safe
/// list" surface inside this module. The actual implementation +
/// `SAFE_ENV_FORWARD_ONESHOT` list lives in `tools::sandbox` so the MCP
/// supervisor can share the same machinery.
fn apply_safe_env(cmd: &mut Command) {
    sandbox::apply_safe_env(cmd, sandbox::SAFE_ENV_FORWARD_ONESHOT);
}

/// Inputs to a single sandboxed command run.
pub struct OneshotOpts<'a> {
    /// The shell command line. Always run via `bash -c <command>`. The full
    /// bashism set is available — `[[ ... ]]`, `${VAR:N:M}`, arrays, process
    /// substitution — which is what agents authoring catalog poll_commands and
    /// `bash` tool calls expect. POSIX sh is a subset of bash so portable
    /// scripts keep working.
    pub command: &'a str,
    /// Hard wall-clock cap on the run. On timeout the child future is dropped,
    /// which `kill_on_drop`s the leader and group-kills the rest of the tree —
    /// no orphans, no zombies.
    pub timeout: Duration,
    /// Working directory. Caller is responsible for verifying this against
    /// `SandboxPolicy::validate_path` and any tool-layer `ProtectedPaths`
    /// rules before invoking.
    pub working_dir: Option<&'a Path>,
    /// Sandbox policy. When `enabled`, drives sandbox-exec on macOS and
    /// the Landlock `pre_exec` on Linux. `Clone` is required because the
    /// Linux pre_exec closure takes ownership.
    pub sandbox: &'a SandboxPolicy,
    /// If `Some(user)`, wrap in `runuser -u <user> -- bash -c …` so the child
    /// drops privileges to that UID. Used in container deployments where
    /// filesystem permissions are the secondary enforcement layer.
    pub run_as_user: Option<&'a str>,
    /// Caller-injected env vars added *after* the safe-env scrub. The
    /// scrub guarantees Saturn process secrets are gone; everything in
    /// `extra_env` is intentionally added by the caller (GitHub tokens,
    /// watcher metadata, etc.).
    pub extra_env: &'a [(&'a str, &'a str)],
    /// Bytes piped to the child's stdin, then closed (EOF). `None` leaves
    /// stdin inherited (the historical default). Used by the http_poll
    /// watcher to feed an HTTP response body to a non-credentialed
    /// `post_process` shell without ever putting the body on the argv.
    pub stdin: Option<&'a [u8]>,
}

/// Result of a successful spawn-and-wait. Raw bytes — caller decides
/// encoding, truncation, and any post-processing (e.g., the macOS
/// seatbelt-warning filter applied by `bash::exec`).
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

/// RAII group-killer: SIGKILLs the command's entire process group on drop
/// unless disarmed. We spawn each command as its own group leader
/// (`process_group(0)`, so `pgid == leader pid`), so a timeout or an external
/// task-abort — which drops the child future here — reaps not just the leader
/// (`kill_on_drop`'s job) but every forked descendant in the group. Disarmed
/// after a clean wait, so a normally-exited run never signals a group whose
/// pid may since have been reused, and intentional backgrounding survives.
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
        // Negative pid targets the whole group. No-op (ESRCH) if already gone.
        // SAFETY: `kill` is async-signal-safe; the only state is our own pgid.
        unsafe {
            libc::kill(-self.pgid, libc::SIGKILL);
        }
    }
}

/// Spawn a shell command with the full sandbox stack and collect its
/// output. See module docs for the policy this enforces.
pub async fn run_oneshot(opts: OneshotOpts<'_>) -> Result<OneshotOutput, OneshotError> {
    // Build the platform-specific Command. Three flavors:
    //   - macOS + sandbox enabled: `sandbox-exec -p <profile> bash -c <cmd>`
    //   - run_as_user set:         `runuser -u <user> -- bash -c <cmd>`
    //   - bare:                    `bash -c <cmd>`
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

    // Own process group so a timeout/cancel can reap the WHOLE tree, not just
    // the leader (`pgid == leader pid`). Without this a forked grandchild —
    // `curl` in a `bash -c 'curl | jq'` poll pipeline — orphans to init when
    // the leader is killed and keeps running (the watcher-process leak).
    #[cfg(unix)]
    cmd.process_group(0);

    // Linux: apply Landlock in the forked child before exec. Closure must
    // own its policy clone since pre_exec runs after the fork.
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

    // Arm the group-killer with the leader pid (== pgid). If the run is dropped
    // mid-flight (timeout or external abort), this reaps the whole group.
    #[cfg(unix)]
    let mut group_kill = child.id().map(GroupKill::new);

    // Feed stdin (if any) from a detached task so we never deadlock against a
    // child that fills its stdout pipe before draining stdin. The task owns its
    // own buffer + handle; closing the handle signals EOF. A child that exits
    // early (EPIPE) just makes the write fail silently — not a run failure.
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

    // Clean wait => the leader exited and reaped its children; don't group-kill
    // a pid that may have been reused (and let intentional backgrounding live).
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

    /// Critical regression: Saturn process secrets (the credential encryption
    /// key, the session secret, LLM provider API keys) must never leak
    /// into a spawned shell via inheritance. Set a canary `SATURN_*` var in
    /// the parent env and confirm the child can't see it.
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

    /// Counter-test: PATH must still cross the boundary, otherwise the
    /// shell can't find `git`, `gh`, `npm`, etc.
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
        // The http_poll watcher feeds an HTTP response body to a
        // non-credentialed post_process shell via stdin (never argv). Confirm
        // the bytes round-trip and EOF is delivered (so `cat` terminates).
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

    /// Regression for the watcher-process leak: a poll runs `bash -c
    /// '<pipeline>'`, and bash FORKS its children (e.g. `curl`), so
    /// `kill_on_drop` — which SIGKILLs only the bash leader — used to orphan
    /// the grandchild to init on timeout, where it ran on forever. The
    /// process-group group-kill must take the grandchild down too.
    #[cfg(unix)]
    #[tokio::test]
    async fn run_oneshot_group_kill_reaps_grandchild_on_timeout() {
        let policy = disabled_policy();
        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("gc.pid");
        // Background a long-lived grandchild, record its pid, then block in
        // `wait` so the foreground outlives the 300ms timeout.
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

        // `kill(pid, 0)` probes existence: nonzero => ESRCH => gone. Poll briefly
        // since SIGKILL delivery + reparented reap by init is asynchronous.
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

    /// Regression: the Telegram catalog poll_command shipped with
    /// `${RESP:0:300}` (bash substring expansion), but the watcher used to
    /// exec under `sh -c` which on Debian-family containers resolves to dash
    /// — no `${VAR:N:M}` support → `Bad substitution` → watcher hits 20
    /// consecutive errors and auto-disables. Switching `run_oneshot` to
    /// `bash -c` heals the entire bash-isms-fail-under-dash class.
    /// This test exercises substring expansion directly so a future revert
    /// to `sh -c` fails behaviorally, not just structurally.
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

    /// Companion regression: `[[ ... ]]` is a bash-only test expression. Use
    /// it as a second canary on the bash-vs-sh contract — together with the
    /// substring test, any future revert is caught by two independent
    /// failure modes.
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
