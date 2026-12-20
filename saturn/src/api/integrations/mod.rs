//! `/agents/{id}/integrations` REST surface.
//!
//! HTTP integrations are fully wired; MCP/Schedule/Webhook payload shapes are
//! defined for the visualizer but POST returns `422 kind_not_yet_implemented`.
//! Slack pairing also requires ownership of both credentials.

pub use crate::tools::http_integration::private_artifact::HttpResponseMode;

mod crud;

#[cfg(test)]
pub(crate) use crud::delete_integration as test_delete_integration;
mod detail;
mod helpers;
mod inventory;
mod membership;
mod read;
mod slack_pair;
mod test_runner;

use super::AppState;
use axum::routing::{get, post};
use crud::{create_integration, delete_integration, update_integration};
use read::{get_integration, list_integrations};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use test_runner::test_integration;

// integrations.config JSON (de)serializes via IntegrationConfig here.

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UserRef {
    pub id: String,
    pub display_name: String,
}

/// What the API returns. `created_by`/`created_by_agent` are mutually
/// exclusive, derived from `created_by_kind` + `created_by_id`.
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
    /// Kind-specific summary: HTTP=`credential_status`, MCP=`status`,
    /// schedule=enabled/disabled, webhook=active/awaiting_first,
    /// watcher=enabled/idle/errors/disabled.
    pub status: String,
    /// Present only for `kind = "schedule"`.
    #[serde(flatten, skip_serializing_if = "Option::is_none")]
    pub schedule: Option<ScheduleSummary>,
}

/// Server-computed schedule timing so clients never parse cron.
#[derive(Debug, Serialize)]
pub struct ScheduleSummary {
    /// RFC 3339; null while disabled or when nothing is due.
    pub next_run_at: Option<String>,
    pub enabled: bool,
}

impl ScheduleSummary {
    pub(crate) fn from_row(row: &crate::db::Integration) -> Option<Self> {
        if row.kind != "schedule" {
            return None;
        }
        let enabled = crate::scheduler::ScheduleView::from_config(&row.config)
            .map(|v| v.enabled)
            .unwrap_or(false);
        Some(Self {
            next_run_at: row
                .next_fire_at
                .filter(|_| enabled)
                .map(crate::api::work::rfc3339),
            enabled,
        })
    }
}

/// Tagged enum matching the five integration variants.
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum IntegrationConfig {
    Http(HttpIntegrationConfig),
    Mcp(McpIntegrationConfig),
    Schedule(ScheduleConfig),
    Webhook(WebhookConfig),
    Watcher(WatcherDetail),
}

#[derive(Debug, Serialize, Deserialize)]
pub struct WatcherDetail {
    #[serde(flatten)]
    config: WatcherConfig,
    #[serde(skip_serializing_if = "Option::is_none")]
    common_install: Option<InstallSummary>,
}

#[derive(Debug, Serialize, Deserialize)]
struct InstallSummary {
    slug: String,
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
    #[serde(default)]
    pub response_mode: HttpResponseMode,
    #[serde(default = "default_response_limit")]
    pub max_response_bytes: u64,
    #[serde(default)]
    pub artifact_owner_id: Option<String>,
    /// When set, resolves the credential by name instead of the `credential_id`
    /// FK — used when this integration reuses a credential collected by a
    /// sibling. If both are set, lookup-by-name wins.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential_lookup_name: Option<String>,
}

fn default_response_limit() -> u64 {
    crate::tools::http_integration::private_artifact::MAX_RESPONSE_BYTES
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum HttpAuthKind {
    None,
    Bearer,
    /// `Authorization: Bot <token>` (Discord and similar bot-style APIs).
    /// Same `apply_auth` path as Bearer, only the prefix differs.
    Bot,
    ApiKey,
    Basic,
    /// Credential substituted into the URL via `{{$credential}}` instead of
    /// a header (e.g. Telegram's `.../bot{{$credential}}/sendMessage`).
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

/// Initial credential status before any credential-persistence flow runs.
pub fn http_credential_status(auth_kind: HttpAuthKind) -> CredentialStatus {
    match auth_kind {
        HttpAuthKind::None => CredentialStatus::NotApplicable,
        _ => CredentialStatus::Missing,
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpIntegrationConfig {
    /// Covers all three transports: stdio command path, http URL, sse URL.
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
    /// In-flight handshake; avoids a disconnected→connected bootstrap flicker.
    Connecting,
    Connected,
    Disconnected,
    Error,
    /// Awaiting `env_credentials` ask_user answers before the supervisor can
    /// spawn the child. `replay_existing_integrations` skips these on startup.
    #[serde(rename = "pending_credentials")]
    PendingCredentials,
    /// A remote server awaits the user's OAuth grant (`POST …/mcp/authorize`).
    NeedsAuthorization,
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
    /// Prepended to the inbound payload for framing (e.g. "User said:").
    #[serde(default)]
    pub context_prefix: Option<String>,
    /// Path-form URL `/webhooks/<token>` — the token is a URL-as-capability
    /// secret. Visualizer prefixes `window.location.origin` for the full URL.
    pub url: String,
    /// Most-recent inbound POST timestamp; null if never received.
    #[serde(default)]
    pub last_received_at: Option<i64>,
}

/// Watcher: agent-defined polling primitive. Runs `poll_command` every
/// `interval_seconds` (0 = continuous long-poll); non-empty stdout fires the
/// agent, empty stdout costs no LLM call. Timing lives on the shared
/// `integrations` row; everything else is this JSON config.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WatcherConfig {
    /// Shell command run via the `oneshot` sandbox. Exit 0 + non-empty stdout
    /// fires; empty = no-op; non-zero exit = error path (see `consecutive_errors`).
    pub poll_command: String,
    /// 0 = reissue immediately after exit (long-poll mode); else seconds
    /// between exits and the next start.
    pub interval_seconds: u32,
    /// Prompt-body template fired on non-empty stdout. Supports `{stdout}`,
    /// `{timestamp}`, `{watcher_name}`, `{watcher_id}`, `{overflow_path}`.
    pub on_fire_message: String,
    /// Per-run hard cap (default 60s); long-poll watchers typically set
    /// 30s+ to fit e.g. Telegram's 25s `getUpdates` timeout.
    #[serde(default = "default_watcher_timeout")]
    pub timeout_seconds: u32,
    /// Optional human-readable description for `list_watchers` display.
    #[serde(default)]
    pub description: Option<String>,
    /// When true, fires enqueue a System message into the target's inbox
    /// (permanent history). Default false: fires spawn an ephemeral fork.
    #[serde(default)]
    pub persistent: bool,
    /// Interrupt the persistent recipient and dequeue ahead of ordinary messages.
    /// Requires `persistent: true`; false preserves ordinary delivery.
    #[serde(default)]
    pub priority: bool,
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Epoch seconds of most recent poll completion (fired or not);
    /// distinct from row-level `last_fire_at`, which updates only on fire.
    #[serde(default)]
    pub last_polled_at: Option<i64>,
    #[serde(default)]
    pub consecutive_errors: u32,
    /// Ring buffer of last 5 stderr-truncated entries (4KB cap each).
    #[serde(default)]
    pub last_errors: Vec<String>,
    /// Schema version of `last_errors`. Missing/0 means entries predate the
    /// scrub-before-persist boundary and are never exposed or preserved.
    #[serde(default)]
    pub last_errors_version: u8,
    /// Credentials referenced by `poll_command`: maps env var name to a lookup
    /// key in `credentials` (`mcp:<id>:<var>` or `watcher:<id>:<var>`).
    /// Decrypted + injected via `OneshotOpts.extra_env` — agent never sees plaintext.
    #[serde(default)]
    pub credential_refs: Vec<CredentialRef>,
    /// Diagnostic fields written every poll (unlike error-only `last_errors`)
    /// so `list_watchers` can surface silent-no-fire cases without log access.
    #[serde(default)]
    pub last_poll_outcome: Option<String>,
    #[serde(default)]
    pub last_poll_output: Option<String>,
    #[serde(default)]
    pub last_poll_duration_ms: Option<i64>,
    /// When set, runs http_poll mode: the credentialed request happens
    /// in-process (never touches subprocess argv/environ), piped to the
    /// non-credentialed `post_process` shell. None = legacy subprocess mode.
    /// Boxed so this rarely-set config doesn't bloat every `WatcherConfig`.
    #[serde(default)]
    pub http_poll: Option<Box<HttpPollConfig>>,
}

/// One env var the watcher's `poll_command` sees, sourced from the
/// `credentials` table.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CredentialRef {
    /// Env var name the spawned `poll_command` sees (e.g., `TG_TOKEN`).
    pub name: String,
    /// Stable credential row id — preferred lookup (survives renames).
    /// `None` on legacy rows; startup reconcile backfills, name is fallback.
    #[serde(default)]
    pub source_credential_id: Option<String>,
    /// Fallback lookup key when the id is absent or stale:
    /// `mcp:<integration_id>:<env_var>` or `watcher:<integration_id>:<env_var>`.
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
/// Credentialed I/O happens in-process; the `post_process` shell gets the
/// response on stdin and NO credential — closes the token-in-`ps`/environ leak.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HttpPollConfig {
    /// The credentialed request Saturn performs in-process each poll.
    pub request: WatcherRequest,
    /// Non-credentialed shell fed the response on stdin. Emits one JSON
    /// object: `{ "fire": "<payload or empty>", "cursor"?: "<next>", "ack"?: [ {..} ] }`
    /// — non-empty `fire` fires; `cursor` becomes the next `{{cursor}}`;
    /// each `ack` item triggers `ack_request`.
    pub post_process: String,
    /// Optional credentialed follow-up issued once per `ack` item. Ack string
    /// fields template into it as `{{key}}`, alongside `{{$credential}}`.
    #[serde(default)]
    pub ack_request: Option<WatcherRequest>,
    /// Saturn-owned opaque cursor substituted as `{{cursor}}`; seeded from
    /// `post_process` output. A pagination token, never a credential.
    #[serde(default)]
    pub cursor: Option<String>,
}

/// One in-process HTTP request for an http_poll watcher. `{{$credential}}`
/// and `{{cursor}}` are substituted just before firing; the substituted URL
/// is never persisted or logged — the stored config keeps the template.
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

/// Wraps a plaintext credential for transport. `Debug` prints `[REDACTED]` so
/// it can't leak via tracing/panic/`dbg!`. Handlers only presence-check it
/// today; the field must exist so deserialization doesn't silently drop it.
#[derive(Deserialize)]
pub struct PlaintextSecret(#[allow(dead_code)] String);

impl std::fmt::Debug for PlaintextSecret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PlaintextSecret([REDACTED])")
    }
}

// MCP/Schedule/Webhook variant fields aren't read yet (handlers return 422).
#[allow(dead_code)]
#[derive(Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum CreateIntegrationRequest {
    Http {
        name: String,
        url: String,
        method: String,
        #[serde(default)]
        headers: HashMap<String, String>,
        body_schema: serde_json::Value,
        auth_kind: HttpAuthKind,
        /// Plaintext credential, create-only; encrypted server-side
        /// immediately. Omit if `auth_kind = none`.
        #[serde(default)]
        credential_token: Option<PlaintextSecret>,
        tool_name: String,
        tool_description: String,
        #[serde(default)]
        response_mode: HttpResponseMode,
        #[serde(default = "default_response_limit")]
        max_response_bytes: u64,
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
    /// Kind-discriminated partial update validated against the existing kind.
    /// Server-derived fields (auth_kind, credential_status, credential_token)
    /// aren't mutable here.
    #[serde(default)]
    pub config_patch: Option<UpdateIntegrationConfig>,
}

/// Per-kind whitelist of mutable config fields; `None` = leave alone.
/// `deny_unknown_fields` makes smuggled fields hard-fail.
// Short-lived request-deserialization value; variant size is irrelevant.
#[allow(clippy::large_enum_variant)]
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
        #[serde(default)]
        response_mode: Option<HttpResponseMode>,
        #[serde(default)]
        max_response_bytes: Option<u64>,
    },
    // Undefined patch shapes: deserializer accepts, kind-mismatch check rejects.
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
    /// Coarse failure category; mirrors the SSE-broadcast `reason` so the
    /// initiator can correlate its 502 with the broadcast event.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failure_category: Option<String>,
}

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route("/integrations", get(inventory::list_inventory))
        .route(
            "/agents/{id}/integration-embeds",
            get(inventory::list_embeds),
        )
        .route(
            "/integrations/{int_id}",
            get(detail::get_detail).delete(membership::delete_definition),
        )
        .route(
            "/agents/{id}/integrations/{int_id}/attach",
            post(membership::attach),
        )
        .route(
            "/agents/{id}/integrations/{int_id}/attachment",
            axum::routing::delete(membership::detach),
        )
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
            "/agents/{id}/integrations/{int_id}/slack-pair",
            post(slack_pair::issue),
        )
        .route(
            "/agents/{id}/integrations/{int_id}/test",
            post(test_integration),
        )
}

/// Derive a one-word status string for the summary list. Best-effort; falls
/// back to "unknown" if config doesn't deserialize.
pub(crate) fn derive_status(kind: &str, config: &serde_json::Value) -> String {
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
            Ok(c) => serde_json::to_value(c.status)
                .ok()
                .and_then(|v| v.as_str().map(str::to_string))
                .unwrap_or_else(|| "unknown".into()),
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
            // Order matters: `disabled` (terminal) wins over `errors`
            // (transient); `idle` = never polled yet, distinct from `enabled`.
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

/// Parse the stored JSON config into a typed `IntegrationConfig`. On failure,
/// warns and returns an obviously-broken `Http` placeholder so the UI can
/// still render the envelope.
fn parse_config(id: &str, kind: &str, value: &serde_json::Value) -> IntegrationConfig {
    let parsed: Result<IntegrationConfig, _> = match kind {
        "http" => serde_json::from_value::<HttpIntegrationConfig>(value.clone())
            .map(IntegrationConfig::Http),
        "mcp" => serde_json::from_value::<McpIntegrationConfig>(value.clone())
            .map(IntegrationConfig::Mcp),
        "schedule" => {
            serde_json::from_value::<ScheduleConfig>(value.clone()).map(IntegrationConfig::Schedule)
        }
        "webhook" => {
            serde_json::from_value::<WebhookConfig>(value.clone()).map(IntegrationConfig::Webhook)
        }
        "watcher" => serde_json::from_value::<WatcherConfig>(value.clone()).map(|mut config| {
            if config.last_errors_version == 0 {
                config.last_errors.clear();
            }
            IntegrationConfig::Watcher(WatcherDetail {
                config,
                common_install: value["common_install"]["slug"]
                    .as_str()
                    .map(|slug| InstallSummary { slug: slug.into() }),
            })
        }),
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
                response_mode: HttpResponseMode::Inline,
                max_response_bytes: default_response_limit(),
                artifact_owner_id: None,
            })
        }
    }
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
            persistent: false,
            priority: false,
            enabled: true,
            last_polled_at: None,
            consecutive_errors: 0,
            last_errors: vec![],
            last_errors_version: 1,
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
        assert_eq!(parsed.timeout_seconds, 60);
        assert!(parsed.enabled);
        assert!(
            !parsed.persistent,
            "pre-existing configs without the flag must default to ephemeral fires"
        );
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
        // Auto-disable flips `enabled=false`; the terminal `disabled` state
        // must win or the watcher misleadingly shows "errors" forever.
        let mut w = base_watcher();
        w.enabled = false;
        w.consecutive_errors = 20;
        let cfg = serde_json::to_value(&w).expect("serialize");
        assert_eq!(derive_status("watcher", &cfg), "disabled");
    }
}
