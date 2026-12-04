//! MCP child-process spawning: command construction, env hardening, and the
//! handshake that turns a spec into a live [`McpHandle`].

use std::collections::HashMap;

use rmcp::model::Tool as McpTool;
use rmcp::service::{RoleClient, RunningService, ServiceExt};
use rmcp::transport::{IntoTransport, TokioChildProcess};
use tokio::process::Command;
use tracing::info;

use super::{McpError, HANDSHAKE_TIMEOUT};
use crate::tools::sandbox::{self, SandboxPolicy};

/// Process-sandboxing parameters threaded into the supervisor at construction
/// and applied to every spawned MCP child.
///
/// An MCP child inherits Saturn's full env via stdin/stdout unless hardened:
/// `apply_safe_env` scrubs to `SAFE_ENV_FORWARD_MCP`, `run_as_user` drops
/// privileges via `runuser`, `sandbox.enabled` applies Landlock on Linux.
#[derive(Debug, Clone, Default)]
pub struct McpSpawnConfig {
    pub sandbox: SandboxPolicy,
    pub run_as_user: Option<String>,
    /// Rechecks agent-created servers against the command allowlist before
    /// every spawn; `None` skips the check.
    pub command_policy: Option<crate::config::McpConfig>,
}

/// Start-up parameters for one MCP child process.
pub struct McpServerSpec {
    pub integration_id: String,
    pub command: String,
    pub args: Vec<String>,
    /// Process environment variables. Used for `SLACK_BOT_TOKEN`,
    /// `TELEGRAM_BOT_TOKEN`, etc. Inherits the supervisor process's env on
    /// top of these — overlay, not replacement.
    pub env: HashMap<String, String>,
}

/// One running MCP integration. Owns the `RunningService` (whose `Drop` cancels
/// the I/O loop and kills the child); cloning the inner `Peer` is how we share
/// the connection across callers without locking on the whole handle.
pub(super) struct McpHandle {
    /// `()` is the no-op `ClientHandler` — we don't accept server-initiated
    /// requests beyond the protocol-mandated defaults.
    pub(super) running: RunningService<RoleClient, ()>,
    /// Snapshot of the tool catalog from the last `list_all_tools` call.
    /// Refreshed at handshake; future `tools/list_changed` notifications
    /// would re-fetch (deferred).
    pub(super) tools: Vec<McpTool>,
    /// Set by a remote server when only a new user grant can fix its auth.
    pub(super) needs_auth: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    /// URL secret values to redact from everything the server returns.
    pub(super) secrets: HashMap<String, String>,
}

fn apply_server_environment(
    command: &mut Command,
    selected: &HashMap<String, String>,
    managed: bool,
) {
    sandbox::apply_safe_env(command, sandbox::SAFE_ENV_FORWARD_MCP);
    for (key, value) in selected {
        if managed {
            // Selected variables belong only to the post-entry env invocation.
            command.env_remove(key);
        } else {
            command.env(key, value);
        }
    }
}

/// Bash's `exec -a`, for launchers that run a program but cannot set its
/// `argv[0]`; `exec` replaces the shell, so stdio framing is untouched.
const ARGV0_SHELL: &str = "/bin/bash";

fn with_argv0(
    argv0: &str,
    program: &std::path::Path,
    args: &[String],
) -> (std::path::PathBuf, Vec<std::ffi::OsString>) {
    let mut argv: Vec<std::ffi::OsString> = vec![
        "-c".into(),
        "p=$1; shift; exec -a \"$0\" \"$p\" \"$@\"".into(),
        argv0.into(),
        program.as_os_str().into(),
    ];
    argv.extend(args.iter().map(std::ffi::OsString::from));
    (ARGV0_SHELL.into(), argv)
}

impl McpHandle {
    /// Build the `tokio::process::Command`: env-scrub, per-integration overlay,
    /// optional `runuser` wrap, Linux Landlock pre_exec. Exposed at module
    /// scope so tests can assert env-leak invariants without the full handshake.
    #[cfg(test)]
    pub(crate) fn build_command(
        spec: &McpServerSpec,
        spawn_config: &McpSpawnConfig,
    ) -> Result<Command, McpError> {
        Self::build_command_at(spec, spawn_config, None)
    }

    /// [`Self::build_command`] executing `exec` (an approved canonical launcher)
    /// in place of the spec's command, which stays `argv[0]` on every branch.
    pub(crate) fn build_command_at(
        spec: &McpServerSpec,
        spawn_config: &McpSpawnConfig,
        exec: Option<&std::path::Path>,
    ) -> Result<Command, McpError> {
        let program = exec.unwrap_or(std::path::Path::new(&spec.command));
        let renamed = exec.is_some_and(|exec| exec != std::path::Path::new(&spec.command));
        let (wrapped, wrapped_args) = match renamed {
            true => with_argv0(&spec.command, program, &spec.args),
            false => (
                program.to_path_buf(),
                spec.args.iter().map(std::ffi::OsString::from).collect(),
            ),
        };
        // 1. Direct exec, or (UID drop) via `runuser`. Never `sh -c` (breaks
        //    rmcp's stdio framing). Whitelist is load-bearing: runuser's PAM
        //    strips NODE_PATH/PYTHONPATH without it; HOME excluded so it resets.
        for key in spec.env.keys() {
            if !crate::tools::agent_ns::valid_environment_key(key) {
                return Err(McpError::SpawnFailed(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "invalid integration environment variable name",
                )));
            }
        }
        let managed = crate::tools::agent_ns::managed_config().is_some();
        let mut cmd = if let Some(config) = crate::tools::agent_ns::managed_config() {
            let namespace = crate::tools::agent_ns::require_from_bash_config(config)
                .map_err(|e| McpError::SpawnFailed(std::io::Error::other(e)))?;
            let mut environment = Vec::new();
            if let Some(home) = namespace.home() {
                environment.push(("HOME".into(), home.as_os_str().into()));
                let mut paths = vec![home.join(".local/bin"), home.join(".cargo/bin")];
                paths.extend(
                    config
                        .user_path_additions
                        .iter()
                        .map(std::path::PathBuf::from),
                );
                paths.extend(
                    [
                        "/usr/local/sbin",
                        "/usr/local/bin",
                        "/usr/sbin",
                        "/usr/bin",
                        "/sbin",
                        "/bin",
                    ]
                    .map(std::path::PathBuf::from),
                );
                environment.push((
                    "PATH".into(),
                    std::env::join_paths(paths)
                        .map_err(|e| McpError::SpawnFailed(std::io::Error::other(e)))?,
                ));
            }
            environment.extend(
                spec.env
                    .iter()
                    .map(|(key, value)| (key.into(), value.into())),
            );
            let argv = namespace.exec_argv(
                std::path::Path::new("/usr/bin/nsenter"),
                std::path::Path::new("/usr/bin/env"),
                namespace.home(),
                &environment,
                &wrapped,
                &wrapped_args,
            );
            let mut command = Command::new(&argv[0]);
            command.args(&argv[1..]);
            namespace.inherit_handles(&mut command);
            command
        } else if let Some(user) = &spawn_config.run_as_user {
            let whitelist = sandbox::SAFE_ENV_FORWARD_MCP
                .iter()
                .filter(|&&v| v != "HOME")
                .copied()
                .chain(spec.env.keys().map(|k| k.as_str()))
                .collect::<Vec<_>>()
                .join(",");
            let mut c = Command::new("runuser");
            c.arg("-u").arg(user);
            c.arg(format!("--whitelist-environment={}", whitelist));
            c.arg("--").arg(&wrapped).args(&wrapped_args);
            c
        } else {
            let mut c = Command::new(program);
            if exec.is_some() {
                c.arg0(&spec.command);
            }
            c.args(&spec.args);
            c
        };

        apply_server_environment(&mut cmd, &spec.env, managed);

        // 4. kill_on_drop: belt-and-suspenders alongside rmcp's DropGuard for
        //    the early-failure window between spawn and handshake.
        cmd.kill_on_drop(true);

        // 5. Linux: Landlock in the forked child before exec (closure owns
        //    its policy clone since pre_exec runs post-fork); persists
        //    across runuser's exec into the MCP binary.
        #[cfg(target_os = "linux")]
        {
            if spawn_config.sandbox.enabled {
                let policy = spawn_config.sandbox.clone();
                unsafe {
                    cmd.pre_exec(move || {
                        sandbox::apply_landlock(&policy).map_err(std::io::Error::other)
                    });
                }
            }
        }

        Ok(cmd)
    }

    /// Spawn the child process from the spec, then handshake. The "real"
    /// production path — `create_mcp_integration` lands here.
    pub(super) async fn start(
        spec: McpServerSpec,
        spawn_config: McpSpawnConfig,
        exec: Option<std::path::PathBuf>,
    ) -> Result<Self, McpError> {
        let cmd = Self::build_command_at(&spec, &spawn_config, exec.as_deref())?;
        let transport = Self::child_transport(cmd)?;
        Self::start_with_transport(spec, transport).await
    }

    /// Host children lead their own group so drop kills `npx`-style
    /// descendants too; managed children stay in the worker domain.
    pub(super) fn child_transport(cmd: Command) -> std::io::Result<TokioChildProcess> {
        let mut wrapped = process_wrap::tokio::CommandWrap::from(cmd);
        if crate::tools::agent_ns::managed_config().is_none() {
            wrapped.wrap(process_wrap::tokio::ProcessGroup::leader());
        }
        TokioChildProcess::new(wrapped)
    }

    /// Lower-level entry: handshake against a pre-built transport. Used by
    /// tests with a duplex-pipe fake server (CI runs offline); also the
    /// injection point for future HTTP/SSE transports. Status mirroring is
    /// the supervisor's job — this only returns errors.
    pub(super) async fn start_with_transport<T, E, A>(
        spec: McpServerSpec,
        transport: T,
    ) -> Result<Self, McpError>
    where
        T: IntoTransport<RoleClient, E, A>,
        E: std::error::Error + Send + Sync + 'static,
    {
        Self::start_within(spec, transport, HANDSHAKE_TIMEOUT).await
    }

    /// Handshake plus the paginated tool listing, bounded together by `limit`.
    pub(super) async fn start_within<T, E, A>(
        spec: McpServerSpec,
        transport: T,
        limit: std::time::Duration,
    ) -> Result<Self, McpError>
    where
        T: IntoTransport<RoleClient, E, A>,
        E: std::error::Error + Send + Sync + 'static,
    {
        let connect = async {
            let running =
                ().serve(transport)
                    .await
                    .map_err(|e| McpError::Handshake(e.to_string()))?;
            let tools = running.list_all_tools().await.map_err(McpError::Service)?;
            Ok::<_, McpError>((running, tools))
        };
        let (running, tools) = tokio::time::timeout(limit, connect).await.map_err(|_| {
            McpError::Handshake(format!("handshake exceeded {}s timeout", limit.as_secs()))
        })??;

        info!(
            integration_id = %spec.integration_id,
            tool_count = tools.len(),
            "mcp: connected and snapshotted tools"
        );

        Ok(Self {
            running,
            tools,
            needs_auth: None,
            secrets: HashMap::new(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec_for_printenv(args: Vec<String>, env: HashMap<String, String>) -> McpServerSpec {
        McpServerSpec {
            integration_id: "test-integration".to_string(),
            command: "printenv".to_string(),
            args,
            env,
        }
    }

    #[tokio::test]
    async fn managed_server_environment_removes_selected_allowlisted_names() {
        let selected = HashMap::from([
            ("HOME".into(), "integration-home".into()),
            ("PATH".into(), "integration-path".into()),
            ("LD_PRELOAD".into(), "integration-loader".into()),
            ("INTEGRATION_TOKEN".into(), "integration-token".into()),
        ]);
        let mut command = Command::new("/usr/bin/printenv");
        command.args(selected.keys());
        apply_server_environment(&mut command, &selected, true);
        assert!(super::super::selected_environment_is_absent(
            command.as_std(),
            &selected
        ));
        let output = command.output().await.expect("probe outer environment");
        assert_eq!(output.status.code(), Some(1));
        assert!(output.stdout.is_empty());
    }

    /// Regression: Saturn secrets (credential key, session secret, provider
    /// keys) must never leak into a spawned MCP child via env inheritance.
    #[tokio::test]
    async fn mcp_spawn_strips_ams_secrets() {
        let var = "SATURN_LEAK_CANARY_MCP_STRIP";
        // SAFETY: distinctive var name, single setter/reader — no cross-test races.
        unsafe {
            std::env::set_var(var, "should-not-leak");
        }

        let spec = spec_for_printenv(vec![var.to_string()], HashMap::new());
        let config = McpSpawnConfig::default();
        let mut cmd = McpHandle::build_command(&spec, &config).unwrap();
        let out = cmd
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .output()
            .await
            .expect("printenv must spawn");

        unsafe {
            std::env::remove_var(var);
        }

        // `printenv VAR` exits 0 if the var exists, 1 if it doesn't.
        assert!(
            !out.status.success(),
            "{} leaked into spawned MCP child: stdout={}",
            var,
            String::from_utf8_lossy(&out.stdout)
        );
    }

    /// Regression: per-integration env (`spec.env`, e.g. SLACK_BOT_TOKEN)
    /// must survive the scrub that blocks Saturn-secret leaks.
    #[tokio::test]
    async fn mcp_spawn_preserves_per_integration_env() {
        let var = "MCP_OVERLAY_TEST_VAR";
        let mut env = HashMap::new();
        env.insert(var.to_string(), "wired-in".to_string());

        let spec = spec_for_printenv(vec![var.to_string()], env);
        let config = McpSpawnConfig::default();
        let mut cmd = McpHandle::build_command(&spec, &config).unwrap();
        let out = cmd
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .output()
            .await
            .expect("printenv must spawn");

        assert!(
            out.status.success(),
            "printenv exit non-zero: stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            stdout.contains("wired-in"),
            "per-integration env not visible to child; stdout: {}",
            stdout
        );
    }

    #[test]
    fn approved_launchers_keep_the_configured_argv0_on_the_runuser_branch() {
        let spec = McpServerSpec {
            integration_id: "test".to_string(),
            command: "/ws/.venv/bin/python".to_string(),
            args: vec!["server.py".to_string()],
            env: HashMap::new(),
        };
        let config = McpSpawnConfig {
            sandbox: SandboxPolicy::default(),
            run_as_user: Some("agent".to_string()),
            ..Default::default()
        };
        let exec = std::path::Path::new("/usr/bin/python3.12");
        let cmd = McpHandle::build_command_at(&spec, &config, Some(exec)).unwrap();
        let args: Vec<_> = cmd.as_std().get_args().collect();
        let tail: Vec<_> = args[args.iter().position(|a| *a == "--").unwrap() + 1..].to_vec();
        assert_eq!(tail[0], ARGV0_SHELL);
        assert_eq!(
            &tail[3..],
            ["/ws/.venv/bin/python", "/usr/bin/python3.12", "server.py"]
        );
    }

    #[test]
    fn the_argv0_wrapper_execs_the_program_under_the_given_name() {
        let shell = std::path::Path::new("/bin/sh");
        let probe = std::process::Command::new(shell)
            .args(["-c", "exec -a probe /bin/sh -c :"])
            .status();
        if !probe.is_ok_and(|s| s.success()) {
            return eprintln!("skipped: /bin/sh has no exec -a");
        }
        let script = "read -r -d '' name < /proc/$$/cmdline; echo \"$name\"".to_string();
        let (_, argv) = with_argv0("venv-python", shell, &["-c".into(), script]);
        let out = std::process::Command::new(shell)
            .args(&argv)
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "venv-python");
    }

    /// Docker sets `run_as_user = Some("agent")` for a UID-dropped runuser
    /// wrap; asserts the argv shape (no `sh -c`, whitelist covers
    /// language-runtime vars) without actually invoking runuser (needs root).
    #[test]
    fn mcp_spawn_with_run_as_user_wraps_runuser_with_env_whitelist() {
        let mut env = HashMap::new();
        env.insert("TG_BOT_TOKEN".to_string(), "secret".to_string());

        let spec = McpServerSpec {
            integration_id: "test".to_string(),
            command: "/usr/local/bin/mcp-server".to_string(),
            args: vec!["--flag".to_string(), "value".to_string()],
            env,
        };
        let config = McpSpawnConfig {
            sandbox: SandboxPolicy::default(),
            run_as_user: Some("agent".to_string()),
            ..Default::default()
        };
        let cmd = McpHandle::build_command(&spec, &config).unwrap();
        let std_cmd = cmd.as_std();

        assert_eq!(std_cmd.get_program(), "runuser");

        let args: Vec<&std::ffi::OsStr> = std_cmd.get_args().collect();
        assert_eq!(args[0], "-u");
        assert_eq!(args[1], "agent");

        let whitelist_arg = args[2].to_string_lossy();
        assert!(
            whitelist_arg.starts_with("--whitelist-environment="),
            "third arg must be --whitelist-environment, got: {}",
            whitelist_arg
        );
        // Load-bearing runtime vars must be in the whitelist or PAM may
        // strip them on tightened hosts.
        for required in [
            "PATH",
            "NODE_PATH",
            "PYTHONPATH",
            "NVM_DIR",
            // TG_BOT_TOKEN must also be whitelisted or PAM could drop the
            // credential we just overlaid.
            "TG_BOT_TOKEN",
        ] {
            assert!(
                whitelist_arg.contains(required),
                "whitelist missing {}: {}",
                required,
                whitelist_arg
            );
        }
        // HOME deliberately excluded (runuser resets it to the target user's
        // home); allowed inside another var name, not as a standalone CSV token.
        let csv = whitelist_arg
            .trim_start_matches("--whitelist-environment=")
            .to_string();
        let tokens: Vec<&str> = csv.split(',').collect();
        assert!(
            !tokens.contains(&"HOME"),
            "HOME must NOT be in the runuser whitelist (runuser should reset it \
             to the target user's home); whitelist tokens: {:?}",
            tokens
        );

        assert_eq!(args[3], "--");
        assert_eq!(args[4], "/usr/local/bin/mcp-server");
        assert_eq!(args[5], "--flag");
        assert_eq!(args[6], "value");
        // No sh -c wrapper anywhere — rmcp stdio framing needs direct exec.
        for arg in &args {
            let s = arg.to_string_lossy();
            assert!(
                !s.contains("sh -c") && s != "-c",
                "no `sh -c` wrapping allowed; found: {}",
                s
            );
        }
    }

    /// Regression: `SAFE_ENV_FORWARD_MCP` vars (NODE_PATH) must still reach
    /// the child, or `npx`-style MCP servers fail to resolve their interpreter.
    #[tokio::test]
    async fn mcp_spawn_forwards_node_runtime_env() {
        let var = "NODE_PATH";
        let canary = "/canary/path/for/mcp-spawn-test";
        unsafe {
            std::env::set_var(var, canary);
        }

        let spec = spec_for_printenv(vec![var.to_string()], HashMap::new());
        let config = McpSpawnConfig::default();
        let mut cmd = McpHandle::build_command(&spec, &config).unwrap();
        let out = cmd
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .output()
            .await
            .expect("printenv must spawn");

        unsafe {
            std::env::remove_var(var);
        }

        assert!(out.status.success(), "NODE_PATH was stripped");
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            stdout.contains(canary),
            "NODE_PATH canary missing from child; stdout: {}",
            stdout
        );
    }

    #[tokio::test]
    async fn host_mcp_transport_drop_kills_grandchildren() {
        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("grandchild.pid");
        let mut cmd = Command::new(crate::tools::native_exec::bash().unwrap());
        cmd.arg("-c")
            .arg(format!("sleep 30 & echo $! > {}; wait", pidfile.display()))
            .kill_on_drop(true);
        let transport = McpHandle::child_transport(cmd).unwrap();
        let pid: i32 = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if let Some(pid) = std::fs::read_to_string(&pidfile)
                    .ok()
                    .and_then(|s| s.trim().parse().ok())
                {
                    return pid;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        drop(transport);
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while unsafe { libc::kill(pid, 0) } == 0 {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("MCP grandchild survived transport drop");
    }
}
