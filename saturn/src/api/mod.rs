mod agents;
pub mod auth;
mod auth_github;
mod backup;
mod callbacks;
mod custom_providers;
mod dispatcher;
mod events;
mod files;
mod graph;
mod history;
// Public so test crates can construct `WatcherConfig` (and other typed
// configs) when exercising integration-level paths. The structs are also
// the wire shape clients see via `GET /agents/{id}/integrations`, so
// making this `pub` reflects what's already external API.
pub mod integrations;
mod messages;
mod models;
mod provider_keys;
mod settings;
mod skills;
mod uploads;
mod webhooks;
mod workstreams;

use crate::config::ResolvedTiers;
use crate::credentials::CredentialKey;
use crate::events::SystemEvent;
use crate::mcp::McpSupervisor;
use crate::provider_keys::ProviderKeys;
use crate::Config;
use crate::InterruptMap;
use std::sync::{Mutex, RwLock};

/// Operator-controlled pause flag shared between API handlers and the
/// dispatcher loop. `paused` flips on `POST /dispatcher/pause` and gates
/// every step of the dispatcher's per-tick body. `paused_since` is captured
/// the moment the flag flips true (for visualizer "paused 47s ago" UI) and
/// cleared on resume. In-memory only — restart implies unpaused.
#[derive(Debug, Default)]
pub struct DispatcherControl {
    pub paused: bool,
    pub paused_since: Option<i64>,
}
use axum::extract::{DefaultBodyLimit, FromRef};
use axum::http::{header, Method, StatusCode};
use axum::middleware;
use axum::response::{IntoResponse, Response};
use axum::Router;
use axum_extra::extract::cookie::Key;
use sqlx::SqlitePool;
use std::sync::Arc;
use tokio::sync::broadcast;
use tower_http::cors::{AllowOrigin, CorsLayer};

/// Shared state for all API handlers.
#[derive(Clone)]
pub struct AppState {
    pub pool: SqlitePool,
    pub config: Arc<Config>,
    pub events: broadcast::Sender<SystemEvent>,
    pub interrupt_map: InterruptMap,
    pub session_key: Key,
    pub credential_key: Arc<CredentialKey>,
    /// MCP supervisor. Per-canvas long-lived child-process owner;
    /// `create_mcp_integration` and tool-list injection wire into it.
    pub mcp: McpSupervisor,
    /// Watcher runtime — the same instance the dispatcher polls with. Held so
    /// the REST `DELETE` of a watcher integration can cancel its in-flight poll
    /// (reaping the subprocess tree now, not after `timeout_seconds`).
    pub watcher: crate::watcher::WatcherRuntime,
    /// Shared pause flag. Read by the dispatcher loop's top-of-tick gate
    /// and mutated by `POST /dispatcher/pause` + `/resume`.
    pub dispatcher_control: Arc<Mutex<DispatcherControl>>,
    /// BYOK provider API keys (Anthropic / OpenAI / Groq / …). Loaded from
    /// the `credentials` table at startup, written by
    /// `POST/DELETE /api/v1/provider-keys`, read by the genai service-target
    /// resolver on every LLM dispatch. `RwLock` reads are uncontended in
    /// practice (writes are operator-initiated, dispatches are read-only).
    pub provider_keys: Arc<RwLock<ProviderKeys>>,
    /// DB-overlaid tier model + default-tier settings. Loaded from the
    /// `settings` table at startup, written by `POST/DELETE
    /// /api/v1/settings/tier-models` and `POST /api/v1/settings/models/default`.
    /// Read by the dispatcher per turn to resolve the agent's tier alias to
    /// a genai model string. Same hot-path RwLock pattern as `provider_keys`.
    pub tiers: Arc<RwLock<ResolvedTiers>>,
    /// Live per-dispatch model override map (custom-provider model genai-name
    /// → endpoint + decrypted key, plus the built-in/operator entries). Shared
    /// `Arc<RwLock>` with the genai resolver; the `/api/v1/custom-providers`
    /// CRUD handlers rewrite it so new models dispatch on the next call with
    /// no restart. Same hot-path RwLock pattern as `provider_keys`.
    pub models_overrides: Arc<RwLock<crate::config::ModelOverridesMap>>,
}

/// `axum_extra`'s `SignedCookieJar` extractor reads its `Key` from the
/// application state via `FromRef`.
impl FromRef<AppState> for Key {
    fn from_ref(state: &AppState) -> Self {
        state.session_key.clone()
    }
}

/// Standard JSON error response.
#[derive(serde::Serialize)]
struct ApiError {
    error: String,
    code: String,
}

/// Build a 500 response for database errors, logging the real error server-side.
fn db_error(e: sqlx::Error) -> Response {
    tracing::error!("Database error: {}", e);
    error_response(
        StatusCode::INTERNAL_SERVER_ERROR,
        "db_error",
        "Internal database error",
    )
}

/// Upper bound for `limit` on paginated queries. Stops a malformed/malicious
/// caller from asking the DB to return millions of rows in one response.
const MAX_PAGINATION_LIMIT: i64 = 500;

/// Validate `limit` / `offset` query params on paginated endpoints.
/// - `offset` must be >= 0
/// - `limit` must be > 0 and <= MAX_PAGINATION_LIMIT
///
/// Returns a 400 response on violation. `Err` is `Response` (heavy because
/// it carries a `Body`) — boxing it would cost an alloc per error path
/// without removing the underlying Response weight; the API-layer pattern
/// is consistent across the module.
#[allow(clippy::result_large_err)]
fn validate_pagination(limit: i64, offset: i64) -> Result<(), Response> {
    if offset < 0 {
        return Err(error_response(
            StatusCode::BAD_REQUEST,
            "invalid_query_param",
            "offset must be >= 0",
        ));
    }
    if limit <= 0 {
        return Err(error_response(
            StatusCode::BAD_REQUEST,
            "invalid_query_param",
            "limit must be > 0",
        ));
    }
    if limit > MAX_PAGINATION_LIMIT {
        return Err(error_response(
            StatusCode::BAD_REQUEST,
            "invalid_query_param",
            &format!("limit must be <= {}", MAX_PAGINATION_LIMIT),
        ));
    }
    Ok(())
}

/// Load an agent by id and reject if missing or terminated. Centralizes the
/// 404 `not_found` + 409 `agent_terminated` guard reused by every endpoint
/// that mutates an existing live agent (inbox post, priority post, agent
/// update). `terminated_message` is the human-readable detail on the 409 —
/// call sites historically differ in wording ("send messages to" vs "update")
/// so it's a parameter. Error codes and status codes are part of the public
/// API contract — preserve them on changes.
#[allow(clippy::result_large_err)]
pub(crate) async fn require_live_agent(
    pool: &SqlitePool,
    id: &str,
    terminated_message: &str,
) -> Result<crate::db::Agent, Response> {
    match crate::db::get_agent(pool, id).await {
        Ok(Some(a)) if a.status == crate::db::AgentStatus::Terminated => Err(error_response(
            StatusCode::CONFLICT,
            "agent_terminated",
            terminated_message,
        )),
        Ok(Some(a)) => Ok(a),
        Ok(None) => Err(error_response(
            StatusCode::NOT_FOUND,
            "not_found",
            "Agent not found",
        )),
        Err(e) => Err(db_error(e)),
    }
}

/// `require_live_agent` plus an ephemeral-fork rejection, for endpoints that
/// fork off a *persistent* agent (`POST /agents/{id}/ask`,
/// `POST /agents/{id}/use_skill`). Codes differ per endpoint
/// (`target_*` vs `host_*`), so the caller supplies the code prefix and the
/// human-readable details; the helper owns the code shapes
/// (`<prefix>_not_found` / `<prefix>_terminated` / `<prefix>_is_ephemeral_fork`)
/// and the statuses (404 / 400 / 400). Both are part of the public API
/// contract — preserve them on changes.
#[allow(clippy::result_large_err)]
pub(crate) async fn require_live_persistent_agent(
    pool: &SqlitePool,
    id: &str,
    code_prefix: &str,
    not_found_detail: &str,
    terminated_detail: &str,
    fork_detail: &str,
) -> Result<crate::db::Agent, Response> {
    match crate::db::get_agent(pool, id).await {
        Ok(Some(a)) if a.status == crate::db::AgentStatus::Terminated => Err(error_response(
            StatusCode::BAD_REQUEST,
            &format!("{}_terminated", code_prefix),
            terminated_detail,
        )),
        Ok(Some(a)) if a.ephemeral_parent_id.is_some() => Err(error_response(
            StatusCode::BAD_REQUEST,
            &format!("{}_is_ephemeral_fork", code_prefix),
            fork_detail,
        )),
        Ok(Some(a)) => Ok(a),
        Ok(None) => Err(error_response(
            StatusCode::NOT_FOUND,
            &format!("{}_not_found", code_prefix),
            not_found_detail,
        )),
        Err(e) => Err(db_error(e)),
    }
}

/// Verify each path canonicalizes to a location inside `uploads_dir`.
/// Plain-string error so callers (HTTP layer + tool layer) can shape it
/// however they need — HTTP wraps to `(StatusCode, JSON)`, tool returns as-is.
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

/// Helper to build error responses.
fn error_response(status: StatusCode, code: &str, message: &str) -> Response {
    let body = serde_json::to_string(&ApiError {
        error: message.to_string(),
        code: code.to_string(),
    })
    .unwrap();
    (
        status,
        [(axum::http::header::CONTENT_TYPE, "application/json")],
        body,
    )
        .into_response()
}

/// Build the API router with all route groups.
pub fn router(state: AppState) -> Router {
    let max_upload_bytes = state.config.uploads.max_file_size_bytes;
    let import_max_bytes = state.config.database.import_max_bytes;

    // CORS with credentials: methods and headers MUST be enumerated (not Any)
    // when `allow_credentials(true)` is set — the browser spec forbids the
    // combination. The visualizer sends session cookies via fetch/EventSource
    // with `credentials: "include"` / `withCredentials: true`.
    let cors = CorsLayer::new()
        .allow_origin(AllowOrigin::predicate(|origin, _| {
            origin
                .to_str()
                .map(|s| {
                    s == "http://localhost"
                        || s.starts_with("http://localhost:")
                        || s == "http://127.0.0.1"
                        || s.starts_with("http://127.0.0.1:")
                })
                .unwrap_or(false)
        }))
        .allow_credentials(true)
        .allow_methods([
            Method::GET,
            Method::POST,
            Method::PUT,
            Method::DELETE,
            Method::OPTIONS,
        ])
        .allow_headers([header::CONTENT_TYPE, header::ACCEPT, header::AUTHORIZATION]);

    // Routes that require a valid session cookie. `route_layer` is applied
    // only to routes registered BEFORE the call, so the public `/login`
    // route (merged afterward) is NOT gated.
    let authed = Router::new()
        .merge(agents::routes())
        .merge(messages::routes())
        .merge(callbacks::routes())
        .merge(history::routes())
        .merge(workstreams::routes())
        .merge(graph::routes())
        .merge(events::routes())
        .merge(settings::routes())
        .merge(uploads::routes(max_upload_bytes))
        .merge(backup::routes(import_max_bytes))
        .merge(skills::routes())
        .merge(files::routes())
        .merge(integrations::routes())
        .merge(provider_keys::routes())
        .merge(custom_providers::routes())
        .merge(models::routes())
        .merge(dispatcher::routes())
        .merge(auth::authed_routes())
        .merge(auth_github::authed_routes())
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            auth::require_auth,
        ));

    // The GitHub OAuth callback is deliberately public. It handles its own
    // session-cookie resolution internally and redirects to
    // `post_auth_redirect?github_auth=error&code=session_lost` when the session
    // is missing or stale, rather than letting the auth middleware return raw
    // 401 JSON to the browser (which is a terrible UX after a DB reset).
    let api = Router::new()
        .merge(auth::public_routes())
        .merge(auth_github::public_routes())
        .merge(authed)
        .layer(DefaultBodyLimit::max(1_048_576)); // /api/v1 ceiling: 1MB

    // `/webhooks/{token}` is a public, un-authenticated endpoint. It lives
    // outside `/api/v1` so external services (Stripe / Zapier / GitHub /
    // forms) can post without a session cookie. Auth is the URL token. Body
    // limit is set inside the module (64KB, tighter than /api/v1 because
    // anyone with a leaked URL can fire it).
    Router::new()
        .nest("/api/v1", api)
        .merge(webhooks::routes())
        .layer(cors)
        .with_state(state)
}

/// Start the HTTP API server.
pub async fn serve(state: AppState, host: &str, port: u16) {
    let addr = format!("{}:{}", host, port);
    let listener = tokio::net::TcpListener::bind(&addr)
        .await
        .expect("Failed to bind HTTP server");
    tracing::info!("HTTP API listening on http://{}", addr);
    axum::serve(listener, router(state)).await.unwrap();
}
