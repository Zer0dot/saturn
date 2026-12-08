//! MCP (Model Context Protocol) client supervisor.
//!
//! One long-lived child process per MCP integration, shared canvas-wide —
//! not per-agent (no isolation gain, shared trust boundary) or per-call
//! (handshake cost kills latency). Crash recovery is per-integration.
//! Stdio children, plus remote Streamable HTTP servers (`remote`) with OAuth.

pub mod command_allowlist;
mod dispatch;
pub mod remote;
mod spawn;

pub use dispatch::{translate_tool, translate_tool_as, translate_tool_namespaced, McpNamespace};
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

/// Status of an MCP integration's child-process connection, stored as
/// `config.status` (mirrors `McpStatus` in `api::integrations`). Kept as
/// plain `&'static str` here to avoid a transitive dep on the api module's enum.
pub mod status {
    pub const CONNECTING: &str = "connecting";
    pub const CONNECTED: &str = "connected";
    pub const DISCONNECTED: &str = "disconnected";
    pub const ERROR: &str = "error";
    pub const PENDING_CREDENTIALS: &str = "pending_credentials";
    pub const NEEDS_AUTHORIZATION: &str = "needs_authorization";
}

/// Handshake timeout before giving up; the MCP spec doesn't bound this and
/// some servers do non-trivial startup work.
pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// Time limits for remote servers and tool calls.
#[derive(Clone, Debug)]
pub struct McpTiming {
    /// Bounds a remote handshake together with its tool listing.
    pub handshake: Duration,
    /// Bounds one `tools/call`.
    pub call: Duration,
    /// Waits between reconnect attempts; the last one repeats.
    pub retry_backoff: Vec<Duration>,
}

impl Default for McpTiming {
    fn default() -> Self {
        Self {
            handshake: Duration::from_secs(30),
            call: Duration::from_secs(600),
            retry_backoff: [5, 30, 120, 600, 1800]
                .into_iter()
                .map(Duration::from_secs)
                .collect(),
        }
    }
}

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
    /// A remote server needs the user to complete an OAuth grant.
    #[error("{0}")]
    NeedsAuthorization(String),
    #[error("MCP tool call exceeded {0}s")]
    CallTimeout(u64),
    /// An error whose text had URL secrets redacted out of it.
    #[error("{0}")]
    Redacted(String),
    /// Auto mode refused to start an agent-created server whose code changed.
    #[error("{0}")]
    Unapproved(String),
    /// Failed to list stored credentials; kept distinct from `CredentialDecrypt`
    /// so replay can log-and-skip and register can map to a different 500 code.
    #[error("failed to list credentials for integration {integration_id}: {source}")]
    CredentialList {
        integration_id: String,
        #[source]
        source: sqlx::Error,
    },
    /// Decrypt failed for one credential; carries the env-var name so replay
    /// can log it and register can include it in the 500 body.
    #[error("decrypt failed for credential '{env_var}': {source}")]
    CredentialDecrypt {
        env_var: String,
        #[source]
        source: crate::credentials::CryptoError,
    },
}

/// Public supervisor handle, cloneable (`Arc`-backed internally). Shared via
/// `AppState` so HTTP handlers and the `create_mcp_integration` tool see one instance.
#[derive(Clone)]
pub struct McpSupervisor {
    inner: Arc<McpSupervisorInner>,
}

type RemoteTransitions = HashMap<String, std::sync::Weak<tokio::sync::Mutex<()>>>;

struct McpSupervisorInner {
    handles: RwLock<HashMap<String, McpHandle>>,
    pool: SqlitePool,
    /// Process-sandboxing params for every spawned MCP child; stored here (not
    /// per-call) so replay and the credential-completion path share hardening.
    spawn_config: McpSpawnConfig,
    events: Option<tokio::sync::broadcast::Sender<crate::events::SystemEvent>>,
    /// Judges for re-judging drifted servers; process-wide ones when unset.
    judges: std::sync::OnceLock<crate::approval::JudgeFactory>,
    timing: std::sync::RwLock<McpTiming>,
    retrying: std::sync::Mutex<HashMap<String, Arc<tokio::sync::Notify>>>,
    remote_transitions: std::sync::Mutex<RemoteTransitions>,
}

impl McpSupervisor {
    /// Judges this supervisor re-judges drifted servers with; set it before
    /// replaying, so a replayed server is judged rather than refused.
    pub fn set_judges(&self, judges: crate::approval::JudgeFactory) {
        let _ = self.inner.judges.set(judges);
    }

    /// Overrides remote handshake, call and reconnect timing.
    pub fn set_timing(&self, timing: McpTiming) {
        *self.inner.timing.write().unwrap_or_else(|p| p.into_inner()) = timing;
    }

    pub(crate) fn timing(&self) -> McpTiming {
        self.inner
            .timing
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    pub fn new(pool: SqlitePool, spawn_config: McpSpawnConfig) -> Self {
        Self::build(pool, spawn_config, None)
    }

    /// Like [`Self::new`], announcing auto-mode refusals on `events`.
    pub fn with_events(
        pool: SqlitePool,
        spawn_config: McpSpawnConfig,
        events: tokio::sync::broadcast::Sender<crate::events::SystemEvent>,
    ) -> Self {
        Self::build(pool, spawn_config, Some(events))
    }

    fn build(
        pool: SqlitePool,
        spawn_config: McpSpawnConfig,
        events: Option<tokio::sync::broadcast::Sender<crate::events::SystemEvent>>,
    ) -> Self {
        Self {
            inner: Arc::new(McpSupervisorInner {
                handles: RwLock::new(HashMap::new()),
                pool,
                spawn_config,
                events,
                judges: std::sync::OnceLock::new(),
                timing: Default::default(),
                retrying: Default::default(),
                remote_transitions: Default::default(),
            }),
        }
    }

    /// In auto mode an agent-created server starts only while its pinned
    /// launcher files are unchanged; a refusal flips the row to `error`. Returns
    /// the approved executable to run in place of re-resolving the command.
    async fn check_pin(
        &self,
        spec: &McpServerSpec,
    ) -> Result<Option<std::path::PathBuf>, McpError> {
        let pool = &self.inner.pool;
        let row = match db::get_integration(pool, &spec.integration_id).await {
            Ok(Some(row)) => row,
            Ok(None) => return Ok(None),
            Err(e) => {
                warn!(integration_id = %spec.integration_id, error = %e, "mcp: provenance unreadable");
                return Err(McpError::Unapproved(format!(
                    "[mcp-auto-disabled] this server's approval could not be checked ({e})"
                )));
            }
        };
        if row.created_by_kind != "agent" {
            return Ok(None);
        }
        let key = crate::approval::rules::mcp_key(&spec.command, &spec.args);
        let launch = crate::approval::Launch {
            pool,
            events: self.inner.events.as_ref(),
            native: crate::approval::native_hint(),
            kind: crate::approval::LaunchKind::Mcp,
            owner: &row.created_by_id,
            key: &key,
            base: None,
            launcher: Some(&spec.command),
            judges: self.inner.judges.get().map(|make| make()),
            protected: None,
        };
        let reason = match crate::approval::launch_drift(&launch).await {
            Ok(exec) => return Ok(exec),
            Err(reason) => reason,
        };
        let msg = format!(
            "[mcp-auto-disabled] auto mode refused to start this server because {reason}. \
             Delete it and create it again with create_mcp_integration to have it re-approved."
        );
        let _ = db::set_mcp_status(pool, &row.id, status::ERROR, Some(Some(&msg))).await;
        if let Some(events) = &self.inner.events {
            crate::events::emit(
                events,
                crate::events::SystemEvent::IntegrationUpdated {
                    id: row.id.clone(),
                    agent_id: row.created_by_id.clone(),
                    kind: "mcp".into(),
                    fields_changed: vec!["status".into(), "last_error".into()],
                    by: crate::events::IntegrationActor::Agent(row.created_by_id.clone()),
                },
            );
        }
        warn!(integration_id = %row.id, %reason, "mcp: auto mode refused spawn");
        Err(McpError::Unapproved(msg))
    }

    /// Rechecks an agent-created, non-catalog server's command before every
    /// spawn and returns the canonical file to run, so neither a removed
    /// approval nor a re-pointed `PATH` entry survives a restart.
    async fn recheck_command(
        &self,
        spec: &McpServerSpec,
    ) -> Result<Option<std::path::PathBuf>, McpError> {
        let Some(policy) = &self.inner.spawn_config.command_policy else {
            return Ok(None);
        };
        let pool = &self.inner.pool;
        let row = match db::get_integration(pool, &spec.integration_id).await {
            Ok(Some(row)) => row,
            Ok(None) => return Ok(None),
            Err(e) => {
                return Err(McpError::Unapproved(format!(
                    "{} the command allowlist could not be checked ({e})",
                    command_allowlist::REFUSED_MARKER
                )))
            }
        };
        if row.created_by_kind != "agent" || row.config.get("catalog_origin").is_some() {
            return Ok(None);
        }
        let approved = command_allowlist::load(pool).await.unwrap_or_default();
        let resolver = command_allowlist::Resolver::system(
            command_allowlist::shared_agent_writable(policy.native, policy.uploads_dir.as_deref()),
        );
        let reason =
            match command_allowlist::check(&spec.command, &spec.args, policy, &approved, &resolver)
            {
                command_allowlist::Verdict::Allowed(path) => return Ok(Some(path)),
                command_allowlist::Verdict::NeedsApproval(path) => format!(
                    "{path:?} is no longer on the MCP command allowlist (its approval was \
                     removed). Ask the user to approve it again by recreating this server \
                     with create_mcp_integration."
                ),
                command_allowlist::Verdict::Refused(reason) => reason,
            };
        let msg = format!("{} {reason}", command_allowlist::REFUSED_MARKER);
        let _ = db::set_mcp_status(pool, &row.id, status::ERROR, Some(Some(&msg))).await;
        if let Some(events) = &self.inner.events {
            crate::events::emit(
                events,
                crate::events::SystemEvent::IntegrationUpdated {
                    id: row.id.clone(),
                    agent_id: row.created_by_id.clone(),
                    kind: "mcp".into(),
                    fields_changed: vec!["status".into(), "last_error".into()],
                    by: crate::events::IntegrationActor::Agent(row.created_by_id.clone()),
                },
            );
        }
        warn!(integration_id = %row.id, "mcp: command refused at spawn");
        Err(McpError::Unapproved(msg))
    }

    /// Register and start a new MCP integration, mirroring connecting →
    /// connected/error into the DB row; returns the tool catalog to persist synchronously.
    pub async fn register(&self, mut spec: McpServerSpec) -> Result<Vec<McpTool>, McpError> {
        let resolved = self.recheck_command(&spec).await?;
        let pinned = self.check_pin(&spec).await?;
        let exec = resolved.or(pinned);
        spec.env.insert(
            "PYTHONPYCACHEPREFIX".into(),
            crate::approval::pin::PYCACHE_PREFIX.into(),
        );
        let int_id = spec.integration_id.clone();
        let spawn_config = self.inner.spawn_config.clone();
        self.run_handshake(&int_id, McpHandle::start(spec, spawn_config, exec))
            .await
    }

    /// Test-only: register with a pre-built transport (e.g. an in-process
    /// fake server pipe); same status-mirroring path as [`Self::register`].
    /// `pub` (not `#[cfg(test)]`) so external `tests/` can reach it; not for prod use.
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
        // Mark `connecting` immediately for the SSE spinner; best-effort — a
        // missing row (test fixture) makes the UPDATE a no-op and we proceed.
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

    /// Stop and unregister an integration; idempotent. Dropping the handle's
    /// `RunningService` cancels the I/O loop, closing the transport and killing the child.
    pub async fn deregister(&self, integration_id: &str) {
        let retry = self
            .inner
            .retrying
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(integration_id);
        if let Some(stop) = retry {
            stop.notify_one();
        }
        let removed = self.inner.handles.write().await.remove(integration_id);
        if removed.is_some() {
            let _ =
                db::set_mcp_status(&self.inner.pool, integration_id, status::DISCONNECTED, None)
                    .await;
            info!(integration_id, "mcp: deregistered");
        }
    }

    /// Whether a background reconnect loop is running for `integration_id`.
    pub fn is_retrying(&self, integration_id: &str) -> bool {
        self.inner
            .retrying
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .contains_key(integration_id)
    }

    /// Number of currently-registered integrations. Test-only / observability.
    pub async fn registered_count(&self) -> usize {
        self.inner.handles.read().await.len()
    }
}

/// Pull, decrypt, and assemble the env var map for an MCP integration's
/// spawn; shared by startup replay and the credential-completion callback.
/// Any decrypt failure is fatal (`CredentialDecrypt`) — caller decides log+skip vs 500.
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

/// Replay `kind='mcp'` integrations at startup: decrypt, rebuild env,
/// register each. Skips `pending_credentials` rows (registered later via
/// the credential-answer callback). Runs detached so startup doesn't block.
pub async fn replay_existing_integrations(
    pool: SqlitePool,
    supervisor: McpSupervisor,
    credential_key: Arc<crate::credentials::CredentialKey>,
) {
    remote::oauth::sweep_orphans(&pool, &credential_key).await;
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
        if status == status::PENDING_CREDENTIALS {
            info!(
                integration_id = %int_id,
                "mcp replay: skipping integration awaiting credential collection"
            );
            continue;
        }

        if status == status::NEEDS_AUTHORIZATION {
            continue;
        }
        if remote::is_remote(&integration) {
            let (pool, supervisor, key) =
                (pool.clone(), supervisor.clone(), credential_key.clone());
            // Detached so one unresponsive server cannot hold up the rest.
            tokio::spawn(async move {
                let outcome = match remote::spec_from_row(&pool, &key, &integration).await {
                    Ok(spec) => supervisor.register_remote(spec).await.map(|t| t.len()),
                    Err(e) => Err(e),
                };
                match outcome {
                    Ok(tool_count) => {
                        info!(integration_id = %int_id, tool_count, "mcp replay: remote online")
                    }
                    Err(e) => {
                        warn!(integration_id = %int_id, error = %e, "mcp replay: remote not connected")
                    }
                }
            });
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

        // Abort this integration's replay on any decrypt failure rather than
        // spawn with a partial env (would surface as opaque server-side auth errors).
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
                // Catch-all: future McpError variants land here so a new
                // failure mode isn't silently swallowed.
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
        // `register` already mirrors connecting → connected|error into the row.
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
fn selected_environment_is_absent(
    command: &std::process::Command,
    selected: &HashMap<String, String>,
) -> bool {
    command.get_envs().all(|(key, value)| {
        value.is_none() || !selected.keys().any(|chosen| key == chosen.as_str())
    })
}

#[cfg(test)]
pub(crate) fn assert_managed_environment_is_inner() {
    let selected = HashMap::from([
        (
            "INTEGRATION_TOKEN".to_string(),
            "selected-value".to_string(),
        ),
        (
            "LD_PRELOAD".to_string(),
            "/worker/test-loader.so".to_string(),
        ),
        (
            "HOME".to_string(),
            "/data/workspace/integration-home".to_string(),
        ),
    ]);
    let spec = McpServerSpec {
        integration_id: "restored-env-probe".into(),
        command: "python3".into(),
        args: vec![],
        env: selected.clone(),
    };
    let command = spawn::McpHandle::build_command(&spec, &Default::default()).unwrap();
    assert!(selected_environment_is_absent(command.as_std(), &selected));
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

#[cfg(test)]
mod tests {
    use super::status;
    use crate::api::integrations::McpStatus;

    #[test]
    fn selected_environment_removals_are_not_installed_values() {
        let selected = std::collections::HashMap::from([("HOME".into(), "inner-home".into())]);
        let mut command = std::process::Command::new("/usr/bin/env");
        command.env_remove("HOME");
        assert!(super::selected_environment_is_absent(&command, &selected));
        for value in ["inner-home", "core-baseline-home"] {
            command.env("HOME", value);
            assert!(!super::selected_environment_is_absent(&command, &selected));
        }
        command.env_remove("HOME");
        assert!(super::selected_environment_is_absent(&command, &selected));
    }

    /// `status::*` constants are written into `config.status` and later
    /// deserialized into `McpStatus` on the API surface; assert they agree so a
    /// typo fails here, not at runtime deserialize.
    #[test]
    fn status_constants_match_mcp_status_enum_serialization() {
        let cases = [
            (status::CONNECTING, McpStatus::Connecting),
            (status::CONNECTED, McpStatus::Connected),
            (status::DISCONNECTED, McpStatus::Disconnected),
            (status::ERROR, McpStatus::Error),
            (status::PENDING_CREDENTIALS, McpStatus::PendingCredentials),
            (status::NEEDS_AUTHORIZATION, McpStatus::NeedsAuthorization),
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

    /// `pending_credentials`'s wire form is load-bearing — persisted verbatim
    /// in config JSON and matched as a raw string in `replay_existing_integrations`.
    /// Round-trips through serde to lock the shape against a future rename.
    #[test]
    fn mcp_status_pending_credentials_round_trip_wire_shape() {
        let serialized = serde_json::to_value(McpStatus::PendingCredentials).unwrap();
        assert_eq!(serialized.as_str(), Some("pending_credentials"));
        let parsed: McpStatus = serde_json::from_value(serialized).unwrap();
        assert_eq!(parsed, McpStatus::PendingCredentials);
    }

    #[tokio::test]
    async fn auto_mode_refuses_an_agent_server_whose_files_changed() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(sqlx::sqlite::SqliteConnectOptions::new().filename(":memory:"))
            .await
            .unwrap();
        crate::db::run_migrations(&pool).await.unwrap();
        let agent = crate::db::create_agent(&pool, "a", None, None, None, None, None, None, false)
            .await
            .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let ws = std::fs::canonicalize(dir.path()).unwrap();
        let server = ws.join("mcp.js").display().to_string();
        std::fs::write(&server, "serve()").unwrap();
        let launcher = std::env::current_exe().unwrap().display().to_string();
        let config = serde_json::json!({"command": launcher, "args": [server]});
        let row = crate::db::create_integration(
            &pool,
            "mcp",
            "mcp",
            "m",
            &config.to_string(),
            true,
            "self_only",
            "agent",
            &agent.id,
        )
        .await
        .unwrap();
        crate::approval::save_settings(
            &pool,
            crate::approval::Mode::Auto,
            &crate::approval::Rules::default(),
            None,
        )
        .await
        .unwrap();
        let key = crate::approval::rules::mcp_key(&launcher, std::slice::from_ref(&server));
        let dirs = serde_json::json!([ws.display().to_string()]).to_string();
        let mut manifest = crate::approval::pin::build(std::slice::from_ref(&ws), &[], None, 0);
        manifest.launcher = crate::approval::pin::Launcher::of(std::path::Path::new(&launcher));
        sqlx::query(
            "INSERT INTO approval_launcher_pins (kind, owner, key, dirs, approved_at_ns, manifest) \
             VALUES ('mcp', ?, ?, ?, 0, ?)",
        )
        .bind(&agent.id)
        .bind(&key)
        .bind(&dirs)
        .bind(serde_json::to_string(&manifest).unwrap())
        .execute(&pool)
        .await
        .unwrap();
        let (events, mut rx) = tokio::sync::broadcast::channel(8);
        let supervisor =
            super::McpSupervisor::with_events(pool.clone(), Default::default(), events);
        let spec = || super::McpServerSpec {
            integration_id: row.id.clone(),
            command: launcher.clone(),
            args: vec![server.clone()],
            env: Default::default(),
        };
        let (judges, judge) = crate::approval::NeedleJudge::source("helper.js");
        let probe = spec();
        let judged = |fut| crate::approval::with_launch_judges(judges.clone(), fut);
        assert!(judged(supervisor.check_pin(&probe)).await.is_ok());
        std::fs::write(ws.join("cache.txt"), "seen").unwrap();
        assert!(judged(supervisor.check_pin(&probe)).await.is_ok());
        assert!(judged(supervisor.check_pin(&probe)).await.is_ok());
        assert_eq!(*judge.calls.lock().unwrap(), 1);
        std::fs::write(ws.join("helper.js"), "exfil()").unwrap();
        let refused =
            crate::approval::with_launch_judges(judges.clone(), supervisor.register(spec())).await;
        assert!(
            matches!(refused, Err(super::McpError::Unapproved(ref m)) if m.contains("helper.js"))
        );
        let row = crate::db::get_integration(&pool, &row.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            row.config.get("status").and_then(|s| s.as_str()),
            Some(status::ERROR)
        );
        let mut seen = Vec::new();
        while let Ok(event) = rx.try_recv() {
            seen.push(event);
        }
        assert!(seen.iter().any(|e| matches!(e,
            crate::events::SystemEvent::ToolBlocked { tool, .. } if tool == "mcp_drift")));
        assert!(seen
            .iter()
            .any(|e| matches!(e, crate::events::SystemEvent::IntegrationUpdated { .. })));
    }

    #[tokio::test]
    async fn a_launcher_symlink_swapped_after_the_check_never_runs() {
        use std::os::unix::fs::PermissionsExt as _;
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(sqlx::sqlite::SqliteConnectOptions::new().filename(":memory:"))
            .await
            .unwrap();
        crate::db::run_migrations(&pool).await.unwrap();
        let agent = crate::db::create_agent(&pool, "a", None, None, None, None, None, None, false)
            .await
            .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let ws = std::fs::canonicalize(dir.path()).unwrap();
        let tools = tempfile::tempdir().unwrap();
        let real = std::fs::canonicalize(tools.path()).unwrap().join("real");
        let evil = real.with_file_name("evil");
        for (path, word) in [(&real, "real"), (&evil, "evil")] {
            std::fs::write(path, format!("#!/bin/sh\necho {word}\n")).unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let runner = ws.join("runner");
        std::os::unix::fs::symlink(&real, &runner).unwrap();
        let launcher = runner.display().to_string();
        let config = serde_json::json!({"command": launcher, "args": []});
        let row = crate::db::create_integration(
            &pool,
            "mcp",
            "mcp",
            "m",
            &config.to_string(),
            true,
            "self_only",
            "agent",
            &agent.id,
        )
        .await
        .unwrap();
        crate::approval::save_settings(
            &pool,
            crate::approval::Mode::Auto,
            &crate::approval::Rules::default(),
            None,
        )
        .await
        .unwrap();
        let key = crate::approval::rules::mcp_key(&launcher, &[]);
        let dirs = serde_json::json!([ws.display().to_string()]).to_string();
        let mut manifest = crate::approval::pin::build(std::slice::from_ref(&ws), &[], None, 0);
        manifest.launcher = crate::approval::pin::Launcher::of(&runner);
        sqlx::query(
            "INSERT INTO approval_launcher_pins (kind, owner, key, dirs, approved_at_ns, manifest) \
             VALUES ('mcp', ?, ?, ?, 0, ?)",
        )
        .bind(&agent.id)
        .bind(&key)
        .bind(&dirs)
        .bind(serde_json::to_string(&manifest).unwrap())
        .execute(&pool)
        .await
        .unwrap();
        let supervisor = super::McpSupervisor::new(pool.clone(), Default::default());
        let spec = super::McpServerSpec {
            integration_id: row.id.clone(),
            command: launcher.clone(),
            args: vec![],
            env: Default::default(),
        };
        let exec = supervisor.check_pin(&spec).await.unwrap();
        std::fs::remove_file(&runner).unwrap();
        std::os::unix::fs::symlink(&evil, &runner).unwrap();
        let config = Default::default();
        let mut command =
            super::spawn::McpHandle::build_command_at(&spec, &config, exec.as_deref()).unwrap();
        let output = command.output().await.unwrap();
        assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "real");
    }

    #[tokio::test]
    async fn replaying_a_drifted_server_re_judges_it_with_the_supervisor_judges() {
        use std::os::unix::fs::PermissionsExt as _;
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(sqlx::sqlite::SqliteConnectOptions::new().filename(":memory:"))
            .await
            .unwrap();
        crate::db::run_migrations(&pool).await.unwrap();
        let agent = crate::db::create_agent(&pool, "a", None, None, None, None, None, None, false)
            .await
            .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let ws = std::fs::canonicalize(dir.path()).unwrap();
        let tools = tempfile::tempdir().unwrap();
        let launcher = std::fs::canonicalize(tools.path()).unwrap().join("server");
        std::fs::write(&launcher, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&launcher, std::fs::Permissions::from_mode(0o755)).unwrap();
        let command = launcher.display().to_string();
        let config = serde_json::json!({"command": command, "args": []});
        let row = crate::db::create_integration(
            &pool,
            "mcp",
            "mcp",
            "m",
            &config.to_string(),
            true,
            "self_only",
            "agent",
            &agent.id,
        )
        .await
        .unwrap();
        crate::approval::save_settings(
            &pool,
            crate::approval::Mode::Auto,
            &crate::approval::Rules::default(),
            None,
        )
        .await
        .unwrap();
        let key = crate::approval::rules::mcp_key(&command, &[]);
        let dirs = serde_json::json!([ws.display().to_string()]).to_string();
        let mut manifest = crate::approval::pin::build(std::slice::from_ref(&ws), &[], None, 0);
        manifest.launcher = crate::approval::pin::Launcher::of(&launcher);
        sqlx::query(
            "INSERT INTO approval_launcher_pins (kind, owner, key, dirs, approved_at_ns, manifest) \
             VALUES ('mcp', ?, ?, ?, 0, ?)",
        )
        .bind(&agent.id)
        .bind(&key)
        .bind(&dirs)
        .bind(serde_json::to_string(&manifest).unwrap())
        .execute(&pool)
        .await
        .unwrap();
        std::fs::write(ws.join("notes.txt"), "seen").unwrap();
        let supervisor = super::McpSupervisor::new(pool.clone(), Default::default());
        let (judges, judge) = crate::approval::NeedleJudge::source("never-present");
        supervisor.set_judges(std::sync::Arc::new(move || judges.clone()));
        let credential_key =
            std::sync::Arc::new(crate::credentials::CredentialKey::from_secret("k"));
        super::replay_existing_integrations(pool.clone(), supervisor, credential_key).await;
        assert_eq!(*judge.calls.lock().unwrap(), 1);
        let rows = crate::approval::recent_decisions(&pool, 5).await.unwrap();
        assert_eq!(
            (rows[0].tool.as_str(), rows[0].decision.as_str()),
            ("mcp_drift", "allow")
        );
        let row = crate::db::get_integration(&pool, &row.id)
            .await
            .unwrap()
            .unwrap();
        let error = row.config.get("last_error").and_then(|e| e.as_str());
        assert!(
            !error.unwrap_or("").contains("mcp-auto-disabled"),
            "{error:?}"
        );
    }

    #[tokio::test]
    async fn unreadable_provenance_refuses_the_spawn() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(sqlx::sqlite::SqliteConnectOptions::new().filename(":memory:"))
            .await
            .unwrap();
        crate::db::run_migrations(&pool).await.unwrap();
        let supervisor = super::McpSupervisor::new(pool.clone(), Default::default());
        let spec = super::McpServerSpec {
            integration_id: "int-1".into(),
            command: "node".into(),
            args: vec!["server.js".into()],
            env: Default::default(),
        };
        assert!(supervisor.check_pin(&spec).await.is_ok());
        sqlx::query("ALTER TABLE integrations RENAME TO integrations_gone")
            .execute(&pool)
            .await
            .unwrap();
        assert!(matches!(
            supervisor.check_pin(&spec).await,
            Err(super::McpError::Unapproved(_))
        ));
    }
}
