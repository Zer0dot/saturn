//! `/agents/{id}/integrations` REST surface. Only HTTP integrations are
//! created over REST; other kinds answer `422 use_agent_tool`.

pub use crate::tools::http_integration::private_artifact::HttpResponseMode;

mod crud;
mod detail;
mod helpers;
mod inventory;
mod membership;
mod read;
mod slack_pair;
mod test_runner;

pub(super) use helpers::{find, not_found};

use super::AppState;
use axum::routing::{get, post};
use crud::{create_integration, delete_integration, update_integration};
use read::{get_integration, list_integrations};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use test_runner::test_integration;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UserRef {
    pub id: String,
    pub display_name: String,
}

/// Fields shared by every row projection. Exactly one of `created_by` and
/// `created_by_agent` is set.
#[derive(Debug, Serialize)]
pub struct IntegrationHeader {
    pub id: String,
    pub agent_id: String,
    pub kind: String,
    pub name: String,
    pub scope: String,
    pub created_by: Option<UserRef>,
    pub created_by_agent: Option<String>,
    pub created_at: i64,
}

#[derive(Debug, Serialize)]
pub struct IntegrationEnvelope {
    #[serde(flatten)]
    pub header: IntegrationHeader,
    pub config: IntegrationConfig,
}

#[derive(Debug, Serialize)]
pub struct IntegrationSummary {
    #[serde(flatten)]
    pub header: IntegrationHeader,
    /// One word per kind, from [`derive_status`].
    pub status: String,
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
    /// Credential name to resolve instead of the `credential_id` FK; wins if both.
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
    /// `Authorization: Bot <token>`.
    Bot,
    ApiKey,
    Basic,
    /// Credential substituted into the URL via `{{$credential}}`.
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
    /// Awaiting `env_credentials` answers; startup replay skips these.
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
    #[serde(default)]
    pub context_prefix: Option<String>,
    /// `/webhooks/<token>`; the token is a capability secret.
    pub url: String,
    #[serde(default)]
    pub last_received_at: Option<i64>,
}

/// Watcher config JSON; timing lives on the `integrations` row.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WatcherConfig {
    /// Run in the `oneshot` sandbox; exit 0 with non-empty stdout fires.
    pub poll_command: String,
    /// 0 = long-poll: reissue as soon as the previous run exits.
    pub interval_seconds: u32,
    pub on_fire_message: String,
    #[serde(default = "default_watcher_timeout")]
    pub timeout_seconds: u32,
    #[serde(default)]
    pub description: Option<String>,
    /// Fires enqueue an inbox message; false spawns an ephemeral fork.
    #[serde(default)]
    pub persistent: bool,
    /// Interrupt and jump the queue; only honoured with `persistent`.
    #[serde(default)]
    pub priority: bool,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub last_polled_at: Option<i64>,
    #[serde(default)]
    pub consecutive_errors: u32,
    #[serde(default)]
    pub last_errors: Vec<String>,
    /// 0 marks pre-scrub `last_errors`, which are never exposed or preserved.
    #[serde(default)]
    pub last_errors_version: u8,
    /// Decrypted into the poll env only; the agent never sees plaintext.
    #[serde(default)]
    pub credential_refs: Vec<CredentialRef>,
    #[serde(default)]
    pub last_poll_outcome: Option<String>,
    #[serde(default)]
    pub last_poll_output: Option<String>,
    #[serde(default)]
    pub last_poll_duration_ms: Option<i64>,
    /// Credentialed request in-process; the shell never sees the credential.
    #[serde(default)]
    pub http_poll: Option<Box<HttpPollConfig>>,
}

/// One env var the watcher's `poll_command` sees, sourced from `credentials`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CredentialRef {
    pub name: String,
    /// Preferred lookup; an absent or stale id falls back to the name.
    #[serde(default)]
    pub source_credential_id: Option<String>,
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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HttpPollConfig {
    pub request: WatcherRequest,
    /// Shell fed the response on stdin; prints `{"fire", "cursor"?, "ack"?}`.
    pub post_process: String,
    /// Issued once per `ack` item, whose string fields template as `{{key}}`.
    #[serde(default)]
    pub ack_request: Option<WatcherRequest>,
    /// Opaque pagination token substituted as `{{cursor}}`; never a credential.
    #[serde(default)]
    pub cursor: Option<String>,
}

/// Substituted URLs are never persisted or logged; the config keeps the template.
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

/// A plaintext credential whose `Debug` is redacted; handlers presence-check it.
#[derive(Deserialize)]
pub struct PlaintextSecret(#[allow(dead_code)] String);

impl std::fmt::Debug for PlaintextSecret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PlaintextSecret([REDACTED])")
    }
}

// Non-HTTP variants only validate the payload shape before the 422.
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
    #[serde(default)]
    pub config_patch: Option<UpdateIntegrationConfig>,
}

/// Mutable config fields per kind; `None` leaves a field alone and any
/// other field fails to deserialize.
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
    /// Same coarse category the SSE event carries as `reason`.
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

#[cfg(test)]
pub(crate) async fn test_delete_integration(
    state: axum::extract::State<AppState>,
    path: axum::extract::Path<(String, String)>,
    user: crate::api::auth::CurrentUser,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    delete_integration(state, path, user).await.into_response()
}

/// One word per kind; "unknown" when the config does not parse.
pub(crate) fn derive_status(kind: &str, config: &Value) -> String {
    let status = match kind {
        "http" => {
            parse::<HttpIntegrationConfig>(config).and_then(|c| wire_name(c.credential_status))
        }
        "mcp" => parse::<McpIntegrationConfig>(config).and_then(|c| wire_name(c.status)),
        "schedule" => parse::<ScheduleConfig>(config)
            .map(|c| if c.enabled { "enabled" } else { "disabled" }.into()),
        "webhook" => parse::<WebhookConfig>(config).map(|c| {
            match c.last_received_at {
                Some(_) => "active",
                None => "awaiting_first",
            }
            .into()
        }),
        // Terminal `disabled` wins over transient `errors`; `idle` = never polled.
        "watcher" => parse::<WatcherConfig>(config).map(|c| {
            if !c.enabled {
                "disabled"
            } else if c.consecutive_errors > 0 {
                "errors"
            } else if c.last_polled_at.is_none() {
                "idle"
            } else {
                "enabled"
            }
            .into()
        }),
        _ => None,
    };
    status.unwrap_or_else(|| "unknown".into())
}

fn parse<'a, T: Deserialize<'a>>(config: &'a Value) -> Option<T> {
    T::deserialize(config).ok()
}

fn wire_name(value: impl Serialize) -> Option<String> {
    serde_json::to_value(value)
        .ok()?
        .as_str()
        .map(str::to_owned)
}

/// Typed config for the envelope; one that does not parse becomes a visibly
/// broken HTTP placeholder so the UI can still render the row.
fn parse_config(id: &str, kind: &str, value: &Value) -> IntegrationConfig {
    let parsed = match kind {
        "http" => HttpIntegrationConfig::deserialize(value).map(IntegrationConfig::Http),
        "mcp" => McpIntegrationConfig::deserialize(value).map(IntegrationConfig::Mcp),
        "schedule" => ScheduleConfig::deserialize(value).map(IntegrationConfig::Schedule),
        "webhook" => WebhookConfig::deserialize(value).map(IntegrationConfig::Webhook),
        "watcher" => WatcherConfig::deserialize(value).map(|mut config| {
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
    parsed.unwrap_or_else(|e| {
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
    })
}

#[cfg(test)]
mod watcher_config_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn watcher_config_defaults_apply_when_optional_fields_omitted() {
        let bare = json!({
            "poll_command": "echo hi",
            "interval_seconds": 30,
            "on_fire_message": "fired",
        });
        let parsed: WatcherConfig = serde_json::from_value(bare.clone()).expect("defaults fill in");
        assert_eq!(parsed.timeout_seconds, 60);
        assert!(parsed.enabled);
        assert!(
            !parsed.persistent,
            "pre-existing configs without the flag must default to ephemeral fires"
        );
        assert!(parsed.last_errors.is_empty());
        assert_eq!(parsed.consecutive_errors, 0);
        let mut tagged = bare;
        tagged["kind"] = json!("watcher");
        let wrapped: IntegrationConfig = serde_json::from_value(tagged).expect("tagged wrapper");
        assert!(matches!(wrapped, IntegrationConfig::Watcher(_)));
    }

    #[test]
    fn derive_status_per_kind() {
        let with = |base: &Value, patch: Value| {
            let mut config = base.clone();
            for (key, value) in patch.as_object().unwrap() {
                config[key] = value.clone();
            }
            config
        };
        let http = json!({
            "url": "https://example.test/hook",
            "method": "POST",
            "body_schema": {},
            "auth_kind": "bearer",
            "tool_name": "hook",
            "tool_description": "d",
        });
        let mcp = json!({
            "server_target": "srv",
            "server_kind": "stdio",
            "credential_status": "n_a",
        });
        let schedule = json!({"cron": "0 * * * *", "message": "tick"});
        let webhook = json!({"url": "/webhooks/token"});
        let watcher = json!({
            "poll_command": "echo hi",
            "interval_seconds": 0,
            "on_fire_message": "fired: {stdout}",
            "last_errors_version": 1,
        });
        for (kind, config, expected) in [
            (
                "http",
                with(&http, json!({"credential_status": "set"})),
                "set",
            ),
            (
                "http",
                with(&http, json!({"credential_status": "missing"})),
                "missing",
            ),
            (
                "http",
                with(&http, json!({"credential_status": "n_a"})),
                "n_a",
            ),
            (
                "mcp",
                with(&mcp, json!({"status": "connected"})),
                "connected",
            ),
            (
                "mcp",
                with(&mcp, json!({"status": "pending_credentials"})),
                "pending_credentials",
            ),
            ("schedule", schedule.clone(), "enabled"),
            (
                "schedule",
                with(&schedule, json!({"enabled": false})),
                "disabled",
            ),
            ("webhook", webhook.clone(), "awaiting_first"),
            (
                "webhook",
                with(&webhook, json!({"last_received_at": 1})),
                "active",
            ),
            ("watcher", watcher.clone(), "idle"),
            (
                "watcher",
                with(&watcher, json!({"last_polled_at": 1_700_000_000})),
                "enabled",
            ),
            (
                "watcher",
                with(
                    &watcher,
                    json!({"last_polled_at": 1_700_000_000, "consecutive_errors": 3}),
                ),
                "errors",
            ),
            // Auto-disable must win, or the watcher shows "errors" forever.
            (
                "watcher",
                with(
                    &watcher,
                    json!({"enabled": false, "consecutive_errors": 20}),
                ),
                "disabled",
            ),
            ("http", json!({}), "unknown"),
            (
                "bogus",
                with(&http, json!({"credential_status": "set"})),
                "unknown",
            ),
        ] {
            assert_eq!(derive_status(kind, &config), expected, "{kind} {config}");
        }
    }

    #[test]
    fn parse_config_turns_corrupt_rows_into_labelled_placeholder() {
        for kind in ["http", "watcher", "bogus"] {
            let IntegrationConfig::Http(placeholder) = parse_config("id", kind, &json!({})) else {
                panic!("{kind}: expected the HTTP placeholder");
            };
            let expected = format!("(corrupt config for kind={kind})");
            assert_eq!(placeholder.tool_description, expected);
        }
    }
}
