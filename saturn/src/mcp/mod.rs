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

mod dispatch;
mod spawn;

pub use dispatch::{translate_tool, translate_tool_namespaced};
pub use spawn::{McpServerSpec, McpSpawnConfig};

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use rmcp::model::Tool as McpTool;
use rmcp::service::{RoleClient, ServiceError};
use rmcp::transport::IntoTransport;
use sqlx::SqlitePool;
use tokio::sync::RwLock;
use tracing::{info, warn};

use crate::db;
use spawn::McpHandle;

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

    /// Number of currently-registered integrations. Test-only / observability.
    pub async fn registered_count(&self) -> usize {
        self.inner.handles.read().await.len()
    }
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
}
