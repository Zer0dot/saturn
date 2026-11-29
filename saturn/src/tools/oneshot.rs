//! `run_oneshot` — sandboxed command execution; the single enforcement point
//! for the agent-process boundary (`bash::exec` + watcher poll loop).
//!
//! Owns: sandbox-exec/Landlock, namespace join or `runuser` drop, secret scrub (else
//! `printenv SATURN_CREDENTIALS__KEY` leaks), process-group kill (`kill_on_drop`
//! alone orphans grandchildren). Not owned: path validation, output decoding/wrapping.

use super::sandbox::{self, SandboxPolicy};
use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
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
    /// Validated home-relative entries prepended to the target PATH.
    pub user_path_additions: &'a [String],
    /// Intentional caller env, scrubbed from inheritance then re-injected.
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
    #[error("Target shell setup failed: {0}")]
    Setup(String),
    #[error("Failed to spawn command: {0}")]
    Spawn(std::io::Error),
    #[error("Command timed out after {0:?}")]
    Timeout(Duration),
    #[error("I/O error during wait: {0}")]
    Wait(std::io::Error),
}

fn resolve_operator_program(name: &str) -> Result<PathBuf, OneshotError> {
    // Trusted launchers must never resolve through the agent's package/workspace PATH.
    for directory in ["/usr/bin", "/usr/sbin", "/bin", "/sbin", "/usr/local/bin"] {
        let candidate = Path::new(directory).join(name);
        if candidate.is_file() {
            return std::fs::canonicalize(&candidate).map_err(|error| {
                OneshotError::Setup(format!(
                    "failed to resolve trusted launcher '{}': {}",
                    candidate.display(),
                    error
                ))
            });
        }
    }
    Err(OneshotError::Setup(format!(
        "required launcher '{name}' was not found in the trusted system tree"
    )))
}

fn target_home(opts: &OneshotOpts<'_>) -> Result<Option<PathBuf>, OneshotError> {
    if let Some(home) = opts.agent_ns.and_then(|namespace| namespace.home()) {
        return Ok(Some(home.to_path_buf()));
    }
    if let Some(user) = opts.run_as_user {
        return super::agent_ns::user_home(user).map(Some).ok_or_else(|| {
            OneshotError::Setup(format!("could not resolve HOME for target user '{user}'"))
        });
    }
    Ok(std::env::var_os("HOME").map(PathBuf::from))
}

fn compose_target_path(
    home: Option<&Path>,
    additions: &[String],
    operator_path: Option<&OsStr>,
) -> Result<Option<OsString>, OneshotError> {
    if additions.is_empty() {
        return Ok(operator_path.map(OsStr::to_owned));
    }
    let home = home.ok_or_else(|| {
        OneshotError::Setup("target HOME is required for user_path_additions".into())
    })?;
    let mut seen = HashSet::new();
    let mut entries = Vec::new();
    for addition in additions {
        let entry = home.join(addition);
        if seen.insert(entry.clone()) {
            entries.push(entry);
        }
    }
    if let Some(path) = operator_path {
        for entry in std::env::split_paths(path) {
            if seen.insert(entry.clone()) {
                entries.push(entry);
            }
        }
    }
    std::env::join_paths(entries)
        .map(Some)
        .map_err(|error| OneshotError::Setup(format!("could not construct target PATH: {error}")))
}

fn target_path(
    home: Option<&Path>,
    additions: &[String],
) -> Result<Option<OsString>, OneshotError> {
    let operator_path = std::env::var_os("PATH");
    compose_target_path(home, additions, operator_path.as_deref())
}

fn target_environment(opts: &OneshotOpts<'_>) -> Result<Vec<(OsString, OsString)>, OneshotError> {
    for (key, _) in opts.extra_env {
        if !super::agent_ns::valid_environment_key(key) {
            return Err(OneshotError::Setup(
                "invalid environment variable name".into(),
            ));
        }
        if matches!(*key, "HOME" | "PATH") {
            return Err(OneshotError::Setup(format!(
                "extra environment variable '{key}' is reserved for the target shell"
            )));
        }
    }
    let home = target_home(opts)?;
    let path = target_path(home.as_deref(), opts.user_path_additions)?;
    let mut environment = Vec::with_capacity(3);
    if let Some(home) = home {
        environment.push((OsString::from("HOME"), home.into_os_string()));
    }
    if let Some(path) = path {
        environment.push((OsString::from("PATH"), path));
    }
    // Python then never loads bytecode it did not compile from pinned source.
    environment.push((
        OsString::from("PYTHONPYCACHEPREFIX"),
        OsString::from(crate::approval::pin::PYCACHE_PREFIX),
    ));
    Ok(environment)
}

fn push_environment(command: &mut Command, environment: &[(OsString, OsString)]) {
    command.args(
        environment
            .iter()
            .map(|(key, value)| super::agent_ns::env_assignment(key, value)),
    );
}

/// Same-UID host shell: bash comes from PATH like the user's own terminal.
fn host_shell(
    environment: &[(OsString, OsString)],
    command_text: &str,
) -> Result<Command, OneshotError> {
    let env = super::native_exec::find_on_path("env")
        .ok_or_else(|| OneshotError::Setup("env was not found on PATH".into()))?;
    let bash = super::native_exec::bash().map_err(OneshotError::Setup)?;
    let mut command = Command::new(env);
    push_environment(&mut command, environment);
    command.arg(&bash).arg("-c").arg(command_text);
    Ok(command)
}

#[cfg(not(target_os = "macos"))]
fn build_command(
    opts: &OneshotOpts<'_>,
    environment: &[(OsString, OsString)],
) -> Result<Command, OneshotError> {
    let env = resolve_operator_program("env")?;
    let mut command = if let Some(namespace) = opts.agent_ns {
        let bash = resolve_operator_program("bash")?;
        let nsenter = resolve_operator_program("nsenter")?;
        let mut inner_environment = environment.to_vec();
        inner_environment.extend(
            opts.extra_env
                .iter()
                .map(|(key, value)| ((*key).into(), (*value).into())),
        );
        let argv = namespace.argv(
            opts.command,
            opts.working_dir,
            &inner_environment,
            super::agent_ns::AgentNsPrograms {
                nsenter: &nsenter,
                env: &env,
                bash: &bash,
            },
        );
        let mut command = Command::new(&argv[0]);
        command.args(&argv[1..]);
        namespace.inherit_handles(&mut command);
        command
    } else if let Some(user) = opts.run_as_user {
        let bash = resolve_operator_program("bash")?;
        let mut command = Command::new(resolve_operator_program("runuser")?);
        command.arg("-u").arg(user).arg("--").arg(&env);
        push_environment(&mut command, environment);
        command.arg(&bash).arg("-c").arg(opts.command);
        command
    } else {
        host_shell(environment, opts.command)?
    };
    if let (Some(dir), None) = (opts.working_dir, opts.agent_ns) {
        command.current_dir(dir);
    }
    Ok(command)
}

#[cfg(target_os = "macos")]
fn build_command(
    opts: &OneshotOpts<'_>,
    environment: &[(OsString, OsString)],
) -> Result<Command, OneshotError> {
    let env = resolve_operator_program("env")?;
    let bash = resolve_operator_program("bash")?;
    let mut command = if opts.sandbox.enabled {
        let dir = opts.working_dir.and_then(|path| path.to_str());
        let profile = sandbox::generate_seatbelt_profile(opts.sandbox, dir);
        let mut command = Command::new(resolve_operator_program("sandbox-exec")?);
        command.arg("-p").arg(profile).arg(&env);
        push_environment(&mut command, environment);
        command.arg(&bash).arg("-c").arg(opts.command);
        command
    } else if let Some(user) = opts.run_as_user {
        let mut command = Command::new(resolve_operator_program("runuser")?);
        command.arg("-u").arg(user).arg("--").arg(&env);
        push_environment(&mut command, environment);
        command.arg(&bash).arg("-c").arg(opts.command);
        command
    } else {
        host_shell(environment, opts.command)?
    };
    if let Some(dir) = opts.working_dir {
        command.current_dir(dir);
    }
    Ok(command)
}

/// Spawn a shell command with the full sandbox stack and collect its output.
/// Shared spawn boundary: sessions must not bypass environment, sandbox or group setup.
pub(crate) fn spawn_oneshot(
    opts: &OneshotOpts<'_>,
    pipe_stdin: bool,
) -> Result<super::child_process::OwnedProcess, OneshotError> {
    if super::agent_ns::managed_config().is_some() && opts.agent_ns.is_none() {
        return Err(OneshotError::Setup(
            "managed execution domain is required; no outer fallback".into(),
        ));
    }
    let environment = target_environment(opts)?;
    let mut cmd = build_command(opts, &environment)?;
    apply_safe_env(&mut cmd);
    if opts.agent_ns.is_none() {
        for (key, value) in opts.extra_env {
            cmd.env(*key, *value);
        }
    }

    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());
    if pipe_stdin {
        cmd.stdin(Stdio::piped());
    }
    // OwnedProcess exclusively orders group termination before leader reaping.
    cmd.kill_on_drop(false);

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

    Ok(super::child_process::OwnedProcess::new(
        cmd.spawn().map_err(OneshotError::Spawn)?,
    ))
}

pub async fn run_oneshot(opts: OneshotOpts<'_>) -> Result<OneshotOutput, OneshotError> {
    let mut child = spawn_oneshot(&opts, opts.stdin.is_some())?;

    // Feeds stdin from a detached task, avoiding deadlock if the child fills stdout first;
    // EPIPE fails the write silently.
    if let Some(input) = opts.stdin {
        if let Some(mut sin) = child.take_stdin() {
            let buf = input.to_vec();
            tokio::spawn(async move {
                use tokio::io::AsyncWriteExt;
                let _ = sin.write_all(&buf).await;
                let _ = sin.shutdown().await;
            });
        }
    }

    let result = tokio::time::timeout(opts.timeout, child.wait_with_output()).await;

    // On error/timeout the leader is still unreaped even if pipes held by a
    // descendant kept EOF pending. Terminate that owned group before reaping.
    // Cancellation drops OwnedProcess through the identical ordering.
    if !matches!(result, Ok(Ok(_))) {
        child.terminate_and_reap().await;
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

    #[test]
    fn configured_paths_prepend_in_order_and_dedupe_the_operator_tail() {
        let home = Path::new("/home/agent");
        let additions = vec![
            ".cargo/bin".to_string(),
            ".local/bin".to_string(),
            ".cargo/bin".to_string(),
        ];
        let operator = OsStr::new("/usr/bin:/home/agent/.cargo/bin:/usr/bin:/bin");
        let path = compose_target_path(Some(home), &additions, Some(operator))
            .expect("target PATH")
            .expect("PATH exists");
        let entries: Vec<_> = std::env::split_paths(&path).collect();
        assert_eq!(
            entries,
            [
                PathBuf::from("/home/agent/.cargo/bin"),
                PathBuf::from("/home/agent/.local/bin"),
                PathBuf::from("/usr/bin"),
                PathBuf::from("/bin"),
            ]
        );
    }

    #[test]
    fn empty_path_config_preserves_the_native_operator_path_exactly() {
        let operator = OsStr::new("/bin:/usr/bin:/bin");
        assert_eq!(
            compose_target_path(Some(Path::new("/home/agent")), &[], Some(operator)).unwrap(),
            Some(operator.to_owned())
        );
    }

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
            user_path_additions: &[],
            stdin: None,
            extra_env: &[],
        }
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn shells_never_cache_python_bytecode_in_the_workspace() {
        let policy = disabled_policy();
        let opts = opts_for(&policy, None, None, None);
        let environment = target_environment(&opts).unwrap();
        let prefix = (
            OsString::from("PYTHONPYCACHEPREFIX"),
            OsString::from(crate::approval::pin::PYCACHE_PREFIX),
        );
        assert!(environment.contains(&prefix));
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn target_home_and_path_cannot_be_overridden_by_extra_env() {
        let policy = disabled_policy();
        for key in ["HOME", "PATH"] {
            let environment = [(key, "/hijack")];
            let mut opts = opts_for(&policy, None, None, None);
            opts.extra_env = &environment;
            let error = target_environment(&opts).expect_err("reserved env must fail");
            assert!(error.to_string().contains(key));
            assert!(error.to_string().contains("reserved"));
        }
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn extra_env_is_not_serialized_into_launcher_argv() {
        let policy = disabled_policy();
        let secret = "secret-argv-canary";
        let environment = [("TOKEN", secret)];
        let mut opts = opts_for(&policy, None, None, None);
        opts.extra_env = &environment;
        let target_env = target_environment(&opts).expect("target environment");
        assert!(target_env.iter().all(|(_, value)| value != secret));
        let command = build_command(&opts, &target_env).expect("operator launchers resolve");
        assert!(command
            .as_std()
            .get_args()
            .all(|argument| !argument.to_string_lossy().contains(secret)));
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn managed_extra_environment_is_only_after_boundary_entry() {
        let policy = disabled_policy();
        let ns = crate::tools::agent_ns::AgentNs::for_test(42, "/worker", None);
        let mut opts = opts_for(&policy, None, Some(&ns), None);
        let selected = [
            ("INTEGRATION_TOKEN", "selected-value"),
            ("LD_PRELOAD", "/worker/loader.so"),
        ];
        opts.extra_env = &selected;
        let environment = target_environment(&opts).unwrap();
        let command = build_command(&opts, &environment).unwrap();
        assert!(command
            .as_std()
            .get_envs()
            .all(|(key, _)| !selected.iter().any(|(chosen, _)| key == *chosen)));
        let args: Vec<_> = command
            .as_std()
            .get_args()
            .map(|arg| arg.to_string_lossy().to_string())
            .collect();
        let entry = args.iter().position(|arg| arg == "--").unwrap();
        for (key, value) in selected {
            let assignment = format!("{key}={value}");
            assert!(args.iter().position(|arg| arg == &assignment).unwrap() > entry);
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
        let opts = opts_for(&policy, Some("agent"), Some(&ns), None);
        let cmd = build_command(&opts, &[]).expect("operator launchers resolve");
        assert!(Path::new(cmd.as_std().get_program()).ends_with("nsenter"));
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
        let opts = opts_for(&policy, Some("agent"), None, None);
        let cmd = build_command(&opts, &[]).expect("operator launchers resolve");
        assert!(Path::new(cmd.as_std().get_program()).ends_with("runuser"));

        let opts = opts_for(&policy, None, None, None);
        let cmd = build_command(&opts, &[]).expect("operator launchers resolve");
        assert!(Path::new(cmd.as_std().get_program()).ends_with("env"));
        assert!(cmd
            .as_std()
            .get_args()
            .any(|arg| Path::new(arg).ends_with("bash")));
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
        let cmd = build_command(&opts, &[]).expect("operator launchers resolve");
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
            user_path_additions: &[],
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
            user_path_additions: &[],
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
            user_path_additions: &[],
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
            user_path_additions: &[],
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

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn exited_leader_with_escaped_pipe_holder_times_out_safely() {
        // The short-lived escaped fixture holds EOF without reserving the old
        // group. It self-expires; no reused PID or unrelated process is signaled.
        let policy = disabled_policy();
        let mut opts = opts_for(&policy, None, None, None);
        opts.command = "setsid /bin/bash -c 'sleep 0.4' & exit 0";
        opts.timeout = Duration::from_millis(100);
        let result = run_oneshot(opts).await;
        assert!(matches!(result, Err(OneshotError::Timeout(_))));
        tokio::time::sleep(Duration::from_millis(450)).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn clean_success_preserves_intentionally_backgrounded_child() {
        let policy = disabled_policy();
        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("background.pid");
        let command = format!(
            "sleep 1 </dev/null >/dev/null 2>&1 & echo $! > {}; printf ready",
            pidfile.display()
        );
        let mut opts = opts_for(&policy, None, None, None);
        opts.command = &command;
        let output = run_oneshot(opts).await.unwrap();
        assert_eq!(output.stdout, b"ready");
        assert_eq!(output.exit_code, 0);
        let pid: i32 = std::fs::read_to_string(pidfile)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert_eq!(
            unsafe { libc::kill(pid, 0) },
            0,
            "clean background work must survive"
        );
        tokio::time::sleep(Duration::from_millis(1100)).await;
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
            user_path_additions: &[],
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
            user_path_additions: &[],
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
            user_path_additions: &[],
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
            user_path_additions: &[],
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
