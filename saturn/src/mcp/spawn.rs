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

/// Hardening for every spawned MCP child: env scrubbed to
/// `SAFE_ENV_FORWARD_MCP`, optional `runuser` drop and Linux Landlock.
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
    /// Per-integration variables, set on top of the scrubbed safe env.
    pub env: HashMap<String, String>,
}

/// One running MCP integration; dropping it kills the child. Callers share
/// the connection by cloning its `Peer`.
pub(super) struct McpHandle {
    pub(super) running: RunningService<RoleClient, ()>,
    /// Listed once at handshake; `tools/list_changed` is ignored.
    pub(super) tools: Vec<McpTool>,
    /// Set by a remote server when only a new user grant can fix its auth.
    pub(super) needs_auth: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    /// URL secret values to redact from everything the server returns.
    pub(super) secrets: std::sync::Arc<HashMap<String, String>>,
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
        #[cfg(target_os = "linux")]
        if crate::tools::agent_ns::is_native() {
            let auto_display = spec.env.get("AUTO_DISPLAY").is_some_and(|v| !v.is_empty());
            let check = |name: &str| {
                crate::tools::native_exec::display::check_program(name, &spec.args, auto_display)
                    .map_err(|e| McpError::SpawnFailed(std::io::Error::other(e)))
            };
            check(&spec.command)?;
            if let Some(path) = exec {
                check(&path.to_string_lossy())?;
            }
        }
        let renamed = exec.is_some_and(|exec| exec != std::path::Path::new(&spec.command));
        let (wrapped, wrapped_args) = match renamed {
            true => with_argv0(&spec.command, program, &spec.args),
            false => (
                program.to_path_buf(),
                spec.args.iter().map(std::ffi::OsString::from).collect(),
            ),
        };
        // Never `sh -c` (breaks stdio framing). runuser's PAM strips
        // NODE_PATH/PYTHONPATH unless whitelisted; HOME is left out to reset.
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

        // Covers a failure between spawn and handshake.
        cmd.kill_on_drop(true);

        // Runs post-fork (closure owns its policy); persists across runuser's exec.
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

    pub(super) async fn start(
        spec: &McpServerSpec,
        spawn_config: McpSpawnConfig,
        exec: Option<std::path::PathBuf>,
    ) -> Result<Self, McpError> {
        let cmd = Self::build_command_at(spec, &spawn_config, exec.as_deref())?;
        let transport = Self::child_transport(cmd)?;
        Self::start_within(&spec.integration_id, transport, HANDSHAKE_TIMEOUT).await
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

    /// Handshake plus the paginated tool listing, bounded together by `limit`.
    pub(super) async fn start_within<T, E, A>(
        integration_id: &str,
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
            integration_id,
            tool_count = tools.len(),
            "mcp: connected and snapshotted tools"
        );

        Ok(Self {
            running,
            tools,
            needs_auth: None,
            secrets: Default::default(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `printenv var` spawned under the default config with `env` selected.
    async fn child_env(var: &str, env: HashMap<String, String>) -> std::process::Output {
        let spec = McpServerSpec {
            integration_id: "test-integration".to_string(),
            command: "printenv".to_string(),
            args: vec![var.to_string()],
            env,
        };
        let mut cmd = McpHandle::build_command(&spec, &McpSpawnConfig::default()).unwrap();
        cmd.output().await.expect("printenv must spawn")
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

    /// Regression: Saturn secrets must never reach an MCP child's env.
    #[tokio::test]
    async fn mcp_spawn_strips_ams_secrets() {
        let var = "SATURN_LEAK_CANARY_MCP_STRIP";
        // SAFETY: distinctive var name, single setter/reader — no cross-test races.
        unsafe { std::env::set_var(var, "should-not-leak") };
        let out = child_env(var, HashMap::new()).await;
        unsafe { std::env::remove_var(var) };
        let leaked = String::from_utf8_lossy(&out.stdout);
        assert!(!out.status.success(), "{var} leaked: {leaked}");
    }

    /// Regression: `spec.env` must survive the scrub that blocks secret leaks.
    #[tokio::test]
    async fn mcp_spawn_preserves_per_integration_env() {
        let var = "MCP_OVERLAY_TEST_VAR";
        let out = child_env(var, HashMap::from([(var.into(), "wired-in".into())])).await;
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(String::from_utf8_lossy(&out.stdout).contains("wired-in"));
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

    /// Asserts the runuser argv without running it (needs root).
    #[test]
    fn mcp_spawn_with_run_as_user_wraps_runuser_with_env_whitelist() {
        let spec = McpServerSpec {
            integration_id: "test".to_string(),
            command: "/usr/local/bin/mcp-server".to_string(),
            args: vec!["--flag".to_string(), "value".to_string()],
            env: HashMap::from([("TG_BOT_TOKEN".to_string(), "secret".to_string())]),
        };
        let config = McpSpawnConfig {
            run_as_user: Some("agent".to_string()),
            ..Default::default()
        };
        let cmd = McpHandle::build_command(&spec, &config).unwrap();
        assert_eq!(cmd.as_std().get_program(), "runuser");
        let args: Vec<String> = cmd
            .as_std()
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(args[..2], ["-u", "agent"]);
        let whitelist = args[2]
            .strip_prefix("--whitelist-environment=")
            .expect("third arg is the whitelist");
        // PAM may drop runtime vars and the overlaid credential unless listed.
        for required in ["PATH", "NODE_PATH", "PYTHONPATH", "NVM_DIR", "TG_BOT_TOKEN"] {
            assert!(whitelist.contains(required), "{required}: {whitelist}");
        }
        // runuser resets HOME to the target user's home.
        assert!(!whitelist.split(',').any(|t| t == "HOME"), "{whitelist}");
        assert_eq!(
            args[3..],
            ["--", "/usr/local/bin/mcp-server", "--flag", "value"]
        );
        assert!(args.iter().all(|a| !a.contains("sh -c") && a != "-c"));
    }

    /// Regression: `NODE_PATH` must reach the child or `npx` servers break.
    #[tokio::test]
    async fn mcp_spawn_forwards_node_runtime_env() {
        let var = "NODE_PATH";
        let canary = "/canary/path/for/mcp-spawn-test";
        unsafe { std::env::set_var(var, canary) };
        let out = child_env(var, HashMap::new()).await;
        unsafe { std::env::remove_var(var) };
        assert!(out.status.success(), "NODE_PATH was stripped");
        assert!(String::from_utf8_lossy(&out.stdout).contains(canary));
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
