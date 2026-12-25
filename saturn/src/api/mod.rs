mod agents;
pub mod auth;
pub mod auth_codex;
mod auth_github;
mod authorization;
mod backup;
mod callbacks;
mod canvases;
pub(crate) mod custom_providers;
pub mod demos;
mod dispatcher;
mod events;
mod files;
mod graph;
mod history;
mod host_grants;
mod members;
// Public so test crates can construct the typed configs; already the wire shape.
pub mod integrations;
mod mcp_commands;
mod mcp_oauth;
mod messages;
mod models;
pub(crate) mod oauth_common;
mod operator;
mod provider_keys;
mod rtk;
pub(crate) mod scene_resources;
mod scenes;
mod settings;
mod skills;
mod tier_heal;
mod tool_approval;
pub(crate) use provider_keys::refresh_model_listing;
pub use provider_keys::refresh_model_listings;
pub use tier_heal::{heal_broken_tiers, LastHeal};
mod uploads;
mod web_search;
pub(crate) mod webhooks;
mod work;
mod workstreams;

use crate::config::ResolvedTiers;
use crate::credentials::CredentialKey;
use crate::events::EventBus;
use crate::mcp::McpSupervisor;
use crate::provider_keys::ProviderKeys;
use crate::Config;
use crate::InterruptMap;
use std::sync::{Mutex, RwLock};

/// Operator pause flag for API handlers + dispatcher loop. `paused` gates
/// every tick; `paused_since` set/cleared on pause/resume. In-memory only.
#[derive(Debug, Default)]
pub struct DispatcherControl {
    pub paused: bool,
    pub paused_since: Option<i64>,
    /// Held by each scan for ready agents, and by whatever must keep one away.
    pub scan_gate: Arc<tokio::sync::Mutex<()>>,
}
use axum::extract::{DefaultBodyLimit, FromRef};
use axum::http::StatusCode;
use axum::middleware;
use axum::response::{IntoResponse, Response};
use axum::Router;
use axum_extra::extract::cookie::Key;
use sqlx::SqlitePool;
use std::sync::Arc;

/// Shared state for all API handlers.
#[derive(Clone)]
pub struct AppState {
    pub pool: SqlitePool,
    pub config: Arc<Config>,
    pub events: EventBus,
    pub interrupt_map: InterruptMap,
    pub session_key: Key,
    pub credential_key: Arc<CredentialKey>,
    /// Per-canvas long-lived MCP child-process owner.
    pub mcp: McpSupervisor,
    pub demos: demos::DemoRegistry,
    /// Same instance the dispatcher polls with — held so REST `DELETE` can
    /// cancel an in-flight poll now, not after `timeout_seconds`.
    pub watcher: crate::watcher::WatcherRuntime,
    /// Shared pause flag; dispatcher reads at top-of-tick, pause/resume routes write it.
    pub dispatcher_control: Arc<Mutex<DispatcherControl>>,
    /// Live dispatcher concurrency cap; a settings write wakes the dispatcher.
    pub dispatcher_cap: Arc<std::sync::atomic::AtomicUsize>,
    /// BYOK provider API keys — written by `/api/v1/provider-keys`, read by
    /// the genai resolver on every dispatch (reads uncontended in practice).
    pub provider_keys: Arc<RwLock<ProviderKeys>>,
    /// DB-overlaid tier model + default-tier settings; written via the
    /// settings endpoints, read per turn to resolve tier alias → model string.
    pub tiers: Arc<RwLock<ResolvedTiers>>,
    /// Live per-dispatch model override map, shared with the genai resolver;
    /// custom-provider CRUD rewrites it so new models dispatch with no restart.
    pub models_overrides: Arc<RwLock<crate::config::ModelOverridesMap>>,
    /// Per-model context overrides keyed by resolved genai model string;
    /// settings writes swap it live, dispatcher reads it per turn.
    pub model_context: Arc<RwLock<crate::config::ModelContextOverrides>>,
    /// Serializes the read-modify-write of the single overrides blob so
    /// concurrent POST/DELETE writes can't drop each other's entries.
    pub model_context_write: Arc<tokio::sync::Mutex<()>>,
    /// Models discovered from every provider in `DISCOVERY_PROVIDERS`.
    pub discovered_models: Arc<RwLock<crate::model_discovery::DiscoveredModels>>,
    /// What the last tier heal saw. Held by each heal and tier write: an
    /// overlapping heal could persist a pick that is no longer wanted.
    pub last_heal: Arc<tokio::sync::Mutex<LastHeal>>,
    /// 60s-cached GitHub reconcile snapshot; status reads through it,
    /// GitHub-mutating routes invalidate it.
    pub github_reconcile: crate::github_reconcile::ReconcileCache,
    /// 60s-cached PAT validity probe, invalidated the same way.
    pub github_pat_reconcile: crate::github_reconcile::PatReconcileCache,
    /// Reloads the credential state above when another canvas runtime wrote
    /// the shared user store; checked on every API request.
    pub user_store: crate::user_store_sync::UserStoreSync,
    /// In-flight Codex sign-in; the callback listener answers on its own port
    /// and reads the pending PKCE verifier from here.
    pub codex_login: auth_codex::CodexLoginState,
}

impl AppState {
    fn is_valid_scout_model(&self, value: &str) -> bool {
        settings::tier_keys(value).is_some()
            || (value != "@chat" && self.is_valid_model_value(value))
    }

    /// `Config::is_valid_model_value` plus runtime-discovered ids and the live
    /// override map. A `<ns>::<model>` without a map entry has no endpoint or
    /// key of its own and would dispatch on the adapter's BYOK slot.
    pub fn is_valid_model_value(&self, value: &str) -> bool {
        let model = self.config.resolve_model(value);
        if let Some(entry) = read(&self.models_overrides).get(&model) {
            return !entry.retired;
        }
        self.config.is_valid_model_value(value)
            || crate::model_discovery::find_discovered(&read(&self.discovered_models), value)
                .is_some()
    }
}

/// `axum_extra`'s `SignedCookieJar` extractor reads its `Key` from state via `FromRef`.
impl FromRef<AppState> for Key {
    fn from_ref(state: &AppState) -> Self {
        state.session_key.clone()
    }
}

/// An error reply: `status` with JSON body `{"error": message, "code": code}`.
#[derive(Debug)]
pub(crate) struct ApiError {
    pub status: StatusCode,
    pub code: String,
    pub message: String,
}

impl ApiError {
    pub fn new(status: StatusCode, code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            status,
            code: code.into(),
            message: message.into(),
        }
    }

    pub fn bad_request(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, code, message)
    }

    pub fn not_found(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::new(StatusCode::NOT_FOUND, code, message)
    }

    pub fn conflict(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::new(StatusCode::CONFLICT, code, message)
    }

    pub fn agent_not_found() -> Self {
        Self::not_found("not_found", "Agent not found")
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        #[derive(serde::Serialize)]
        struct Body<'a> {
            error: &'a str,
            code: &'a str,
        }
        let body = Body {
            error: &self.message,
            code: &self.code,
        };
        (self.status, axum::Json(body)).into_response()
    }
}

/// Logs the real error server-side; the client sees a generic 500.
impl From<sqlx::Error> for ApiError {
    fn from(e: sqlx::Error) -> Self {
        tracing::error!("Database error: {}", e);
        Self::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "db_error",
            "Internal database error",
        )
    }
}

fn db_error(e: sqlx::Error) -> Response {
    ApiError::from(e).into_response()
}

fn error_response(status: StatusCode, code: &str, message: &str) -> Response {
    ApiError::new(status, code, message).into_response()
}

async fn ensure_agent_exists(state: &AppState, id: &str) -> Result<(), ApiError> {
    if !crate::db::agent_exists(&state.pool, id).await? {
        return Err(ApiError::agent_not_found());
    }
    Ok(())
}

/// Loads an agent or the canonical 404/500 response.
async fn require_agent(pool: &SqlitePool, id: &str) -> Result<crate::db::Agent, Response> {
    match crate::db::get_agent(pool, id).await {
        Ok(Some(agent)) => Ok(agent),
        Ok(None) => Err(ApiError::agent_not_found().into_response()),
        Err(e) => Err(db_error(e)),
    }
}

/// Upper bound for `limit` on paginated queries — caps rows per response.
const MAX_PAGINATION_LIMIT: i64 = 500;

/// Validate `limit`/`offset` on paginated endpoints; 400 on violation.
#[allow(clippy::result_large_err)]
fn validate_pagination(limit: i64, offset: i64) -> Result<(), Response> {
    let message = if offset < 0 {
        "offset must be >= 0".to_string()
    } else if limit <= 0 {
        "limit must be > 0".to_string()
    } else if limit > MAX_PAGINATION_LIMIT {
        format!("limit must be <= {}", MAX_PAGINATION_LIMIT)
    } else {
        return Ok(());
    };
    Err(ApiError::bad_request("invalid_query_param", message).into_response())
}

/// Loads an agent; 404 `not_found` / 409 `agent_terminated` (detail from
/// `terminated_message`). Codes/statuses are API contract — preserve them.
#[allow(clippy::result_large_err)]
pub(crate) async fn require_live_agent(
    pool: &SqlitePool,
    id: &str,
    terminated_message: &str,
) -> Result<crate::db::Agent, Response> {
    let agent = require_agent(pool, id).await?;
    if agent.status == crate::db::AgentStatus::Terminated {
        return Err(ApiError::conflict("agent_terminated", terminated_message).into_response());
    }
    Ok(agent)
}

/// `require_live_agent` + ephemeral-fork rejection, for endpoints forking a
/// *persistent* agent. Caller supplies code prefix + details; helper owns
/// `<prefix>_{not_found,terminated,is_ephemeral_fork}` / 404/400/400 — API contract.
#[allow(clippy::result_large_err)]
pub(crate) async fn require_live_persistent_agent(
    pool: &SqlitePool,
    id: &str,
    code_prefix: &str,
    not_found_detail: &str,
    terminated_detail: &str,
    fork_detail: &str,
) -> Result<crate::db::Agent, Response> {
    let error = match crate::db::get_agent(pool, id).await {
        Ok(Some(a)) if a.status == crate::db::AgentStatus::Terminated => {
            ApiError::bad_request(format!("{code_prefix}_terminated"), terminated_detail)
        }
        Ok(Some(a)) if a.ephemeral_parent_id.is_some() => {
            ApiError::bad_request(format!("{code_prefix}_is_ephemeral_fork"), fork_detail)
        }
        Ok(Some(a)) => return Ok(a),
        Ok(None) => ApiError::not_found(format!("{code_prefix}_not_found"), not_found_detail),
        Err(e) => ApiError::from(e),
    };
    Err(error.into_response())
}

/// Read guard that ignores poisoning; writers never leave partial state.
pub(crate) fn read<T>(lock: &RwLock<T>) -> std::sync::RwLockReadGuard<'_, T> {
    lock.read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Write guard that ignores poisoning, so a panic elsewhere drops no update.
fn write<T>(lock: &RwLock<T>) -> std::sync::RwLockWriteGuard<'_, T> {
    lock.write()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Verify each path canonicalizes to a location inside `uploads_dir`.
/// Plain-string error so HTTP and tool callers can shape it independently.
pub(crate) fn validate_attachments_in_uploads_dir(
    paths: &[String],
    uploads_dir: &str,
) -> Result<(), String> {
    let canonical_dir = std::fs::canonicalize(uploads_dir)
        .map_err(|_| "Upload directory not configured".to_string())?;
    for path in paths {
        let canonical_path =
            std::fs::canonicalize(path).map_err(|_| format!("Attachment '{}' not found", path))?;
        if !canonical_path.starts_with(&canonical_dir) {
            return Err(format!("Attachment '{}' is not in upload directory", path));
        }
    }
    Ok(())
}

/// Liveness probe: 200 once the HTTP server accepts requests.
async fn health() -> &'static str {
    "ok"
}

/// Build the API router with all route groups.
pub fn router(state: AppState) -> Router {
    let max_upload_bytes = state.config.uploads.max_file_size_bytes;

    // `route_layer` only gates routes registered before it; later merges are ungated.
    let mcp_launches = mcp_oauth::Launches::default();
    let authed = Router::new()
        .merge(agents::routes())
        .merge(demos::routes())
        .merge(messages::routes())
        .merge(scenes::routes())
        .merge(scene_resources::routes())
        .merge(callbacks::routes())
        .merge(canvases::routes())
        .merge(members::routes())
        .merge(history::routes())
        .merge(workstreams::routes())
        .merge(graph::routes())
        .merge(work::routes())
        .merge(events::routes())
        .merge(settings::routes())
        .merge(authorization::routes())
        .merge(tool_approval::routes())
        .merge(rtk::routes())
        .merge(uploads::routes(max_upload_bytes))
        .merge(backup::routes())
        .merge(skills::routes())
        .merge(files::routes())
        .merge(integrations::routes())
        .merge(mcp_oauth::authed_routes(mcp_launches.clone()))
        .merge(provider_keys::routes())
        .merge(host_grants::routes())
        .merge(mcp_commands::routes())
        .merge(web_search::routes())
        .merge(custom_providers::routes())
        .merge(models::routes())
        .merge(dispatcher::routes())
        .merge(auth::authed_routes())
        .merge(auth_github::authed_routes())
        // Absent unless self-hosted: the client reads the 404 as "unavailable".
        .merge(if state.config.selfhost.codex_oauth {
            auth_codex::routes()
        } else {
            Router::new()
        })
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            operator::require_authority,
        ))
        .route_layer(middleware::from_fn_with_state(
            auth::MemberGate::new(state.clone()),
            auth::require_member,
        ))
        .merge(
            members::access_routes()
                .route_layer(middleware::from_fn_with_state(
                    auth::MemberGate::new(state.clone()),
                    auth::require_member,
                ))
                .route_layer(middleware::from_fn_with_state(
                    state.clone(),
                    operator::reject_foreign_origin,
                )),
        )
        // Accepting an invite is open to any logged-in user: it is how a
        // non-member becomes one.
        .merge(
            members::accept_routes().route_layer(middleware::from_fn_with_state(
                state.clone(),
                operator::require_authority,
            )),
        )
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            auth::require_auth,
        ));

    // GitHub OAuth callback is deliberately public: it resolves the session
    // itself, redirecting on missing/stale session instead of a raw 401 JSON.
    let api = Router::new()
        .merge(
            auth::public_routes().route_layer(middleware::from_fn_with_state(
                state.clone(),
                operator::reject_foreign_origin,
            )),
        )
        .merge(operator::routes(&state))
        .merge(
            auth_github::public_routes().route_layer(middleware::from_fn_with_state(
                state.clone(),
                operator::require_callback_authority,
            )),
        )
        .merge(mcp_oauth::callback_routes(mcp_launches))
        .merge(authed)
        // Pick up credential changes another canvas runtime made in the
        // shared user store before any handler reads the in-memory copies.
        .layer(middleware::from_fn_with_state(
            state.clone(),
            refresh_user_store,
        ))
        // /api/v1 ceiling: 1MB
        .layer(DefaultBodyLimit::max(1_048_576));
    // Edge-transit proof gates ALL of /api/v1 (public routes included) when
    // configured; /webhooks stays outside (URL-token auth, no edge cookie).
    #[cfg(feature = "hosted")]
    let api = api.layer(middleware::from_fn_with_state(
        state.clone(),
        auth::require_edge_proof,
    ));

    // `/webhooks/{token}` is public, outside `/api/v1`: external senders
    // can't carry cookies, so auth is the URL token; module caps body at 64KB.
    // `/health` is public too: deploy proxies gate readiness on it, so it must
    // answer without a cookie or edge proof.
    // `path_prefix` ("" by default) moves all three under one public prefix;
    // bare `/health` stays so a supervisor can probe without knowing it.
    let prefix = state.config.api.path_prefix.clone();
    let mut public = Router::new()
        .nest(&state.config.api.api_base(), api)
        .merge(webhooks::routes(&prefix))
        .route("/health", axum::routing::get(health));
    if !prefix.is_empty() {
        public = public.route(&format!("{prefix}/health"), axum::routing::get(health));
    }
    public
        .layer(middleware::from_fn_with_state(
            state.clone(),
            demos::app_host_gate,
        ))
        .with_state(state)
}

/// Start the HTTP API server.
pub async fn serve(state: AppState, host: &str, port: u16) {
    let addr = format!("{}:{}", host, port);
    let listener = tokio::net::TcpListener::bind(&addr)
        .await
        .expect("Failed to bind HTTP server");
    tracing::info!("HTTP API listening on http://{}", addr);
    // A bare `Router` rebuilds its whole route table for every connection.
    let app = router(state).into_make_service();
    axum::serve(undelayed(listener), app).await.unwrap();
}

/// Without this a small SSE frame waits for the previous one's acknowledgement.
fn undelayed(
    listener: tokio::net::TcpListener,
) -> impl axum::serve::Listener<Io = tokio::net::TcpStream, Addr = std::net::SocketAddr> {
    axum::serve::ListenerExt::tap_io(listener, |socket| {
        if let Err(error) = socket.set_nodelay(true) {
            tracing::warn!(%error, "could not set TCP_NODELAY");
        }
    })
}

async fn refresh_user_store(
    axum::extract::State(state): axum::extract::State<AppState>,
    request: axum::extract::Request,
    next: middleware::Next,
) -> axum::response::Response {
    state.user_store.refresh().await;
    next.run(request).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn accepted_connections_send_small_frames_at_once() {
        use axum::serve::Listener;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let _client = tokio::net::TcpStream::connect(address).await.unwrap();
        let (socket, _) = undelayed(listener).accept().await;
        assert!(socket.nodelay().unwrap());
    }

    async fn parts(response: Response) -> (StatusCode, String, String) {
        let status = response.status();
        let content_type = response.headers()[axum::http::header::CONTENT_TYPE].clone();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body = String::from_utf8(body.to_vec()).unwrap();
        (status, content_type.to_str().unwrap().to_string(), body)
    }

    #[tokio::test]
    async fn api_error_renders_the_standard_json_body() {
        let json = "application/json".to_string();
        let reply = parts(ApiError::conflict("agent_terminated", "gone").into_response()).await;
        let body = r#"{"error":"gone","code":"agent_terminated"}"#.to_string();
        assert_eq!(reply, (StatusCode::CONFLICT, json.clone(), body));
        let reply = parts(db_error(sqlx::Error::RowNotFound)).await;
        let body = r#"{"error":"Internal database error","code":"db_error"}"#.to_string();
        assert_eq!(reply, (StatusCode::INTERNAL_SERVER_ERROR, json, body));
    }

    #[tokio::test]
    async fn pagination_rejects_out_of_range_values_in_order() {
        assert!(validate_pagination(MAX_PAGINATION_LIMIT, 0).is_ok());
        for (limit, offset, message) in [
            (0, -1, "offset must be >= 0"),
            (0, 0, "limit must be > 0"),
            (MAX_PAGINATION_LIMIT + 1, 0, "limit must be <= 500"),
        ] {
            let (status, _, body) = parts(validate_pagination(limit, offset).unwrap_err()).await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
            let body: serde_json::Value = serde_json::from_str(&body).unwrap();
            assert_eq!(body["error"], message);
            assert_eq!(body["code"], "invalid_query_param");
        }
    }
}
