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
/// **Why**: an MCP child inherits stdin/stdout from this process. Without
/// `env_clear` it also inherits `SATURN_CREDENTIALS__KEY`, `SATURN_SESSION__SECRET`,
/// provider API keys, and every other env var Saturn started with. A malicious
/// or compromised MCP server (and agents can self-register one via
/// `create_mcp_integration`) could `printenv` and exfiltrate the credential
/// key in a single tool call. `apply_safe_env` (via the supervisor's
/// spawn path) scrubs the env down to `SAFE_ENV_FORWARD_MCP`; `run_as_user`
/// drops privileges via `runuser`; `sandbox.enabled` triggers Landlock in
/// the forked child on Linux.
#[derive(Debug, Clone, Default)]
pub struct McpSpawnConfig {
    pub sandbox: SandboxPolicy,
    pub run_as_user: Option<String>,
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
}

impl McpHandle {
    /// Build the `tokio::process::Command` that runs an MCP server child,
    /// applying the env-scrub + per-integration overlay + optional `runuser`
    /// wrap + Linux Landlock pre_exec. Exposed at module scope (not just as
    /// part of `start`) so tests can spawn the post-fix Command directly
    /// against a sacrificial binary (e.g. `printenv`) to assert env-leak
    /// invariants without needing the full rmcp handshake.
    pub(crate) fn build_command(spec: &McpServerSpec, spawn_config: &McpSpawnConfig) -> Command {
        // 1. Choose entry program: direct exec when no UID drop, else
        //    `runuser -u <user> --whitelist-environment=<csv> -- <command>
        //    <args...>`. We deliberately do NOT wrap in `sh -c` — the rmcp
        //    stdio transport frames stdin/stdout directly with the child,
        //    and a shell wrapper would buffer or strip framing bytes.
        //
        //    `--whitelist-environment` is load-bearing: runuser runs PAM
        //    (`pam_getenvlist()`) in all cases as a final env-modification
        //    step. Without an explicit whitelist, PAM-based env policies
        //    (`/etc/security/pam_env.conf`) can strip language-runtime
        //    vars like `NODE_PATH`/`PYTHONPATH`, making the host's MCP
        //    server resolution non-deterministic across distros. HOME is
        //    deliberately excluded from the whitelist — we want runuser to
        //    reset it to the target user's home (the agent's `/workspace`),
        //    not preserve Saturn root's HOME.
        let mut cmd = if let Some(user) = &spawn_config.run_as_user {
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
            c.arg("--").arg(&spec.command);
            for a in &spec.args {
                c.arg(a);
            }
            c
        } else {
            let mut c = Command::new(&spec.command);
            c.args(&spec.args);
            c
        };

        // 2. Scrub inherited env down to the MCP-safe allowlist. This is the
        //    critical step that closes the `printenv SATURN_CREDENTIALS__KEY`
        //    exfil path. Without env_clear, the child sees the entire Saturn
        //    process env.
        sandbox::apply_safe_env(&mut cmd, sandbox::SAFE_ENV_FORWARD_MCP);

        // 3. Layer per-integration credentials on top. `spec.env` is the
        //    documented overlay for things like `SLACK_BOT_TOKEN`,
        //    `TELEGRAM_BOT_TOKEN`, etc. — caller-intentional, post-scrub.
        for (k, v) in &spec.env {
            cmd.env(k, v);
        }

        // 4. kill_on_drop — belt-and-suspenders on top of rmcp's own
        //    DropGuard, covering the early-failure window between spawn and
        //    handshake completion.
        cmd.kill_on_drop(true);

        // 5. Linux: apply Landlock in the forked child before exec. Closure
        //    must own its policy clone because pre_exec runs after fork.
        //    Landlock persists across exec — runuser's exec into the MCP
        //    binary keeps the restriction.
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

        cmd
    }

    /// Spawn the child process from the spec, then handshake. The "real"
    /// production path — `create_mcp_integration` lands here.
    pub(super) async fn start(
        spec: McpServerSpec,
        spawn_config: McpSpawnConfig,
    ) -> Result<Self, McpError> {
        let cmd = Self::build_command(&spec, &spawn_config);
        let transport = TokioChildProcess::new(cmd)?;
        Self::start_with_transport(spec, transport).await
    }

    /// Lower-level entry: handshake against a pre-built transport. Used by
    /// tests with a duplex-pipe-backed fake server so CI runs offline. Also
    /// the natural injection point for future HTTP / SSE transports.
    ///
    /// Status mirroring is the supervisor's job; this method only returns
    /// errors and lets the supervisor decide what string to write.
    pub(super) async fn start_with_transport<T, E, A>(
        spec: McpServerSpec,
        transport: T,
    ) -> Result<Self, McpError>
    where
        T: IntoTransport<RoleClient, E, A>,
        E: std::error::Error + Send + Sync + 'static,
    {
        let running = tokio::time::timeout(HANDSHAKE_TIMEOUT, ().serve(transport))
            .await
            .map_err(|_| {
                McpError::Handshake(format!(
                    "handshake exceeded {}s timeout",
                    HANDSHAKE_TIMEOUT.as_secs()
                ))
            })?
            .map_err(|e| McpError::Handshake(e.to_string()))?;

        // Pull the tool catalog. `list_all_tools` paginates internally so
        // catalogs of any size land here in one call.
        let tools = running.list_all_tools().await.map_err(McpError::Service)?;

        info!(
            integration_id = %spec.integration_id,
            tool_count = tools.len(),
            "mcp: connected and snapshotted tools"
        );

        Ok(Self { running, tools })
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

    /// Critical Bundle A regression: Saturn process secrets (the credential
    /// encryption key, the session secret, provider API keys) must never
    /// leak into a spawned MCP child via inheritance. Set a canary
    /// `SATURN_LEAK_CANARY_MCP_*` var in the parent env, build the
    /// post-hardening Command, spawn `/usr/bin/printenv <var>`, and
    /// assert printenv reports the var is absent.
    #[tokio::test]
    async fn mcp_spawn_strips_ams_secrets() {
        let var = "SATURN_LEAK_CANARY_MCP_STRIP";
        // SAFETY: distinctive variable name, single setter/reader in this
        // test. Matches the pattern oneshot.rs uses for its parallel test.
        unsafe {
            std::env::set_var(var, "should-not-leak");
        }

        let spec = spec_for_printenv(vec![var.to_string()], HashMap::new());
        let config = McpSpawnConfig::default();
        let mut cmd = McpHandle::build_command(&spec, &config);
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

    /// Per-integration credentials in `spec.env` must reach the child
    /// (this is the documented overlay path for SLACK_BOT_TOKEN,
    /// TELEGRAM_BOT_TOKEN, etc.). The env-scrub closes the Saturn-leak
    /// path WITHOUT closing this overlay path.
    #[tokio::test]
    async fn mcp_spawn_preserves_per_integration_env() {
        let var = "MCP_OVERLAY_TEST_VAR";
        let mut env = HashMap::new();
        env.insert(var.to_string(), "wired-in".to_string());

        let spec = spec_for_printenv(vec![var.to_string()], env);
        let config = McpSpawnConfig::default();
        let mut cmd = McpHandle::build_command(&spec, &config);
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

    /// The production Docker path sets `run_as_user = Some("agent")` so
    /// MCP children drop UID via runuser. This test exercises the argv
    /// shape *without* actually invoking runuser (which would require
    /// root). Asserts: `runuser -u <user> --whitelist-environment=<csv>
    /// -- <command> <args...>` with no `sh -c` and with the language-
    /// runtime vars listed in the whitelist (so PAM's pam_env step
    /// doesn't strip them).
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
        };
        let cmd = McpHandle::build_command(&spec, &config);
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
            // Per-integration env var name (TG_BOT_TOKEN) must also be
            // whitelisted, otherwise runuser/PAM could drop credentials
            // we just overlaid.
            "TG_BOT_TOKEN",
        ] {
            assert!(
                whitelist_arg.contains(required),
                "whitelist missing {}: {}",
                required,
                whitelist_arg
            );
        }
        // HOME deliberately excluded so runuser resets it to target user's home.
        // Allow it to appear inside another var (e.g. "NPM_CONFIG_PREFIX"),
        // but not as a standalone CSV token.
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

    /// Counter-test for the env scrub: language-runtime vars in
    /// `SAFE_ENV_FORWARD_MCP` (NODE_PATH here) must still reach the
    /// child, otherwise `npx`-style MCP servers can fail to resolve
    /// their interpreter on hosts that need them.
    #[tokio::test]
    async fn mcp_spawn_forwards_node_runtime_env() {
        let var = "NODE_PATH";
        let canary = "/canary/path/for/mcp-spawn-test";
        unsafe {
            std::env::set_var(var, canary);
        }

        let spec = spec_for_printenv(vec![var.to_string()], HashMap::new());
        let config = McpSpawnConfig::default();
        let mut cmd = McpHandle::build_command(&spec, &config);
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
}
