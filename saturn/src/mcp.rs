//! MCP (Model Context Protocol) client supervisor.
//!
//! Runtime model: **per-canvas, long-lived child process** per registered
//! MCP integration. Saturn spawns one `tokio::process::Command` per integration
//! at startup (or when an integration is created via the REST surface), keeps
//! the handshake / I/O loop alive across agent turns, and exposes `list_tools`
//! / `call_tool` to the rest of the codebase via the supervisor.
//!
//! Why per-canvas (not per-agent or per-call):
//! - **per-agent**: process count grows with `agent_count × integration_count`.
//!   Burns RAM and process slots for no isolation gain (same canvas =
//!   same trust boundary).
//! - **per-call**: handshake cost (50–300ms over stdio) on every tool call
//!   kills latency.
//! - **per-canvas long-lived**: process count grows with integration count.
//!   Handshake cost paid once at startup. Crash recovery is per-integration.
//!
//! Deliberately out of scope for this module:
//! - HTTP and SSE transports — useful for hosted-MCP gateways but not
//!   implemented yet; only stdio child processes are supported today.
//! - OAuth (deferred; Slack/Telegram bots use static bot tokens).

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use rmcp::model::{CallToolRequestParams, CallToolResult, Tool as McpTool};
use rmcp::service::{RoleClient, RunningService, ServiceError, ServiceExt};
use rmcp::transport::{IntoTransport, TokioChildProcess};
use serde_json::Value as JsonValue;
use sqlx::SqlitePool;
use tokio::process::Command;
use tokio::sync::RwLock;
use tracing::{info, warn};

use crate::db;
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

/// Status of an individual MCP integration's child-process connection.
/// Stored as `config.status` on the integration row (mirrors
/// `McpStatus` in `src/api/integrations.rs::McpStatus`). Kept as a plain
/// `&'static str` here so the supervisor doesn't grow a transitive dep on
/// the api module's enum.
pub mod status {
    pub const CONNECTING: &str = "connecting";
    pub const CONNECTED: &str = "connected";
    pub const DISCONNECTED: &str = "disconnected";
    pub const ERROR: &str = "error";
    pub const PENDING_CREDENTIALS: &str = "pending_credentials";
}

/// How long to wait for the MCP server to complete its handshake before
/// giving up. The MCP spec doesn't bound this; some servers do non-trivial
/// startup work (auth, schema validation). 10s is generous for v1.
pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, thiserror::Error)]
pub enum McpError {
    #[error("integration {0} is not registered with the supervisor")]
    NotRegistered(String),
    #[error("integration {0} is not in connected state (current: {1})")]
    NotConnected(String, &'static str),
    #[error("handshake failed: {0}")]
    Handshake(String),
    #[error("transport spawn failed: {0}")]
    SpawnFailed(#[from] std::io::Error),
    #[error("MCP service error: {0}")]
    Service(#[from] ServiceError),
    /// Failed to list stored credentials for the integration. Distinct from
    /// `CredentialDecrypt` so replay can log "skipping integration; will
    /// retry next startup" and register can map to a 500 with a different
    /// error code.
    #[error("failed to list credentials for integration {integration_id}: {source}")]
    CredentialList {
        integration_id: String,
        #[source]
        source: sqlx::Error,
    },
    /// Decrypt failed on a specific stored credential. Carries the env-var
    /// name so callers can surface which credential is bad — the replay
    /// path logs `env_var = ...` separately, and the register path
    /// includes the error in the 500 body.
    #[error("decrypt failed for credential '{env_var}': {source}")]
    CredentialDecrypt {
        env_var: String,
        #[source]
        source: crate::credentials::CryptoError,
    },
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
struct McpHandle {
    /// `()` is the no-op `ClientHandler` — we don't accept server-initiated
    /// requests beyond the protocol-mandated defaults.
    running: RunningService<RoleClient, ()>,
    /// Snapshot of the tool catalog from the last `list_all_tools` call.
    /// Refreshed at handshake; future `tools/list_changed` notifications
    /// would re-fetch (deferred).
    tools: Vec<McpTool>,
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
    async fn start(spec: McpServerSpec, spawn_config: McpSpawnConfig) -> Result<Self, McpError> {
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
    async fn start_with_transport<T, E, A>(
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

/// Public supervisor handle. Cloneable (internally `Arc`-backed). Hand to
/// `AppState` so HTTP handlers + the `create_mcp_integration` tool can share
/// one instance.
#[derive(Clone)]
pub struct McpSupervisor {
    inner: Arc<McpSupervisorInner>,
}

struct McpSupervisorInner {
    handles: RwLock<HashMap<String, McpHandle>>,
    pool: SqlitePool,
    /// Process-sandboxing parameters applied to every spawned MCP child.
    /// Stored on the supervisor (not threaded per-register call) so
    /// `replay_existing_integrations` and the credential-completion
    /// register path both get the same hardening automatically.
    spawn_config: McpSpawnConfig,
}

impl McpSupervisor {
    pub fn new(pool: SqlitePool, spawn_config: McpSpawnConfig) -> Self {
        Self {
            inner: Arc::new(McpSupervisorInner {
                handles: RwLock::new(HashMap::new()),
                pool,
                spawn_config,
            }),
        }
    }

    /// Register and start a new MCP integration. Mirrors `connecting` →
    /// `connected` (or `error` with `last_error`) into the DB row's config.
    /// Returns the snapshotted tool catalog on success so callers can persist
    /// `available_tools` synchronously.
    pub async fn register(&self, spec: McpServerSpec) -> Result<Vec<McpTool>, McpError> {
        let int_id = spec.integration_id.clone();
        let spawn_config = self.inner.spawn_config.clone();
        self.run_handshake(&int_id, McpHandle::start(spec, spawn_config))
            .await
    }

    /// Test-only: register with a pre-built transport (e.g. a duplex pipe
    /// connected to an in-process fake server). Same status-mirroring path
    /// as [`Self::register`]. Marked `pub` (not `#[cfg(test)]`) so tests in
    /// `tests/` can reach it; not intended for production callers.
    #[doc(hidden)]
    pub async fn register_with_transport<T, E, A>(
        &self,
        spec: McpServerSpec,
        transport: T,
    ) -> Result<Vec<McpTool>, McpError>
    where
        T: IntoTransport<RoleClient, E, A>,
        E: std::error::Error + Send + Sync + 'static,
    {
        let int_id = spec.integration_id.clone();
        self.run_handshake(&int_id, McpHandle::start_with_transport(spec, transport))
            .await
    }

    /// Shared status-mirroring wrapper around the two handshake variants.
    async fn run_handshake(
        &self,
        int_id: &str,
        fut: impl std::future::Future<Output = Result<McpHandle, McpError>>,
    ) -> Result<Vec<McpTool>, McpError> {
        // Mark `connecting` immediately so SSE consumers see the spinner.
        // Best-effort; if the row doesn't exist (test fixture without a DB
        // row) the UPDATE is a no-op and we proceed to handshake.
        let _ = db::set_mcp_status(&self.inner.pool, int_id, status::CONNECTING, None).await;

        match fut.await {
            Ok(handle) => {
                let tools = handle.tools.clone();
                self.inner
                    .handles
                    .write()
                    .await
                    .insert(int_id.to_string(), handle);
                let _ = db::set_mcp_status(&self.inner.pool, int_id, status::CONNECTED, Some(None))
                    .await;
                Ok(tools)
            }
            Err(e) => {
                let msg = e.to_string();
                let _ =
                    db::set_mcp_status(&self.inner.pool, int_id, status::ERROR, Some(Some(&msg)))
                        .await;
                warn!(integration_id = %int_id, error = %msg, "mcp: handshake failed");
                Err(e)
            }
        }
    }

    /// Stop and unregister an integration. Drop semantics: the underlying
    /// `RunningService`'s `DropGuard` cancels the I/O loop, which closes
    /// the transport and kills the child process. Idempotent.
    pub async fn deregister(&self, integration_id: &str) {
        let removed = self.inner.handles.write().await.remove(integration_id);
        if removed.is_some() {
            let _ =
                db::set_mcp_status(&self.inner.pool, integration_id, status::DISCONNECTED, None)
                    .await;
            info!(integration_id, "mcp: deregistered");
        }
    }

    /// Snapshot of an integration's tool catalog. Returned by reference clone
    /// so the read lock isn't held across an `await` boundary in callers.
    pub async fn list_tools(&self, integration_id: &str) -> Result<Vec<McpTool>, McpError> {
        let handles = self.inner.handles.read().await;
        let handle = handles
            .get(integration_id)
            .ok_or_else(|| McpError::NotRegistered(integration_id.to_string()))?;
        Ok(handle.tools.clone())
    }

    /// Invoke an MCP tool by name. Forwards the result verbatim — the caller
    /// is responsible for translating `CallToolResult` into Saturn's `ToolResult`.
    ///
    /// Concurrency: clones the `Peer<RoleClient>` (cheap, internally `Arc`-
    /// backed in rmcp) and drops the supervisor's read lock *before* awaiting
    /// the actual tool call. Without this, calls to different integrations
    /// would serialize behind a single read lock for the duration of the
    /// slowest in-flight tool call.
    pub async fn call_tool(
        &self,
        integration_id: &str,
        tool_name: &str,
        arguments: Option<serde_json::Map<String, JsonValue>>,
    ) -> Result<CallToolResult, McpError> {
        let peer = {
            let handles = self.inner.handles.read().await;
            let handle = handles
                .get(integration_id)
                .ok_or_else(|| McpError::NotRegistered(integration_id.to_string()))?;
            handle.running.peer().clone()
        };
        let mut params = CallToolRequestParams::new(tool_name.to_string());
        params.arguments = arguments;
        peer.call_tool(params).await.map_err(McpError::Service)
    }

    /// Number of currently-registered integrations. Test-only / observability.
    pub async fn registered_count(&self) -> usize {
        self.inner.handles.read().await.len()
    }
}

/// Translate an `rmcp::model::Tool` into Saturn's `genai::chat::Tool` shape,
/// preserving the server's tool name verbatim. Used by tests and as the base
/// for [`translate_tool_namespaced`].
pub fn translate_tool(t: &McpTool) -> genai::chat::Tool {
    let schema_value: JsonValue = serde_json::Value::Object((*t.input_schema).clone());
    let mut tool = genai::chat::Tool::new(t.name.to_string()).with_schema(schema_value);
    if let Some(desc) = t.description.as_deref() {
        tool = tool.with_description(desc.to_string());
    }
    tool
}

/// Translate + namespace for per-turn injection into the agent's tool list.
/// Name format: `mcp_{integration_name}_{tool_name}`. Two MCP integrations on
/// one agent must have unique `name` values (validated at creation time, see
/// `create_mcp_integration` tool); within one server the tool catalog is the
/// server's own namespace.
///
/// Total length cap matches `validate_tool_name`'s 64-char limit; callers
/// should reject at creation time so this function doesn't have to truncate.
pub fn translate_tool_namespaced(integration_name: &str, t: &McpTool) -> genai::chat::Tool {
    let schema_value: JsonValue = serde_json::Value::Object((*t.input_schema).clone());
    let namespaced = format!("mcp_{}_{}", integration_name, t.name);
    let mut tool = genai::chat::Tool::new(namespaced).with_schema(schema_value);
    if let Some(desc) = t.description.as_deref() {
        tool = tool.with_description(desc.to_string());
    }
    tool
}

/// Pull every stored credential for an MCP integration, decrypt each, and
/// assemble the env var map for the supervisor's spawn. Two callers share
/// this: `replay_existing_integrations` on Saturn startup and
/// `register_mcp_after_last_credential` in the credential-collection
/// callback handler. Decrypt failure on any single credential is fatal —
/// the env-var name is returned via `McpError::CredentialDecrypt` so the
/// caller can decide whether to log+skip (replay) or 500 (register).
pub async fn build_mcp_env_from_credentials(
    pool: &SqlitePool,
    credential_key: &crate::credentials::CredentialKey,
    integration_id: &str,
) -> Result<HashMap<String, String>, McpError> {
    let raw = db::list_mcp_credentials_for_integration(pool, integration_id)
        .await
        .map_err(|e| McpError::CredentialList {
            integration_id: integration_id.to_string(),
            source: e,
        })?;
    let mut env = HashMap::with_capacity(raw.len());
    for (env_name, blob) in raw {
        match crate::credentials::decrypt(credential_key, &blob) {
            Ok(plaintext) => {
                env.insert(env_name, plaintext);
            }
            Err(e) => {
                return Err(McpError::CredentialDecrypt {
                    env_var: env_name,
                    source: e,
                });
            }
        }
    }
    Ok(env)
}

/// Replay all `kind='mcp'` integrations against the supervisor at startup.
/// Skips rows whose `config.status == 'pending_credentials'` — those are
/// waiting on user input and will register when the last credential answer
/// fulfills its callback.
///
/// Per integration:
/// 1. Pull all stored credentials (decrypt via `CredentialKey`).
/// 2. Read `command` + `args` from `config`.
/// 3. Build the env map and call `supervisor.register(spec)`.
/// 4. Errors are logged + the row's status flips to `error` (handled inside
///    `supervisor.register`); replay continues with the next integration.
///
/// Spawned as a detached tokio task by `main.rs` so Saturn startup doesn't block
/// on slow MCP servers (some do non-trivial init).
pub async fn replay_existing_integrations(
    pool: SqlitePool,
    supervisor: McpSupervisor,
    credential_key: Arc<crate::credentials::CredentialKey>,
) {
    let integrations = match db::list_integrations(&pool).await {
        Ok(rows) => rows,
        Err(e) => {
            warn!(error = %e, "mcp replay: failed to list integrations; skipping");
            return;
        }
    };

    for integration in integrations.into_iter().filter(|i| i.kind == "mcp") {
        let int_id = integration.id.clone();
        let status = integration
            .config
            .get("status")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if status == "pending_credentials" {
            info!(
                integration_id = %int_id,
                "mcp replay: skipping integration awaiting credential collection"
            );
            continue;
        }

        let command = match integration.config.get("command").and_then(|v| v.as_str()) {
            Some(c) if !c.is_empty() => c.to_string(),
            _ => {
                warn!(integration_id = %int_id, "mcp replay: missing command; skipping");
                continue;
            }
        };
        let args: Vec<String> = integration
            .config
            .get("args")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default();

        // Decrypt every stored credential. If any decrypt fails, we abort
        // this integration's replay rather than spawn the server with a
        // partial env (would surface as opaque server-side auth errors).
        // Helper builds the env map; we map its variants back to the
        // log-and-skip message shape this path has always emitted.
        let env = match build_mcp_env_from_credentials(&pool, &credential_key, &int_id).await {
            Ok(e) => e,
            Err(McpError::CredentialList { source, .. }) => {
                warn!(
                    integration_id = %int_id,
                    error = %source,
                    "mcp replay: failed to list credentials; skipping"
                );
                continue;
            }
            Err(McpError::CredentialDecrypt { env_var, source }) => {
                warn!(
                    integration_id = %int_id,
                    env_var = %env_var,
                    error = %source,
                    "mcp replay: credential decrypt failed; skipping integration"
                );
                continue;
            }
            Err(e) => {
                // The helper currently only returns CredentialList /
                // CredentialDecrypt; future variants land here so a new
                // failure mode doesn't get silently swallowed.
                warn!(
                    integration_id = %int_id,
                    error = %e,
                    "mcp replay: env build failed; skipping"
                );
                continue;
            }
        };

        let spec = McpServerSpec {
            integration_id: int_id.clone(),
            command,
            args,
            env,
        };
        // `register` mirrors connecting → connected | error into the row,
        // so we don't need to do that bookkeeping here.
        match supervisor.register(spec).await {
            Ok(tools) => {
                info!(
                    integration_id = %int_id,
                    tool_count = tools.len(),
                    "mcp replay: integration online"
                );
            }
            Err(e) => {
                warn!(
                    integration_id = %int_id,
                    error = %e,
                    "mcp replay: register failed (status flipped to error)"
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::status;
    use super::*;
    use crate::api::integrations::McpStatus;

    /// The `status::*` constants are written into the integration's JSON
    /// config (via `db::set_mcp_status`); the same column is read back and
    /// deserialized into `McpStatus` on the API surface. Assert the strings
    /// agree so a typo in either place fails the test, not a downstream
    /// deserialize at runtime.
    #[test]
    fn status_constants_match_mcp_status_enum_serialization() {
        let cases = [
            (status::CONNECTING, McpStatus::Connecting),
            (status::CONNECTED, McpStatus::Connected),
            (status::DISCONNECTED, McpStatus::Disconnected),
            (status::ERROR, McpStatus::Error),
            (status::PENDING_CREDENTIALS, McpStatus::PendingCredentials),
        ];
        for (raw, variant) in cases {
            let serialized = serde_json::to_value(variant).unwrap();
            assert_eq!(
                serialized.as_str(),
                Some(raw),
                "supervisor constant '{}' must match McpStatus serialization",
                raw
            );
        }
    }

    /// The wire form for `pending_credentials` is load-bearing: it appears
    /// verbatim in JSON config blobs persisted by the agent-direct +
    /// catalog install paths and is matched as a raw string in
    /// `replay_existing_integrations`. Round-trip through serde to lock the
    /// shape so a future `rename_all` change or rename can't drift it.
    #[test]
    fn mcp_status_pending_credentials_round_trip_wire_shape() {
        let serialized = serde_json::to_value(McpStatus::PendingCredentials).unwrap();
        assert_eq!(serialized.as_str(), Some("pending_credentials"));
        let parsed: McpStatus = serde_json::from_value(serialized).unwrap();
        assert_eq!(parsed, McpStatus::PendingCredentials);
    }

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
