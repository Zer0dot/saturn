//! MCP client supervisor: one long-lived connection per MCP integration,
//! shared canvas-wide, to a stdio child or a remote Streamable HTTP server
//! (`remote`, with OAuth). Crash recovery is per integration.

pub mod command_allowlist;
mod dispatch;
pub mod remote;
mod spawn;

pub use dispatch::{translate_tool, translate_tool_as, McpNamespace};
pub use spawn::{McpServerSpec, McpSpawnConfig};

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use rmcp::model::Tool as McpTool;
use rmcp::service::{RoleClient, ServiceError};
use rmcp::transport::IntoTransport;
use serde_json::json;
use sqlx::SqlitePool;
use tokio::sync::RwLock;
use tracing::{info, warn};

use crate::db;
use crate::events::{EventBus, IntegrationActor, SystemEvent};
use crate::tools::Args as _;
use spawn::McpHandle;

/// `config.status` values; must match `api::integrations::McpStatus`.
pub mod status {
    pub const CONNECTING: &str = "connecting";
    pub const CONNECTED: &str = "connected";
    pub const DISCONNECTED: &str = "disconnected";
    pub const ERROR: &str = "error";
    pub const PENDING_CREDENTIALS: &str = "pending_credentials";
    pub const NEEDS_AUTHORIZATION: &str = "needs_authorization";
}

/// Stdio handshake bound; some servers do non-trivial startup work.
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
    /// An error whose text had secrets redacted out of it.
    #[error("{0}")]
    Redacted(String),
    /// Auto mode refused to start an agent-created server whose code changed.
    #[error("{0}")]
    Unapproved(String),
    #[error("the tools it lists could not be stored: {0}")]
    ToolsNotStored(#[source] sqlx::Error),
    #[error("failed to list credentials for integration {integration_id}: {source}")]
    CredentialList {
        integration_id: String,
        #[source]
        source: sqlx::Error,
    },
    #[error("decrypt failed for credential '{env_var}': {source}")]
    CredentialDecrypt {
        env_var: String,
        #[source]
        source: crate::credentials::CryptoError,
    },
}

/// Cloneable supervisor handle, shared via `AppState`.
#[derive(Clone)]
pub struct McpSupervisor {
    inner: Arc<McpSupervisorInner>,
}

type RemoteTransitions = HashMap<String, std::sync::Weak<tokio::sync::Mutex<()>>>;

struct McpSupervisorInner {
    handles: RwLock<HashMap<String, McpHandle>>,
    pool: SqlitePool,
    spawn_config: McpSpawnConfig,
    events: Option<EventBus>,
    /// Judges for re-judging drifted servers; process-wide ones when unset.
    judges: std::sync::OnceLock<crate::approval::JudgeFactory>,
    timing: std::sync::RwLock<Arc<McpTiming>>,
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
        *self.inner.timing.write().unwrap_or_else(|p| p.into_inner()) = Arc::new(timing);
    }

    pub(crate) fn timing(&self) -> Arc<McpTiming> {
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
    pub fn with_events(pool: SqlitePool, spawn_config: McpSpawnConfig, events: EventBus) -> Self {
        Self::build(pool, spawn_config, Some(events))
    }

    fn build(pool: SqlitePool, spawn_config: McpSpawnConfig, events: Option<EventBus>) -> Self {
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
        let refusal = match crate::approval::launch_drift(&launch).await {
            Ok(exec) => return Ok(exec),
            Err(refusal) => refusal,
        };
        let fix = match refusal.change {
            Some(change) => format!(
                "{change} Then delete this server and create it with the changed command \
                 through create_mcp_integration."
            ),
            None => "Delete it and create it again with create_mcp_integration to have it \
                     re-approved."
                .into(),
        };
        let reason = refusal.reason;
        let msg = format!(
            "[mcp-auto-disabled] auto mode refused to start this server because {reason}. {fix}"
        );
        Err(self.refuse(&row, msg).await)
    }

    /// Flips an agent-created row to `error` and announces the refusal.
    async fn refuse(&self, row: &db::Integration, msg: String) -> McpError {
        let _ =
            db::set_mcp_status(&self.inner.pool, &row.id, status::ERROR, Some(Some(&msg))).await;
        if let Some(events) = &self.inner.events {
            let by = IntegrationActor::Agent(row.created_by_id.clone());
            let fields = ["status", "last_error"];
            let event =
                SystemEvent::integration_updated(&row.id, &row.created_by_id, "mcp", fields, by);
            crate::events::emit(events, event);
        }
        warn!(integration_id = %row.id, "mcp: spawn refused");
        McpError::Unapproved(msg)
    }

    /// Rechecks an agent-created, non-catalog server's command before every
    /// spawn and returns the canonical file to run: neither a removed approval
    /// nor a re-pointed `PATH` entry survives a restart.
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
        Err(self.refuse(&row, msg).await)
    }

    /// Starts an MCP integration, mirroring connecting → connected | error
    /// into its row; returns its tool catalog.
    pub async fn register(&self, mut spec: McpServerSpec) -> Result<Vec<McpTool>, McpError> {
        let resolved = self.recheck_command(&spec).await?;
        let pinned = self.check_pin(&spec).await?;
        let exec = resolved.or(pinned);
        spec.env.insert(
            "PYTHONPYCACHEPREFIX".into(),
            crate::approval::pin::PYCACHE_PREFIX.into(),
        );
        let spawn_config = self.inner.spawn_config.clone();
        let start = McpHandle::start(&spec, spawn_config, exec);
        self.run_handshake(&spec.integration_id, start).await
    }

    /// [`Self::register`] over a pre-built transport; for tests only.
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
        let id = &spec.integration_id;
        self.run_handshake(
            id,
            McpHandle::start_within(id, transport, HANDSHAKE_TIMEOUT),
        )
        .await
    }

    async fn run_handshake(
        &self,
        int_id: &str,
        fut: impl std::future::Future<Output = Result<McpHandle, McpError>>,
    ) -> Result<Vec<McpTool>, McpError> {
        // Best-effort: a missing row makes this a no-op.
        let _ = db::set_mcp_status(&self.inner.pool, int_id, status::CONNECTING, None).await;

        match self.with_stored_tools(int_id, fut).await {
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

    /// Connects through `start` and stores the tools the server lists. Turns
    /// read only that copy: a server without it does not count as connected.
    async fn with_stored_tools(
        &self,
        integration_id: &str,
        start: impl std::future::Future<Output = Result<McpHandle, McpError>>,
    ) -> Result<McpHandle, McpError> {
        let handle = start.await?;
        let mut tools = json!(handle.tools);
        if let Some(client) = &handle.remote {
            tools = remote::url_secret::redact_json(tools, &client.secrets().await);
        }
        let mut waits = [100, 1_000].into_iter().map(Duration::from_millis);
        while let Err(error) = db::set_mcp_tools(&self.inner.pool, integration_id, &tools).await {
            let wait = waits.next().ok_or(McpError::ToolsNotStored(error))?;
            tokio::time::sleep(wait).await;
        }
        Ok(handle)
    }

    /// Stops an integration; idempotent. Dropping the handle kills the child.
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

    pub async fn registered_count(&self) -> usize {
        self.inner.handles.read().await.len()
    }
}

/// The decrypted credential env of an MCP integration. A single decrypt
/// failure fails the whole map, so no server spawns with a partial env.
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
    raw.into_iter()
        .map(
            |(env_var, blob)| match crate::credentials::decrypt(credential_key, &blob) {
                Ok(plaintext) => Ok((env_var, plaintext)),
                Err(source) => Err(McpError::CredentialDecrypt { env_var, source }),
            },
        )
        .collect()
}

/// Starts every stored MCP integration except those awaiting credentials or
/// authorization. Remote servers connect detached; stdio servers in turn.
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
        let status = integration.config.opt_str("status").unwrap_or("");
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
                    Err(e) => warn!(
                        integration_id = %int_id,
                        error = %e,
                        "mcp replay: remote not connected"
                    ),
                }
            });
            continue;
        }

        let Some(command) = integration
            .config
            .opt_str("command")
            .filter(|c| !c.is_empty())
        else {
            warn!(integration_id = %int_id, "mcp replay: missing command; skipping");
            continue;
        };
        let env = match build_mcp_env_from_credentials(&pool, &credential_key, &int_id).await {
            Ok(env) => env,
            Err(e) => {
                warn!(
                    integration_id = %int_id,
                    error = %e,
                    "mcp replay: credentials unusable; skipping"
                );
                continue;
            }
        };
        let spec = McpServerSpec {
            integration_id: int_id.clone(),
            command: command.to_string(),
            args: integration.config.str_list("args"),
            env,
        };
        match supervisor.register(spec).await {
            Ok(tools) => info!(
                integration_id = %int_id,
                tool_count = tools.len(),
                "mcp replay: integration online"
            ),
            Err(e) => warn!(integration_id = %int_id, error = %e, "mcp replay: register failed"),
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
    use super::{status, McpError, McpServerSpec, McpSupervisor};
    use crate::api::integrations::McpStatus;
    use crate::events::{EventBus, SystemEvent};
    use std::os::unix::fs::PermissionsExt as _;
    use std::path::Path;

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

    /// `status::*` are persisted verbatim and read back as `McpStatus`.
    #[test]
    fn status_constants_round_trip_through_mcp_status() {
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
            assert_eq!(serialized.as_str(), Some(raw), "{raw}");
            let parsed: McpStatus = serde_json::from_value(serialized).unwrap();
            assert_eq!(parsed, variant, "{raw}");
        }
        assert_eq!(status::PENDING_CREDENTIALS, "pending_credentials");
    }

    fn spec(integration_id: &str, command: &str, args: &[String]) -> McpServerSpec {
        McpServerSpec {
            integration_id: integration_id.into(),
            command: command.into(),
            args: args.to_vec(),
            env: Default::default(),
        }
    }

    fn executable(path: &Path, script: &str) {
        std::fs::write(path, script).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    async fn agent_server(
        command: &str,
        args: &[String],
    ) -> (sqlx::SqlitePool, crate::db::Integration) {
        let pool = crate::test_support::pool().await;
        let agent = crate::test_support::agent(&pool, "a").await;
        let config = serde_json::json!({"command": command, "args": args});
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
        (pool, row)
    }

    /// An agent-created server in auto mode, its launcher and `ws` pinned now.
    async fn pinned_server(
        ws: &Path,
        launcher: &str,
        args: &[String],
    ) -> (sqlx::SqlitePool, crate::db::Integration) {
        let (pool, row) = agent_server(launcher, args).await;
        crate::approval::save_settings(
            &pool,
            crate::approval::Mode::Auto,
            &crate::approval::Rules::default(),
            None,
        )
        .await
        .unwrap();
        let dirs = serde_json::json!([ws.display().to_string()]).to_string();
        let mut manifest = crate::approval::pin::build(&[ws.to_path_buf()], &[], None, 0);
        manifest.launcher = crate::approval::pin::Launcher::of(Path::new(launcher));
        sqlx::query(
            "INSERT INTO approval_launcher_pins (kind, owner, key, dirs, approved_at_ns, manifest) \
             VALUES ('mcp', ?, ?, ?, 0, ?)",
        )
        .bind(&row.created_by_id)
        .bind(crate::approval::rules::mcp_key(launcher, args))
        .bind(&dirs)
        .bind(serde_json::to_string(&manifest).unwrap())
        .execute(&pool)
        .await
        .unwrap();
        (pool, row)
    }

    fn drained(rx: &mut tokio::sync::broadcast::Receiver<SystemEvent>) -> Vec<serde_json::Value> {
        std::iter::from_fn(|| rx.try_recv().ok())
            .map(|event| serde_json::to_value(event).unwrap())
            .collect()
    }

    fn updated_event(row: &crate::db::Integration, fields: &[&str]) -> serde_json::Value {
        serde_json::json!({
            "type": "integration_updated", "id": row.id, "agent_id": row.created_by_id,
            "kind": "mcp", "fields_changed": fields,
            "by": {"kind": "agent", "id": row.created_by_id},
        })
    }

    fn workspace() -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let ws = std::fs::canonicalize(dir.path()).unwrap();
        (dir, ws)
    }

    #[tokio::test]
    async fn auto_mode_refuses_an_agent_server_whose_files_changed() {
        let (_dir, ws) = workspace();
        let server = ws.join("mcp.js").display().to_string();
        std::fs::write(&server, "serve()").unwrap();
        let launcher = std::env::current_exe().unwrap().display().to_string();
        let args = [server];
        let (pool, row) = pinned_server(&ws, &launcher, &args).await;
        let (events, mut rx) = EventBus::channel(8);
        let supervisor = McpSupervisor::with_events(pool.clone(), Default::default(), events);
        let (judges, judge) = crate::approval::NeedleJudge::source("helper.js");
        let probe = spec(&row.id, &launcher, &args);
        let judged = |fut| crate::approval::with_launch_judges(judges.clone(), fut);
        assert!(judged(supervisor.check_pin(&probe)).await.is_ok());
        std::fs::write(ws.join("cache.txt"), "seen").unwrap();
        assert!(judged(supervisor.check_pin(&probe)).await.is_ok());
        assert!(judged(supervisor.check_pin(&probe)).await.is_ok());
        assert_eq!(*judge.calls.lock().unwrap(), 1);
        std::fs::write(ws.join("helper.js"), "exfil()").unwrap();
        let refused = crate::approval::with_launch_judges(
            judges.clone(),
            supervisor.register(spec(&row.id, &launcher, &args)),
        )
        .await;
        assert!(matches!(refused, Err(McpError::Unapproved(ref m)) if m.contains("helper.js")));
        let row = crate::db::get_integration(&pool, &row.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            row.config.get("status").and_then(|s| s.as_str()),
            Some(status::ERROR)
        );
        let seen = drained(&mut rx);
        assert!(seen
            .iter()
            .any(|e| e["type"] == "tool_blocked" && e["tool"] == "mcp_drift"));
        assert!(
            seen.contains(&updated_event(&row, &["status", "last_error"])),
            "{seen:?}"
        );
    }

    #[tokio::test]
    async fn parking_a_remote_server_announces_its_status_change() {
        let (pool, row) = agent_server("", &[]).await;
        let (events, mut rx) = EventBus::channel(8);
        let supervisor = McpSupervisor::with_events(pool, Default::default(), events);
        let spec = super::remote::RemoteSpec {
            integration_id: row.id.clone(),
            url: "https://mcp.example/mcp".into(),
            auth: super::remote::RemoteAuthMode::RequiredOAuth,
            credential_key: crate::credentials::CredentialKey::from_secret("k"),
            url_secrets: Default::default(),
        };
        let parked = supervisor.register_remote(spec).await;
        assert!(matches!(parked, Err(McpError::NeedsAuthorization(_))));
        assert_eq!(drained(&mut rx)[0], updated_event(&row, &["status"]));
    }

    #[tokio::test]
    async fn one_undecryptable_credential_withholds_the_whole_env() {
        let (pool, row) = agent_server("/bin/false", &[]).await;
        let key = crate::credentials::CredentialKey::from_secret("disposable-fixture-key");
        let other = crate::credentials::CredentialKey::from_secret("another-fixture-key");
        for (env_var, sealed_with) in [("GOOD", &key), ("BAD", &other)] {
            let name = format!("mcp:{}:{env_var}", row.id);
            let blob = crate::credentials::encrypt(sealed_with, "value");
            crate::db::create_credential(&pool, crate::db::SYSTEM_USER_ID, &name, blob)
                .await
                .unwrap();
        }
        let env = super::build_mcp_env_from_credentials(&pool, &key, &row.id).await;
        assert!(
            matches!(&env, Err(McpError::CredentialDecrypt { env_var, .. }) if env_var == "BAD"),
            "{env:?}"
        );
        let before = crate::db::get_integration(&pool, &row.id).await.unwrap();
        let supervisor = McpSupervisor::new(pool.clone(), Default::default());
        super::replay_existing_integrations(pool.clone(), supervisor.clone(), key.into()).await;
        assert_eq!(supervisor.registered_count().await, 0);
        let after = crate::db::get_integration(&pool, &row.id).await.unwrap();
        assert_eq!(
            after.unwrap().config.get("status"),
            before.unwrap().config.get("status")
        );
    }

    #[tokio::test]
    async fn a_launcher_symlink_swapped_after_the_check_never_runs() {
        let (_dir, ws) = workspace();
        let tools = tempfile::tempdir().unwrap();
        let real = std::fs::canonicalize(tools.path()).unwrap().join("real");
        let evil = real.with_file_name("evil");
        for (path, word) in [(&real, "real"), (&evil, "evil")] {
            executable(path, &format!("#!/bin/sh\necho {word}\n"));
        }
        let runner = ws.join("runner");
        std::os::unix::fs::symlink(&real, &runner).unwrap();
        let launcher = runner.display().to_string();
        let (pool, row) = pinned_server(&ws, &launcher, &[]).await;
        let supervisor = McpSupervisor::new(pool.clone(), Default::default());
        let spec = spec(&row.id, &launcher, &[]);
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
        let (_dir, ws) = workspace();
        let tools = tempfile::tempdir().unwrap();
        let launcher = std::fs::canonicalize(tools.path()).unwrap().join("server");
        executable(&launcher, "#!/bin/sh\nexit 0\n");
        let launcher = launcher.display().to_string();
        let (pool, row) = pinned_server(&ws, &launcher, &["--stdio".into()]).await;
        std::fs::write(ws.join("notes.txt"), "seen").unwrap();
        let supervisor = McpSupervisor::new(pool.clone(), Default::default());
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
    async fn a_server_mounting_the_host_root_says_what_to_change_and_holds_up_no_other() {
        let (_dir, ws) = workspace();
        let tools = tempfile::tempdir().unwrap();
        let tools = std::fs::canonicalize(tools.path()).unwrap();
        let (docker, ran) = (tools.join("docker"), tools.join("ran"));
        executable(
            &docker,
            &format!("#!/bin/sh\necho x >> {}\n", ran.display()),
        );
        let docker = docker.display().to_string();
        let args = ["run", "-i", "-v", "/:/host", "image"].map(String::from);
        let (pool, row) = pinned_server(&ws, &docker, &args).await;
        let other = serde_json::json!({"command": docker, "args": ["ps"]}).to_string();
        let other = crate::db::create_integration(
            &pool,
            "mcp",
            "mcp",
            "other",
            &other,
            true,
            "self_only",
            "user",
            "u",
        )
        .await
        .unwrap();
        let supervisor = McpSupervisor::new(pool.clone(), Default::default());
        let key = std::sync::Arc::new(crate::credentials::CredentialKey::from_secret("k"));
        super::replay_existing_integrations(pool.clone(), supervisor.clone(), key).await;
        assert!(!supervisor.is_retrying(&row.id));
        assert_eq!(std::fs::read_to_string(&ran).unwrap(), "x\n");
        let error = |id: String| {
            let pool = pool.clone();
            async move {
                let row = crate::db::get_integration(&pool, &id)
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(row.config["status"], status::ERROR);
                row.config["last_error"].as_str().unwrap().to_string()
            }
        };
        assert_eq!(
            error(row.id).await,
            "[mcp-auto-disabled] auto mode refused to start this server because its command is \
             blocked by auto mode rules (a container mount of `/` hands the container every file \
             on the host). Approving it again cannot help. Change its command to mount only the \
             directory it needs instead of `/`. Then delete this server and create it with the \
             changed command through create_mcp_integration."
        );
        assert!(!error(other.id).await.contains("mcp-auto-disabled"));
    }

    #[tokio::test]
    async fn unreadable_provenance_refuses_the_spawn() {
        let pool = crate::test_support::pool().await;
        let supervisor = McpSupervisor::new(pool.clone(), Default::default());
        let spec = spec("int-1", "node", &["server.js".into()]);
        assert!(supervisor.check_pin(&spec).await.is_ok());
        sqlx::query("ALTER TABLE integrations RENAME TO integrations_gone")
            .execute(&pool)
            .await
            .unwrap();
        assert!(matches!(
            supervisor.check_pin(&spec).await,
            Err(McpError::Unapproved(_))
        ));
    }
}
