//! `/agents/{id}/integrations` REST surface.
//!
//! HTTP integrations are fully wired. MCP / Schedule / Webhook payload shapes
//! are defined here so the visualizer can lock its types, but their POST
//! creation paths return `422 kind_not_yet_implemented` — runtime wiring for
//! those kinds is handled elsewhere.
//!
//! **Access policy:** all endpoints in this module are session-gated, but
//! currently any logged-in user can list/create/update/delete integrations on
//! any agent. The per-agent ownership model is parked alongside multiplayer;
//! revisit when multiplayer resumes.

use super::{db_error, error_response, AppState};
use crate::api::auth::CurrentUser;
use crate::db;
use crate::events::{self, IntegrationActor, SystemEvent};
use crate::tools;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::Json;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::time::Duration;

// =============================================================================
// Public types — payload shapes per §3 of the integrations contract reply.
// Kind-specific config is stored as JSON in `integrations.config` and
// (de)serialized via `IntegrationConfig` here.
// =============================================================================

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UserRef {
    pub id: String,
    pub display_name: String,
}

/// What the API returns. `created_by` and `created_by_agent` are mutually
/// exclusive — derived from the row's `created_by_kind` + `created_by_id`.
#[derive(Debug, Serialize)]
pub struct IntegrationEnvelope {
    pub id: String,
    pub agent_id: String,
    pub kind: String,
    pub name: String,
    pub scope: String,
    pub created_by: Option<UserRef>,
    pub created_by_agent: Option<String>,
    pub created_at: i64,
    pub config: IntegrationConfig,
}

/// Summary form for the list endpoint — envelope without the full config.
/// HTTP integrations include `tool_name` so the UI can label entries.
#[derive(Debug, Serialize)]
pub struct IntegrationSummary {
    pub id: String,
    pub agent_id: String,
    pub kind: String,
    pub name: String,
    pub scope: String,
    pub created_by: Option<UserRef>,
    pub created_by_agent: Option<String>,
    pub created_at: i64,
    /// Status text. For HTTP, this is `credential_status` (set/missing/n_a).
    /// For MCP, `status` (connecting/connected/disconnected/error). For
    /// schedule (enabled/disabled), webhook (active/awaiting_first), and
    /// watcher (enabled/idle/errors/disabled), kind-specific summary.
    pub status: String,
}

/// Tagged enum matching the five integration variants.
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum IntegrationConfig {
    Http(HttpIntegrationConfig),
    Mcp(McpIntegrationConfig),
    Schedule(ScheduleConfig),
    Webhook(WebhookConfig),
    Watcher(WatcherConfig),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HttpIntegrationConfig {
    pub url: String,
    pub method: String,
    #[serde(default)]
    pub headers: HashMap<String, String>,
    pub body_schema: serde_json::Value,
    pub auth_kind: HttpAuthKind,
    pub credential_status: CredentialStatus,
    pub tool_name: String,
    pub tool_description: String,
    /// When set, http_integration resolves the credential by name lookup
    /// against the `credentials` table (`db::get_encrypted_credential_by_name`)
    /// instead of via the `credential_id` FK. Used when the HTTP
    /// integration shares a credential collected by a sibling
    /// integration (e.g., a watcher and an HTTP integration both reusing
    /// the same TELEGRAM_BOT_TOKEN). The stored value is the credential's
    /// `name` column (e.g. `watcher:<id>:TELEGRAM_BOT_TOKEN`).
    ///
    /// Mutually exclusive with `credential_id` semantically — if both
    /// are set, lookup-by-name wins so catalog-installed integrations
    /// can't accidentally fall back to a stale FK.
    #[serde(default)]
    pub credential_lookup_name: Option<String>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum HttpAuthKind {
    None,
    Bearer,
    /// `Authorization: Bot <token>`. Discord uses this scheme (instead of
    /// the more common `Bearer`), as do a handful of other bot-style APIs.
    /// Plumbed through the same `apply_auth` path as Bearer — only the
    /// literal prefix differs.
    Bot,
    ApiKey,
    Basic,
    /// Credential is substituted into the URL via the `{{$credential}}`
    /// placeholder rather than added as a header. Used by APIs that
    /// authenticate via URL path (Telegram bot API:
    /// `https://api.telegram.org/bot{{$credential}}/sendMessage`) or
    /// query string. No `Authorization` header is added; the request
    /// goes out as-is with the substituted URL.
    UrlInline,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CredentialStatus {
    Set,
    Missing,
    #[serde(rename = "n_a")]
    NotApplicable,
}

/// Initial credential status for a freshly-created HTTP integration, before
/// any credential-persistence flow runs. `auth_kind=none` → no credential
/// needed; anything else → caller must supply one later.
pub fn http_credential_status(auth_kind: HttpAuthKind) -> CredentialStatus {
    match auth_kind {
        HttpAuthKind::None => CredentialStatus::NotApplicable,
        // UrlInline is a credential-bearing kind even though it doesn't
        // use a header — same `Missing` until collection completes.
        _ => CredentialStatus::Missing,
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpIntegrationConfig {
    /// `server_target` covers all three transports: stdio command path,
    /// http URL, sse URL. `server_url` was the visualizer's first proposal —
    /// renamed per the contract reply because stdio targets aren't URLs.
    pub server_target: String,
    pub server_kind: McpServerKind,
    #[serde(default)]
    pub available_tools: Vec<String>,
    pub status: McpStatus,
    pub credential_status: CredentialStatus,
    #[serde(default)]
    pub last_error: Option<String>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum McpServerKind {
    Stdio,
    Http,
    Sse,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum McpStatus {
    /// In-flight handshake state. Without this, child-process MCP servers
    /// flicker disconnected→connected on bootstrap.
    Connecting,
    Connected,
    Disconnected,
    Error,
    /// Awaiting user answers for `env_credentials` ask_user prompts before
    /// the supervisor can spawn the child. Wire form is `pending_credentials`;
    /// `replay_existing_integrations` skips rows in this state on startup.
    #[serde(rename = "pending_credentials")]
    PendingCredentials,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScheduleConfig {
    pub cron: String,
    pub message: String,
    #[serde(default)]
    pub next_fire_at: Option<i64>,
    #[serde(default)]
    pub last_fire_at: Option<i64>,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WebhookConfig {
    /// Prepended to the inbound payload when the receiver enqueues an inbox
    /// message. Useful for "User said:" framing on user-paste senders.
    #[serde(default)]
    pub context_prefix: Option<String>,
    /// Path-form URL: `/webhooks/<token>`. The token is the URL-as-capability
    /// secret — anyone who can read this string can fire the webhook. The
    /// visualizer composes the absolute URL by prefixing
    /// `window.location.origin`; the agent receives the absolute URL via the
    /// `create_inbound_webhook` tool response.
    pub url: String,
    /// Most-recent inbound POST timestamp (epoch seconds); null if never received.
    #[serde(default)]
    pub last_received_at: Option<i64>,
}

/// Watcher: agent-defined polling primitive. The scheduler runs
/// `poll_command` every `interval_seconds` (or continuously when the value
/// is 0 — long-poll mode for chat-style triggers). Exit 0 + non-empty
/// stdout fires the agent; empty stdout = no fire = no LLM cost. Solves
/// the "wake on Telegram message" use case where webhooks (need public
/// URL) and schedules (every fire = full LLM dispatch) don't fit.
///
/// Storage convention: timing fields live on the `integrations` row's
/// top-level columns where indexes make scans cheap:
/// - `next_fire_at` (column) → next due time; `list_due_watchers` filters
///   on this via the partial index. Watchers reuse the schedule column —
///   the column is generic, the index is shared, and queries stay O(due).
/// - `last_fire_at` (column) → most recent fire timestamp.
///
/// Watcher-only state (`last_polled_at`, `consecutive_errors`,
/// `last_errors`) lives in this JSON config since it's not shared with
/// other kinds and isn't queried in hot paths.
///
/// Rationale for headline fields:
/// - `interval_seconds=0` is legal and the killer feature: re-issues the
///   poll command immediately after exit. Combined with a generous
///   `timeout_seconds` (Telegram's `getUpdates?timeout=25` etc.), latency
///   becomes process-spawn + RTT, not interval-bound.
/// - `consecutive_errors` drives backoff (`max(interval_seconds, 1) *
///   2^N min 300s`) and auto-disable at 20.
/// - `last_errors` is a ring buffer of last 5 stderr-truncated entries for
///   `list_watchers` debugging.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WatcherConfig {
    /// Shell command run via the `oneshot` sandbox. Exit 0 + non-empty
    /// stdout = fire signal; empty stdout = no fire; non-zero exit =
    /// error path (see `consecutive_errors`).
    pub poll_command: String,
    /// 0 means "reissue immediately after exit" (HTTP long-poll mode).
    /// Otherwise wall-clock seconds between exits and the next start.
    pub interval_seconds: u32,
    /// Inbox message template fired on non-empty stdout. Supports
    /// `{stdout}`, `{timestamp}`, `{watcher_name}` substitutions.
    pub on_fire_message: String,
    /// Per-run hard cap. Default 60s; long-poll watchers typically set
    /// this to 30s+ to fit Telegram's 25s `getUpdates` timeout.
    #[serde(default = "default_watcher_timeout")]
    pub timeout_seconds: u32,
    /// Optional human-readable description for `list_watchers` display.
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Epoch seconds of the most recent poll completion (whether it
    /// fired or not). Distinct from `last_fire_at` (which is on the
    /// integration row's top-level column and only updates on fire).
    #[serde(default)]
    pub last_polled_at: Option<i64>,
    #[serde(default)]
    pub consecutive_errors: u32,
    /// Ring buffer of last 5 stderr-truncated entries (4KB cap each).
    #[serde(default)]
    pub last_errors: Vec<String>,
    /// Credentials referenced by `poll_command`. Each entry maps an env
    /// var name (what the shell sees) to a credential lookup key in the
    /// `credentials` table (e.g., `mcp:<integration_id>:<env_var>` for
    /// reuse from an MCP integration; `watcher:<integration_id>:<env_var>`
    /// for credentials this watcher's `create_watcher` call collected
    /// directly). At poll time `run_watcher_poll` decrypts each and
    /// injects via `OneshotOpts.extra_env` — the agent never sees
    /// plaintext.
    #[serde(default)]
    pub credential_refs: Vec<CredentialRef>,
    /// Diagnostic fields written every poll for in-agent debugging.
    /// `last_errors` only fills on error paths; these capture every poll
    /// outcome so agents can call `list_watchers` and see "polls succeed
    /// but never fire" cases (stuck offset, empty result, etc.) without
    /// shell access to container logs.
    #[serde(default)]
    pub last_poll_outcome: Option<String>,
    #[serde(default)]
    pub last_poll_output: Option<String>,
    #[serde(default)]
    pub last_poll_duration_ms: Option<i64>,
    /// When present, the watcher runs in **http_poll mode**: Saturn performs
    /// the credentialed `request` in-process (so the credential never lands in
    /// any subprocess argv or `/proc/<pid>/environ`) and pipes the response to
    /// the non-credentialed `post_process` shell. Absent = legacy
    /// `poll_command` subprocess mode. Grouped into one optional sub-struct so
    /// adding the mode left every existing `WatcherConfig` literal a single
    /// `http_poll: None` away from compiling. Boxed so the (rarely-set)
    /// http_poll config doesn't bloat every `WatcherConfig` /
    /// `IntegrationConfig::Watcher` value — serde treats `Box<T>` transparently,
    /// so stored configs round-trip unchanged.
    #[serde(default)]
    pub http_poll: Option<Box<HttpPollConfig>>,
}

/// One env var the watcher's `poll_command` will see, sourced from the
/// `credentials` table by name. Stored on `WatcherConfig.credential_refs`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CredentialRef {
    /// Env var name the spawned `poll_command` sees (e.g., `TG_TOKEN`).
    pub name: String,
    /// Stable id of the credential row. Resolution prefers this; it makes
    /// the link survive credential renames and lets delete refcount by id
    /// rather than by an integration-id-embedding name. `None` on legacy
    /// rows written before id-linkage — the startup reconcile backfills it,
    /// and resolution falls back to `source_credential_name` meanwhile.
    #[serde(default)]
    pub source_credential_id: Option<String>,
    /// Fallback lookup key in the `credentials` table, used only when
    /// `source_credential_id` is absent or no longer resolves:
    /// - `mcp:<integration_id>:<env_var>` — reused from an MCP integration.
    /// - `watcher:<integration_id>:<env_var>` — collected by this watcher's
    ///   own `create_watcher` flow via a `watcher_credential` callback.
    pub source_credential_name: String,
}

fn default_true() -> bool {
    true
}

fn default_watcher_timeout() -> u32 {
    60
}

fn default_http_method() -> String {
    "GET".to_string()
}

/// Configuration for an http_poll watcher (see [`WatcherConfig::http_poll`]).
/// All credentialed I/O happens in-process via reqwest; the only shell that
/// runs (`post_process`) is fed the response on stdin and receives NO
/// credential, which is what closes the bot-token-in-`ps`/`environ` leak.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HttpPollConfig {
    /// The credentialed request Saturn performs in-process each poll.
    pub request: WatcherRequest,
    /// Non-credentialed shell, fed the response body on stdin. Must emit a
    /// single JSON object on stdout:
    /// `{ "fire": "<agent-facing payload or empty>", "cursor"?: "<next>", "ack"?: [ {..} ] }`.
    /// `fire` non-empty ⇒ the watcher fires with that payload; `cursor` ⇒
    /// Saturn persists it as the next `{{cursor}}`; each `ack` item ⇒ Saturn
    /// issues `ack_request` for it. The shell sees no credential in its env or
    /// argv — the leak fix.
    pub post_process: String,
    /// Optional credentialed follow-up Saturn issues once per `ack` item
    /// emitted by `post_process` (e.g. Telegram `sendChatAction`). Each
    /// ack item's string fields are templated into the request as `{{key}}`,
    /// alongside `{{$credential}}`.
    #[serde(default)]
    pub ack_request: Option<WatcherRequest>,
    /// Saturn-owned opaque cursor substituted as `{{cursor}}` in `request`
    /// (and `ack_request`). Seeded from `post_process`'s emitted `cursor`.
    /// Non-secret — a pagination token (Telegram's getUpdates offset), never
    /// a credential.
    #[serde(default)]
    pub cursor: Option<String>,
}

/// One HTTP request Saturn performs in-process for an http_poll watcher.
/// `{{$credential}}` (the watcher's single credential) and `{{cursor}}`
/// (non-secret) are substituted just before the request fires; the
/// substituted URL lives only on the request stack frame — never persisted or
/// logged (the stored config keeps the template).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WatcherRequest {
    pub url: String,
    #[serde(default = "default_http_method")]
    pub method: String,
    #[serde(default)]
    pub headers: HashMap<String, String>,
    #[serde(default)]
    pub body: Option<String>,
}

// =============================================================================
// Redacted secret newtype
// =============================================================================

/// Wraps a plaintext credential for transport. `Debug` prints `[REDACTED]` so
/// the value cannot leak via tracing / panic / `dbg!`. Use `as_str()` for the
/// rare server-side read site.
#[derive(Deserialize)]
pub struct PlaintextSecret(String);

impl std::fmt::Debug for PlaintextSecret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PlaintextSecret([REDACTED])")
    }
}

impl PlaintextSecret {
    #[allow(dead_code)] // consumed by the credential-persistence wiring
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

// =============================================================================
// Request bodies
// =============================================================================

// MCP/Schedule/Webhook variant fields aren't read by the current handlers
// (those return 422); they'll be consumed once the runtime wiring lands.
#[allow(dead_code)]
#[derive(Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CreateIntegrationRequest {
    Http {
        name: String,
        url: String,
        method: String,
        #[serde(default)]
        headers: HashMap<String, String>,
        body_schema: serde_json::Value,
        auth_kind: HttpAuthKind,
        /// Plaintext credential — only on create; immediately encrypted
        /// server-side. Omit if `auth_kind = none`.
        #[serde(default)]
        credential_token: Option<PlaintextSecret>,
        tool_name: String,
        tool_description: String,
    },
    Mcp {
        name: String,
        server_target: String,
        server_kind: McpServerKind,
        #[serde(default)]
        credential_token: Option<PlaintextSecret>,
    },
    Schedule {
        name: String,
        cron: String,
        message: String,
    },
    Webhook {
        name: String,
        #[serde(default)]
        context_prefix: Option<String>,
        #[serde(default)]
        shared_secret: Option<PlaintextSecret>,
    },
    Watcher {
        name: String,
        poll_command: String,
        interval_seconds: u32,
        on_fire_message: String,
        #[serde(default = "default_watcher_timeout")]
        timeout_seconds: u32,
        #[serde(default)]
        description: Option<String>,
    },
}

#[derive(Debug, Deserialize)]
pub struct UpdateIntegrationRequest {
    #[serde(default)]
    pub name: Option<String>,
    /// Typed partial config update — kind-discriminated, validated against
    /// the existing integration's kind on apply. Server-derived fields
    /// (auth_kind, credential_status, credential_token) are NOT mutable here.
    #[serde(default)]
    pub config_patch: Option<UpdateIntegrationConfig>,
}

/// Per-kind whitelist of mutable config fields. Field absence (`None`) means
/// "leave alone"; this replaces the previous JSON-merge-with-null-delete model.
/// `deny_unknown_fields` ensures smuggled fields hard-fail rather than being
/// silently accepted.
#[derive(Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum UpdateIntegrationConfig {
    Http {
        #[serde(default)]
        url: Option<String>,
        #[serde(default)]
        method: Option<String>,
        #[serde(default)]
        headers: Option<HashMap<String, String>>,
        #[serde(default)]
        body_schema: Option<serde_json::Value>,
        #[serde(default)]
        tool_name: Option<String>,
        #[serde(default)]
        tool_description: Option<String>,
    },
    // MCP/Schedule/Webhook patch shapes are not yet defined. Until they are,
    // an `update` against a non-http integration with one of these kinds is
    // accepted by the deserializer and rejected by the kind-mismatch check.
    Mcp {},
    Schedule {},
    Webhook {},
}

#[derive(Debug, Deserialize, Default)]
pub struct TestRequest {
    #[serde(default)]
    pub payload: Option<serde_json::Value>,
}

#[derive(Debug, Serialize)]
pub struct TestResponse {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub body_preview: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Coarse failure category. Mirrors the SSE-broadcast `reason` so the
    /// initiator can correlate its 502 envelope with the broadcast event.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failure_category: Option<String>,
}

// =============================================================================
// Routes
// =============================================================================

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route(
            "/agents/{id}/integrations",
            get(list_integrations).post(create_integration),
        )
        .route(
            "/agents/{id}/integrations/{int_id}",
            get(get_integration)
                .put(update_integration)
                .delete(delete_integration),
        )
        .route(
            "/agents/{id}/integrations/{int_id}/test",
            post(test_integration),
        )
}

// =============================================================================
// Handlers
// =============================================================================

async fn list_integrations(
    State(state): State<AppState>,
    Path(agent_id): Path<String>,
) -> Response {
    if let Err(resp) = ensure_agent_exists(&state, &agent_id).await {
        return resp;
    }

    let rows = match db::get_integrations_with_creators_for_agent(&state.pool, &agent_id).await {
        Ok(r) => r,
        Err(e) => return db_error(e),
    };

    let mut out: Vec<IntegrationSummary> = Vec::with_capacity(rows.len());
    for (row, creator_display_name) in rows {
        let (created_by, created_by_agent) = match resolve_creator_with_name(
            &row.created_by_kind,
            &row.created_by_id,
            creator_display_name,
        ) {
            Ok(pair) => pair,
            Err(resp) => return resp,
        };
        let status = derive_status(&row.kind, &row.config);
        out.push(IntegrationSummary {
            id: row.id.clone(),
            agent_id: agent_id.clone(),
            kind: row.kind.clone(),
            name: row.title.clone(),
            scope: row.scope.clone(),
            created_by,
            created_by_agent,
            created_at: row.created_at,
            status,
        });
    }
    Json(out).into_response()
}

async fn get_integration(
    State(state): State<AppState>,
    Path((agent_id, int_id)): Path<(String, String)>,
) -> Response {
    if let Err(resp) = ensure_agent_exists(&state, &agent_id).await {
        return resp;
    }

    let row = match db::get_integration(&state.pool, &int_id).await {
        Ok(Some(r)) => r,
        Ok(None) => {
            return error_response(StatusCode::NOT_FOUND, "not_found", "Integration not found")
        }
        Err(e) => return db_error(e),
    };

    match build_envelope(&state, &agent_id, &row).await {
        Ok(env) => Json(env).into_response(),
        Err(resp) => resp,
    }
}

async fn create_integration(
    State(state): State<AppState>,
    Path(agent_id): Path<String>,
    CurrentUser(user): CurrentUser,
    Json(body): Json<CreateIntegrationRequest>,
) -> Response {
    if let Err(resp) = ensure_agent_exists(&state, &agent_id).await {
        return resp;
    }

    let (kind, name, config_value) = match body {
        CreateIntegrationRequest::Http {
            name,
            url,
            method,
            headers,
            body_schema,
            auth_kind,
            credential_token,
            tool_name,
            tool_description,
        } => {
            // SSRF guard: reject create requests that target non-public
            // hosts (cloud metadata, loopback, RFC1918, link-local, etc.).
            // Mirrors the `create_http_integration` agent-tool gate so the
            // REST surface doesn't admit URLs the agent path would reject.
            if let Err(reason) = validate_url_for_ssrf(&url) {
                return error_response(
                    StatusCode::BAD_REQUEST,
                    "invalid_url",
                    &format!("URL rejected: {}", reason),
                );
            }

            // Validate tool_name format + builtin collision + per-agent
            // collision BEFORE any DB write. The per-agent check was
            // previously skipped on this REST path while the
            // create_http_integration agent tool ran it; deliberate
            // alignment so a single helper governs both entry points and
            // an agent can't mint two HTTP integrations with the same
            // tool_name via REST.
            if let Err(msg) =
                tools::validate_http_integration_tool_name(&state.pool, &agent_id, &tool_name).await
            {
                return error_response(StatusCode::BAD_REQUEST, "invalid_tool_name", &msg);
            }

            // The credential-persistence flow (encrypt + store + status=set)
            // is owned elsewhere. Until that lands we refuse to accept a token
            // here rather than silently dropping it and lying about status.
            if credential_token.is_some() && auth_kind != HttpAuthKind::None {
                return error_response(
                    StatusCode::NOT_IMPLEMENTED,
                    "credential_persistence_not_wired",
                    "Setting credential_token via this endpoint is not yet wired; \
                     create the integration without a token and use the (forthcoming) \
                     credential-set flow.",
                );
            }

            let credential_status = http_credential_status(auth_kind);

            let cfg = HttpIntegrationConfig {
                url,
                method,
                headers,
                body_schema,
                auth_kind,
                credential_status,
                tool_name,
                tool_description,
                credential_lookup_name: None,
            };
            ("http", name, IntegrationConfig::Http(cfg))
        }
        CreateIntegrationRequest::Mcp { .. } => {
            return error_response(
                StatusCode::UNPROCESSABLE_ENTITY,
                "use_agent_tool",
                "MCP integrations are created via the `create_mcp_integration` agent \
                 tool, not REST. The agent specifies the server command, args, and \
                 required env vars; Saturn prompts the user for credentials via ask_user. \
                 Visualizer-driven creation is a follow-on stream.",
            );
        }
        CreateIntegrationRequest::Schedule { .. } => {
            return error_response(
                StatusCode::UNPROCESSABLE_ENTITY,
                "use_agent_tool",
                "Schedule integrations are created via the `create_schedule` agent tool \
                 (recurring or one-shot), not REST. Visualizer-driven creation is a \
                 follow-on stream.",
            );
        }
        CreateIntegrationRequest::Webhook { .. } => {
            return error_response(
                StatusCode::UNPROCESSABLE_ENTITY,
                "use_agent_tool",
                "Webhook integrations are created via the `create_inbound_webhook` agent \
                 tool, not REST. Visualizer-driven creation is a follow-on stream.",
            );
        }
        CreateIntegrationRequest::Watcher { .. } => {
            return error_response(
                StatusCode::UNPROCESSABLE_ENTITY,
                "use_agent_tool",
                "Watcher integrations are created via the `create_watcher` agent tool, \
                 not REST. The agent owns the poll_command; Saturn owns the schedule, \
                 sandbox, and fire-on-non-empty-stdout gate. Visualizer-driven creation \
                 is a follow-on stream.",
            );
        }
    };

    let config_json = match serde_json::to_string(&config_value) {
        Ok(s) => s,
        Err(_) => {
            return error_response(
                StatusCode::BAD_REQUEST,
                "invalid_config",
                "Failed to serialize integration config",
            );
        }
    };

    let row = match db::create_integration(
        &state.pool,
        kind,
        kind, // node_type mirrors kind in this stream
        &name,
        &config_json,
        true, // discoverable
        "self_only",
        "user",
        &user.id,
    )
    .await
    {
        Ok(r) => r,
        Err(e) => return db_error(e),
    };

    // Connect the new integration to the agent so it appears in
    // GET /agents/{id}/integrations.
    if let Err(e) = db::create_agent_integration(&state.pool, &agent_id, &row.id).await {
        return db_error(e);
    }

    events::emit(
        &state.events,
        SystemEvent::IntegrationCreated {
            id: row.id.clone(),
            agent_id: agent_id.clone(),
            kind: kind.to_string(),
            by: IntegrationActor::User(user.id.clone()),
        },
    );

    let envelope = match build_envelope(&state, &agent_id, &row).await {
        Ok(env) => env,
        Err(resp) => return resp,
    };

    // Per the contract reply q10: 201 + envelope. credential_status already
    // lives inside envelope.config for HTTP; clients read it from there.
    (StatusCode::CREATED, Json(envelope)).into_response()
}

async fn update_integration(
    State(state): State<AppState>,
    Path((agent_id, int_id)): Path<(String, String)>,
    CurrentUser(user): CurrentUser,
    Json(body): Json<UpdateIntegrationRequest>,
) -> Response {
    if let Err(resp) = ensure_agent_exists(&state, &agent_id).await {
        return resp;
    }

    let existing = match db::get_integration(&state.pool, &int_id).await {
        Ok(Some(r)) => r,
        Ok(None) => {
            return error_response(StatusCode::NOT_FOUND, "not_found", "Integration not found")
        }
        Err(e) => return db_error(e),
    };

    // Apply typed partial config patch on top of existing config. Kind cannot
    // change — patch's tag must match existing row's kind.
    let merged_config = match body.config_patch.as_ref() {
        Some(patch) => {
            let new_cfg = match apply_config_patch(
                &state.pool,
                &agent_id,
                &existing.kind,
                &existing.config,
                patch,
            )
            .await
            {
                Ok(v) => v,
                Err(resp) => return resp,
            };
            match serde_json::to_string(&new_cfg) {
                Ok(s) => Some(s),
                Err(_) => {
                    return error_response(
                        StatusCode::BAD_REQUEST,
                        "invalid_config",
                        "Failed to re-serialize patched config",
                    );
                }
            }
        }
        None => None,
    };

    let mut fields_changed: Vec<String> = Vec::new();
    if body.name.is_some() {
        fields_changed.push("name".into());
    }
    if body.config_patch.is_some() {
        fields_changed.push("config".into());
    }

    let updated = match db::update_integration(
        &state.pool,
        &int_id,
        body.name.as_deref(),
        merged_config.as_deref(),
        None,
    )
    .await
    {
        Ok(Some(r)) => r,
        Ok(None) => {
            return error_response(StatusCode::NOT_FOUND, "not_found", "Integration not found")
        }
        Err(e) => return db_error(e),
    };

    events::emit(
        &state.events,
        SystemEvent::IntegrationUpdated {
            id: updated.id.clone(),
            agent_id: agent_id.clone(),
            kind: updated.kind.clone(),
            fields_changed,
            by: IntegrationActor::User(user.id.clone()),
        },
    );

    match build_envelope(&state, &agent_id, &updated).await {
        Ok(env) => Json(env).into_response(),
        Err(resp) => resp,
    }
}

async fn delete_integration(
    State(state): State<AppState>,
    Path((agent_id, int_id)): Path<(String, String)>,
    CurrentUser(user): CurrentUser,
) -> Response {
    if let Err(resp) = ensure_agent_exists(&state, &agent_id).await {
        return resp;
    }

    let existing = match db::get_integration(&state.pool, &int_id).await {
        Ok(Some(r)) => r,
        Ok(None) => {
            return error_response(StatusCode::NOT_FOUND, "not_found", "Integration not found")
        }
        Err(e) => return db_error(e),
    };

    match db::delete_integration(&state.pool, &int_id).await {
        Ok(true) => {
            crate::tools::integration_auth::reap_unreferenced_credentials_for_integration(
                &state.pool,
                &existing,
            )
            .await;
            // Reap a watcher's in-flight poll subprocess tree now rather than
            // after `timeout_seconds`. No-op for other kinds / nothing running.
            if existing.kind == "watcher" {
                state.watcher.cancel(&int_id);
            }
            events::emit(
                &state.events,
                SystemEvent::IntegrationDeleted {
                    id: int_id.clone(),
                    agent_id: agent_id.clone(),
                    kind: existing.kind.clone(),
                    by: IntegrationActor::User(user.id.clone()),
                },
            );
            StatusCode::NO_CONTENT.into_response()
        }
        Ok(false) => error_response(StatusCode::NOT_FOUND, "not_found", "Integration not found"),
        Err(e) => db_error(e),
    }
}

async fn test_integration(
    State(state): State<AppState>,
    Path((agent_id, int_id)): Path<(String, String)>,
    body: Option<Json<TestRequest>>,
) -> Response {
    if let Err(resp) = ensure_agent_exists(&state, &agent_id).await {
        return resp;
    }

    let row = match db::get_integration(&state.pool, &int_id).await {
        Ok(Some(r)) => r,
        Ok(None) => {
            return error_response(StatusCode::NOT_FOUND, "not_found", "Integration not found")
        }
        Err(e) => return db_error(e),
    };

    if row.kind != "http" {
        return error_response(
            StatusCode::BAD_REQUEST,
            "unsupported_kind",
            "/test is only supported for HTTP integrations",
        );
    }

    let cfg: HttpIntegrationConfig = match serde_json::from_value(row.config.clone()) {
        Ok(c) => c,
        Err(_) => {
            return error_response(
                StatusCode::BAD_REQUEST,
                "invalid_config",
                "HTTP integration config is malformed",
            );
        }
    };

    let payload = body.map(|Json(b)| b).unwrap_or_default();
    let resp = run_http_test(&cfg, payload.payload).await;
    if !resp.ok {
        // Sanitize for broadcast — the SSE channel reaches every subscriber,
        // so we never include verbatim upstream bodies / error strings here.
        // The detailed `body_preview` stays in the direct caller's response.
        let category = resp
            .failure_category
            .clone()
            .unwrap_or_else(|| "other".to_string());
        events::emit(
            &state.events,
            SystemEvent::IntegrationTestFailed {
                id: row.id.clone(),
                agent_id: agent_id.clone(),
                kind: row.kind.clone(),
                reason: category,
            },
        );
        // 502 for any failure (transport, DNS, TLS, or non-2xx upstream).
        // The detailed envelope (status, body_preview, failure_category) is
        // the response body so the caller can render specifics; the SSE
        // broadcast carries only the coarse category.
        return (StatusCode::BAD_GATEWAY, Json(resp)).into_response();
    }
    Json(resp).into_response()
}

// =============================================================================
// Helpers
// =============================================================================

async fn ensure_agent_exists(state: &AppState, agent_id: &str) -> Result<(), Response> {
    match db::get_agent(&state.pool, agent_id).await {
        Ok(Some(_)) => Ok(()),
        Ok(None) => Err(error_response(
            StatusCode::NOT_FOUND,
            "not_found",
            "Agent not found",
        )),
        Err(e) => Err(db_error(e)),
    }
}

async fn resolve_creator(
    state: &AppState,
    kind: &str,
    id: &str,
) -> Result<(Option<UserRef>, Option<String>), Response> {
    match kind {
        "user" => match db::get_user(&state.pool, id).await {
            Ok(Some(u)) => Ok((
                Some(UserRef {
                    id: u.id,
                    display_name: u.display_name,
                }),
                None,
            )),
            // Orphaned reference (user deleted). Surface the raw id so the
            // visualizer can fall back gracefully without 500ing the request.
            Ok(None) => Ok((
                Some(UserRef {
                    id: id.to_string(),
                    display_name: "(deleted user)".to_string(),
                }),
                None,
            )),
            Err(e) => Err(db_error(e)),
        },
        "agent" => Ok((None, Some(id.to_string()))),
        _ => Err(error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "invalid_creator_kind",
            "Stored created_by_kind is not 'user' or 'agent'",
        )),
    }
}

/// Synchronous variant for the list path where the creator's display_name was
/// already resolved via the SQL JOIN in `get_integrations_with_creators_for_agent`.
/// Avoids the N+1 `get_user` per row that `resolve_creator` otherwise does.
#[allow(clippy::result_large_err)]
fn resolve_creator_with_name(
    kind: &str,
    id: &str,
    display_name: Option<String>,
) -> Result<(Option<UserRef>, Option<String>), Response> {
    match kind {
        "user" => Ok((
            Some(UserRef {
                id: id.to_string(),
                display_name: display_name.unwrap_or_else(|| "(deleted user)".to_string()),
            }),
            None,
        )),
        "agent" => Ok((None, Some(id.to_string()))),
        _ => Err(error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "invalid_creator_kind",
            "Stored created_by_kind is not 'user' or 'agent'",
        )),
    }
}

async fn build_envelope(
    state: &AppState,
    agent_id: &str,
    row: &db::Integration,
) -> Result<IntegrationEnvelope, Response> {
    let (created_by, created_by_agent) =
        resolve_creator(state, &row.created_by_kind, &row.created_by_id).await?;
    let config = parse_config(&row.id, &row.kind, &row.config);
    Ok(IntegrationEnvelope {
        id: row.id.clone(),
        agent_id: agent_id.to_string(),
        kind: row.kind.clone(),
        name: row.title.clone(),
        scope: row.scope.clone(),
        created_by,
        created_by_agent,
        created_at: row.created_at,
        config,
    })
}

/// Derive a one-word status string for the summary list. Best-effort; falls
/// back to "unknown" if config doesn't deserialize.
fn derive_status(kind: &str, config: &serde_json::Value) -> String {
    match kind {
        "http" => match serde_json::from_value::<HttpIntegrationConfig>(config.clone()) {
            Ok(c) => match c.credential_status {
                CredentialStatus::Set => "set".into(),
                CredentialStatus::Missing => "missing".into(),
                CredentialStatus::NotApplicable => "n_a".into(),
            },
            Err(_) => "unknown".into(),
        },
        "mcp" => match serde_json::from_value::<McpIntegrationConfig>(config.clone()) {
            Ok(c) => format!("{:?}", c.status).to_lowercase(),
            Err(_) => "unknown".into(),
        },
        "schedule" => match serde_json::from_value::<ScheduleConfig>(config.clone()) {
            Ok(c) => {
                if c.enabled {
                    "enabled".into()
                } else {
                    "disabled".into()
                }
            }
            Err(_) => "unknown".into(),
        },
        "webhook" => match serde_json::from_value::<WebhookConfig>(config.clone()) {
            Ok(c) => {
                if c.last_received_at.is_some() {
                    "active".into()
                } else {
                    "awaiting_first".into()
                }
            }
            Err(_) => "unknown".into(),
        },
        "watcher" => match serde_json::from_value::<WatcherConfig>(config.clone()) {
            // Status order matters: `disabled` wins over `errors` (an
            // auto-disabled watcher already exhausted its retries; surface
            // the terminal state, not the transient one). `idle` is the
            // never-polled-yet state — distinguished from `enabled` so
            // the UI can show "warming up" before the first run lands.
            Ok(c) => {
                if !c.enabled {
                    "disabled".into()
                } else if c.consecutive_errors > 0 {
                    "errors".into()
                } else if c.last_polled_at.is_none() {
                    "idle".into()
                } else {
                    "enabled".into()
                }
            }
            Err(_) => "unknown".into(),
        },
        _ => "unknown".into(),
    }
}

/// Parse the stored JSON config into a typed `IntegrationConfig`. On parse
/// failure, logs a warning (mirroring `db::row_to_integration`) and returns
/// an `Http` variant with an obviously-broken payload so the UI can still
/// render the envelope and surface the issue.
fn parse_config(id: &str, kind: &str, value: &serde_json::Value) -> IntegrationConfig {
    let parsed: Result<IntegrationConfig, _> =
        match kind {
            "http" => serde_json::from_value::<HttpIntegrationConfig>(value.clone())
                .map(IntegrationConfig::Http),
            "mcp" => serde_json::from_value::<McpIntegrationConfig>(value.clone())
                .map(IntegrationConfig::Mcp),
            "schedule" => serde_json::from_value::<ScheduleConfig>(value.clone())
                .map(IntegrationConfig::Schedule),
            "webhook" => serde_json::from_value::<WebhookConfig>(value.clone())
                .map(IntegrationConfig::Webhook),
            "watcher" => serde_json::from_value::<WatcherConfig>(value.clone())
                .map(IntegrationConfig::Watcher),
            _ => Err(serde::de::Error::custom("unknown kind")),
        };
    match parsed {
        Ok(cfg) => cfg,
        Err(e) => {
            tracing::warn!(
                integration_id = %id,
                kind = %kind,
                error = %e,
                "Integration config failed to parse into typed shape; returning placeholder"
            );
            IntegrationConfig::Http(HttpIntegrationConfig {
                url: String::new(),
                method: String::new(),
                headers: HashMap::new(),
                body_schema: serde_json::json!({}),
                auth_kind: HttpAuthKind::None,
                credential_status: CredentialStatus::NotApplicable,
                tool_name: String::new(),
                tool_description: format!("(corrupt config for kind={})", kind),
                credential_lookup_name: None,
            })
        }
    }
}

/// Apply a typed `UpdateIntegrationConfig` patch on top of the existing
/// config JSON. Validates kind agreement and applies field-by-field; absent
/// `Option` fields are left untouched. Returns the new full config as a
/// `serde_json::Value`.
//
// `Err` is `axum::Response` because the error path constructs a complete
// HTTP response (with body) for the caller to return verbatim — `Response`
// carries `Body` which is genuinely large. The pattern is consistent across
// the api/ module; boxing every Err here would cost an alloc per error
// without removing the underlying Response weight.
#[allow(clippy::result_large_err)]
async fn apply_config_patch(
    pool: &sqlx::SqlitePool,
    agent_id: &str,
    existing_kind: &str,
    existing_config: &serde_json::Value,
    patch: &UpdateIntegrationConfig,
) -> Result<serde_json::Value, Response> {
    // Kind agreement check — patch's tag must match the row.
    let patch_kind = match patch {
        UpdateIntegrationConfig::Http { .. } => "http",
        UpdateIntegrationConfig::Mcp {} => "mcp",
        UpdateIntegrationConfig::Schedule {} => "schedule",
        UpdateIntegrationConfig::Webhook {} => "webhook",
    };
    if patch_kind != existing_kind {
        return Err(error_response(
            StatusCode::BAD_REQUEST,
            "kind_mismatch",
            &format!(
                "config_patch kind '{}' does not match integration kind '{}'",
                patch_kind, existing_kind
            ),
        ));
    }

    match patch {
        UpdateIntegrationConfig::Http {
            url,
            method,
            headers,
            body_schema,
            tool_name,
            tool_description,
        } => {
            let mut cfg: HttpIntegrationConfig = serde_json::from_value(existing_config.clone())
                .map_err(|_| {
                    error_response(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "invalid_config",
                        "Existing HTTP integration config is malformed",
                    )
                })?;
            if let Some(v) = url {
                // SSRF guard on the REST update surface: same gate the
                // `update_http_integration` agent tool applies. Without
                // this, an authenticated user could PUT a benign-created
                // integration's URL to `http://169.254.169.254/...` via
                // the REST CRUD endpoint.
                if let Err(reason) = validate_url_for_ssrf(v) {
                    return Err(error_response(
                        StatusCode::BAD_REQUEST,
                        "invalid_url",
                        &format!("URL rejected: {}", reason),
                    ));
                }
                cfg.url = v.clone();
            }
            if let Some(v) = method {
                cfg.method = v.clone();
            }
            if let Some(v) = headers {
                cfg.headers = v.clone();
            }
            if let Some(v) = body_schema {
                cfg.body_schema = v.clone();
            }
            if let Some(v) = tool_name {
                if v != &cfg.tool_name {
                    if let Err(msg) =
                        tools::validate_http_integration_tool_name(pool, agent_id, v).await
                    {
                        return Err(error_response(
                            StatusCode::BAD_REQUEST,
                            "invalid_tool_name",
                            &msg,
                        ));
                    }
                }
                cfg.tool_name = v.clone();
            }
            if let Some(v) = tool_description {
                cfg.tool_description = v.clone();
            }
            // Re-tag for storage (matches the on-disk shape: kind discriminator
            // sits inside config alongside fields).
            serde_json::to_value(IntegrationConfig::Http(cfg)).map_err(|_| {
                error_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "invalid_config",
                    "Failed to re-serialize patched HTTP config",
                )
            })
        }
        // Patch fields for non-http integration kinds will be added once
        // their runtime wiring lands. Until then a non-http integration
        // cannot exist (creation returns 422), so this branch is
        // unreachable in practice.
        _ => Err(error_response(
            StatusCode::UNPROCESSABLE_ENTITY,
            "kind_not_yet_implemented",
            "Updates for this integration kind are not yet supported",
        )),
    }
}

// =============================================================================
// HTTP test runner — SSRF-hardened
// =============================================================================

/// Headers a caller is NOT allowed to set on the upstream request. They're
/// either credential-bearing (`Authorization`, `Cookie`), routing-sensitive
/// (`Host`, `Proxy-*`), or otherwise impersonation-prone. Comparison is
/// case-insensitive.
const FORBIDDEN_HEADER_PREFIXES: &[&str] = &["proxy-"];
const FORBIDDEN_HEADERS: &[&str] = &["authorization", "cookie", "host"];

fn is_forbidden_header(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    if FORBIDDEN_HEADERS.contains(&lower.as_str()) {
        return true;
    }
    FORBIDDEN_HEADER_PREFIXES
        .iter()
        .any(|p| lower.starts_with(p))
}

// SSRF guard moved to `crate::tools::ssrf_guard`. It's called from this module
// (`run_http_test`), from `create_http_integration` / `update_http_integration`
// (agent-facing surface), and from `http_integration::exec` (runtime invocation),
// so the helpers live in `tools/` where the other agent-callsite code lives.
use crate::tools::ssrf_guard::validate_url_for_ssrf;

/// Make a single HTTP request against an HTTP integration's config. Used by
/// `POST /test`. No template placeholder substitution (callers wanting that
/// path call the actual injected tool from an agent turn).
///
/// SSRF mitigations:
/// - URL must be `http` or `https`.
/// - Host is resolved and rejected if any A/AAAA record is private /
///   loopback / link-local / multicast / etc.
/// - Redirects are disabled (otherwise a 302 to `http://127.0.0.1` would
///   bypass the up-front check).
/// - `Authorization` / `Cookie` / `Host` / `Proxy-*` headers are stripped
///   from `cfg.headers` before the request goes out.
async fn run_http_test(
    cfg: &HttpIntegrationConfig,
    body_override: Option<serde_json::Value>,
) -> TestResponse {
    if let Err(reason) = validate_url_for_ssrf(&cfg.url) {
        return TestResponse {
            ok: false,
            status: None,
            body_preview: None,
            error: Some(format!("URL rejected: {}", reason)),
            failure_category: Some("dns".to_string()),
        };
    }

    let client = match reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
    {
        Ok(c) => c,
        Err(e) => {
            return TestResponse {
                ok: false,
                status: None,
                body_preview: None,
                error: Some(format!("client init failed: {}", e)),
                failure_category: Some("other".to_string()),
            };
        }
    };

    let req = match cfg.method.to_uppercase().as_str() {
        "GET" => client.get(&cfg.url),
        "POST" => client.post(&cfg.url),
        "PUT" => client.put(&cfg.url),
        "PATCH" => client.patch(&cfg.url),
        "DELETE" => client.delete(&cfg.url),
        other => {
            return TestResponse {
                ok: false,
                status: None,
                body_preview: None,
                error: Some(format!("Unsupported HTTP method: {}", other)),
                failure_category: Some("other".to_string()),
            };
        }
    };
    let mut req = req.timeout(Duration::from_secs(10));
    for (k, v) in &cfg.headers {
        if is_forbidden_header(k) {
            continue;
        }
        req = req.header(k, v);
    }
    if let Some(b) = body_override {
        req = req.json(&b);
    }
    match req.send().await {
        Ok(resp) => {
            let status = resp.status().as_u16();
            let body = resp.text().await.unwrap_or_default();
            let preview = if body.len() > 512 {
                let boundary = body.floor_char_boundary(512);
                format!("{}…", &body[..boundary])
            } else {
                body
            };
            let ok = (200..400).contains(&status);
            let failure_category = if ok {
                None
            } else {
                Some(format!("http_status({})", status))
            };
            TestResponse {
                ok,
                status: Some(status),
                body_preview: Some(preview),
                error: None,
                failure_category,
            }
        }
        Err(e) => {
            let category = classify_reqwest_error(&e);
            TestResponse {
                ok: false,
                status: None,
                body_preview: None,
                error: Some(e.to_string()),
                failure_category: Some(category),
            }
        }
    }
}

/// Map a reqwest error to a coarse SSE-broadcast-safe category. Avoids
/// leaking upstream content (server hostnames, path snippets, peer cert
/// subjects, etc.) to all event subscribers.
fn classify_reqwest_error(e: &reqwest::Error) -> String {
    if e.is_timeout() {
        return "timeout".into();
    }
    if e.is_connect() {
        // DNS errors and TCP-level failures both surface as connect errors
        // in reqwest. We can't reliably split DNS from refused-connection
        // without inspecting the source chain string, which would risk
        // leaking content. "dns" is the broader of the two and matches the
        // mapping spec.
        return "dns".into();
    }
    let s = format!("{:?}", e).to_ascii_lowercase();
    if s.contains("tls") || s.contains("certificate") {
        return "tls".into();
    }
    "other".into()
}

#[cfg(test)]
mod watcher_config_tests {
    use super::*;

    fn base_watcher() -> WatcherConfig {
        WatcherConfig {
            poll_command: "echo hi".into(),
            interval_seconds: 0,
            on_fire_message: "fired: {stdout}".into(),
            timeout_seconds: 60,
            description: Some("telegram".into()),
            enabled: true,
            last_polled_at: None,
            consecutive_errors: 0,
            last_errors: vec![],
            credential_refs: vec![],
            last_poll_outcome: None,
            last_poll_output: None,
            last_poll_duration_ms: None,
            http_poll: None,
        }
    }

    #[test]
    fn watcher_config_round_trips_inner_payload() {
        let cfg = base_watcher();
        let value = serde_json::to_value(&cfg).expect("serialize");
        let parsed: WatcherConfig =
            serde_json::from_value(value).expect("inner payload round-trips");
        assert_eq!(parsed.interval_seconds, 0);
        assert_eq!(parsed.timeout_seconds, 60);
        assert_eq!(parsed.description.as_deref(), Some("telegram"));
        assert!(parsed.enabled);
    }

    #[test]
    fn watcher_config_round_trips_through_tagged_wrapper() {
        let tagged = serde_json::json!({
            "kind": "watcher",
            "poll_command": "echo hi",
            "interval_seconds": 0,
            "on_fire_message": "fired: {stdout}",
            "timeout_seconds": 60,
        });
        let wrapped: IntegrationConfig =
            serde_json::from_value(tagged).expect("wrapper round-trips");
        assert!(matches!(wrapped, IntegrationConfig::Watcher(_)));
    }

    #[test]
    fn watcher_config_defaults_apply_when_optional_fields_omitted() {
        let bare = serde_json::json!({
            "poll_command": "echo hi",
            "interval_seconds": 30,
            "on_fire_message": "fired",
        });
        let parsed: WatcherConfig = serde_json::from_value(bare).expect("defaults fill in");
        assert_eq!(parsed.timeout_seconds, 60); // default_watcher_timeout
        assert!(parsed.enabled); // default_true
        assert!(parsed.last_errors.is_empty());
        assert_eq!(parsed.consecutive_errors, 0);
    }

    #[test]
    fn derive_status_idle_before_first_poll() {
        let cfg = serde_json::to_value(base_watcher()).expect("serialize");
        let status = derive_status("watcher", &cfg);
        assert_eq!(status, "idle");
    }

    #[test]
    fn derive_status_enabled_after_successful_poll() {
        let mut w = base_watcher();
        w.last_polled_at = Some(1_700_000_000);
        let cfg = serde_json::to_value(&w).expect("serialize");
        assert_eq!(derive_status("watcher", &cfg), "enabled");
    }

    #[test]
    fn derive_status_errors_when_consecutive_failures_recorded() {
        let mut w = base_watcher();
        w.last_polled_at = Some(1_700_000_000);
        w.consecutive_errors = 3;
        let cfg = serde_json::to_value(&w).expect("serialize");
        assert_eq!(derive_status("watcher", &cfg), "errors");
    }

    #[test]
    fn derive_status_disabled_wins_over_errors() {
        // Auto-disable after 20 errors flips `enabled=false`. Status must
        // surface the terminal state, not the transient one — otherwise
        // a recently-disabled watcher misleadingly shows "errors" forever.
        let mut w = base_watcher();
        w.enabled = false;
        w.consecutive_errors = 20;
        let cfg = serde_json::to_value(&w).expect("serialize");
        assert_eq!(derive_status("watcher", &cfg), "disabled");
    }
}
