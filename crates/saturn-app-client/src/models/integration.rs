//! Integration types (HTTP/MCP/Schedule/Webhook/Watcher).
//! - HTTP integrations are always Saturn-substituted; the secret never
//!   enters the agent's bash (no `credential_handling` field).
//! - MCP config field is `server_target`, not `server_url` — stdio servers
//!   carry a command path, not a URL.
//! - `McpStatus::Connecting` avoids UI flicker during child-process spawns.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// Subset of `User` for attribution display (id + display_name).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserRef {
    pub id: String,
    pub display_name: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IntegrationKind {
    Http,
    Mcp,
    Schedule,
    Webhook,
    Watcher,
}

/// Promotion lifecycle. `PendingReview` integrations stay callable by their
/// creator; visualizer renders a badge but doesn't grey out the row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IntegrationScope {
    SelfOnly,
    Shared,
    PendingReview,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HttpAuthKind {
    None,
    Bearer,
    Bot,
    ApiKey,
    Basic,
    /// Credential substituted into the URL via `{{$credential}}` (e.g. a
    /// Telegram bot token in the path); no `Authorization` header. Not yet
    /// exposed in the create form.
    UrlInline,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CredentialStatus {
    Set,
    Missing,
    /// Wire value is `"n_a"`; default `snake_case` would produce
    /// `"not_applicable"` and silently fail to deserialize.
    #[serde(rename = "n_a")]
    NotApplicable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpServerKind {
    Stdio,
    Http,
    Sse,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpStatus {
    Connecting,
    Connected,
    Disconnected,
    Error,
    PendingCredentials,
    /// A remote server waits for the user to authorize Saturn via OAuth.
    NeedsAuthorization,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HttpIntegrationConfig {
    pub url: String,
    pub method: String,
    pub headers: HashMap<String, String>,
    pub body_schema: serde_json::Value,
    pub auth_kind: HttpAuthKind,
    pub credential_status: CredentialStatus,
    pub tool_name: String,
    pub tool_description: String,
    /// When set, Saturn resolves the credential by name against the
    /// `credentials` table instead of the FK column — used when an HTTP
    /// integration shares a credential collected by a sibling integration.
    #[serde(default)]
    pub credential_lookup_name: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct McpIntegrationConfig {
    pub server_target: String,
    pub server_kind: McpServerKind,
    pub available_tools: Vec<String>,
    pub status: McpStatus,
    pub credential_status: CredentialStatus,
    pub last_error: Option<String>,
}

/// Recurring (`oneshot=false`): `cron`+`enabled`. One-shot: `fire_at`, no
/// `enabled` (delete to cancel). `next_fire_at`/`last_fire_at` may appear
/// in `config` too; the `Integration` envelope copy takes precedence.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScheduleConfig {
    #[serde(default)]
    pub oneshot: bool,
    #[serde(default)]
    pub cron: Option<String>,
    #[serde(default)]
    pub fire_at: Option<i64>,
    #[serde(default)]
    pub message: String,
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub next_fire_at: Option<i64>,
    #[serde(default)]
    pub last_fire_at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WebhookConfig {
    pub context_prefix: Option<String>,
    pub url: String,
    pub last_received_at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CommonInstall {
    pub slug: String,
}

/// Saturn runs `poll_command` in the sandbox on a cadence; exit 0 +
/// non-empty stdout fires a system message (empty stdout = no fire, no LLM
/// cost). Read-only here — `update_watcher`/`delete_watcher` own the lifecycle.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WatcherConfig {
    #[serde(default)]
    pub common_install: Option<CommonInstall>,
    #[serde(default)]
    pub poll_command: String,
    #[serde(default)]
    pub interval_seconds: u32,
    #[serde(default)]
    pub on_fire_message: String,
    #[serde(default)]
    pub timeout_seconds: u32,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub last_polled_at: Option<i64>,
    #[serde(default)]
    pub consecutive_errors: u32,
    /// 5-entry FIFO ring buffer of stderr-truncated entries; preserved across success.
    #[serde(default)]
    pub last_errors: Vec<String>,
    #[serde(default)]
    pub credential_refs: Vec<CredentialRef>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CredentialRef {
    pub name: String,
    pub source_credential_name: String,
}

/// Wire nests `config`, which also tags `kind`; matches via `tag = "kind"` here.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum IntegrationConfig {
    Http(HttpIntegrationConfig),
    Mcp(McpIntegrationConfig),
    Schedule(ScheduleConfig),
    Webhook(WebhookConfig),
    Watcher(WatcherConfig),
}

/// Full detail (`GET /agents/{id}/integrations/{int_id}`). Wire format has
/// both a top-level `kind` and a nested `config.kind` — always in agreement.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Integration {
    pub id: String,
    pub agent_id: String,
    pub kind: IntegrationKind,
    pub name: String,
    pub scope: IntegrationScope,
    pub created_by: Option<UserRef>,
    pub created_by_agent: Option<String>,
    pub created_at: i64,
    pub config: IntegrationConfig,
    /// Envelope-level, schedule integrations only; absent on others.
    #[serde(default)]
    pub next_fire_at: Option<i64>,
    #[serde(default)]
    pub last_fire_at: Option<i64>,
}

/// Summary form (`GET /agents/{id}/integrations`); no `config`, instead a
/// flat `status` string whose meaning depends on `kind` (HTTP →
/// credential_status, MCP → connection status, schedule/webhook → summary).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IntegrationSummary {
    pub id: String,
    pub agent_id: String,
    pub kind: IntegrationKind,
    pub name: String,
    pub scope: IntegrationScope,
    pub created_by: Option<UserRef>,
    pub created_by_agent: Option<String>,
    pub created_at: i64,
    pub status: String,
    /// Schedules only (absent from older runtimes): next fire, RFC3339.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_run_at: Option<String>,
    /// Schedules only (absent from older runtimes).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct IntegrationEmbed {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub status: String,
    #[serde(default)]
    pub can_authorize: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn actual_tool_created_bot_http_detail_decodes_without_auth_downgrade() {
        let config: IntegrationConfig = serde_json::from_value(serde_json::json!({
            "kind":"http", "url":"https://example.com", "method":"POST", "headers":{},
            "body_schema":{}, "auth_kind":"bot", "credential_status":"set", "tool_name":"send_message",
            "tool_description":"Sends a message", "response_mode":"inline", "max_response_bytes":1048576
        })).unwrap();
        let IntegrationConfig::Http(http) = config else {
            panic!("HTTP config expected")
        };
        assert_eq!(http.auth_kind, HttpAuthKind::Bot);
        assert_eq!(http.credential_status, CredentialStatus::Set);
    }
}
