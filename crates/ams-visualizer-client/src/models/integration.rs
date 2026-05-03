//! Integration types — the post-pivot replacement for the canvas effect-node
//! data model. Mirrors the AMS Claude's locked contract per
//! `(private notes)`, with all three
//! pushbacks applied:
//!
//! 1. `HttpIntegrationConfig` has no `credential_handling` field — HTTP
//!    integrations are always AMS-substituted (the secret never enters the
//!    agent's bash). Bash-env credentials (e.g. `gh`/`git`) are a separate
//!    concept and would get their own variant if they ever land.
//! 2. MCP config field is `server_target`, not `server_url` — stdio MCP
//!    servers carry a command path, not a URL.
//! 3. `McpStatus` includes `Connecting` so child-process MCP server spawns
//!    don't flicker the UI between connected/disconnected.
//!
//! Phase 1 stub data lives in `net/api::fetch_integrations`. Phase 3 swaps
//! the stub for real REST + SSE.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// Subset of `User` for attribution display — id + display_name only.
/// Used by integrations and GitHub connection status alike.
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
}

/// Promotion lifecycle. Per the AMS reply: `PendingReview` integrations stay
/// callable by their creator. The visualizer renders a badge but does NOT
/// grey out the row.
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
    ApiKey,
    Basic,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CredentialStatus {
    Set,
    Missing,
    /// Renamed to match AMS wire format (`"n_a"`). Default `snake_case`
    /// would produce `"not_applicable"` and silently fail to deserialize.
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

/// Recurring (`oneshot=false`) carries `cron` + `enabled`. One-shot
/// (`oneshot=true`) carries `fire_at` and no `enabled` toggle (delete
/// to cancel).
///
/// `next_fire_at` / `last_fire_at` live on the surrounding `Integration`
/// envelope per `docs/api/models.md`, but observed AMS responses also
/// surface them inside `config`. We accept either location with
/// `#[serde(default)]` and prefer the envelope at the call site.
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
    pub shared_secret_set: bool,
    pub last_received_at: Option<i64>,
}

/// Wire format: AMS sends a nested `config` object that *also* tags `kind`.
/// We keep the same `tag = "kind"` discriminator on this enum.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum IntegrationConfig {
    Http(HttpIntegrationConfig),
    Mcp(McpIntegrationConfig),
    Schedule(ScheduleConfig),
    Webhook(WebhookConfig),
}

/// Full integration detail. Returned by `GET /agents/{id}/integrations/{int_id}`.
/// AMS wire format has a top-level `kind` discriminator AND a nested `config`
/// object that also tags `kind` — they always agree, but both are present.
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
    /// Envelope-level for schedule integrations only; absent on others.
    /// Per `docs/api/models.md` §ScheduleConfig — `next_fire_at`/`last_fire_at`
    /// live on the `Integration` envelope, not inside `config`.
    #[serde(default)]
    pub next_fire_at: Option<i64>,
    #[serde(default)]
    pub last_fire_at: Option<i64>,
}

/// Summary form returned by the list endpoint (`GET /agents/{id}/integrations`).
/// No `config` — instead a flat `status: String` whose meaning depends on
/// `kind`: HTTP → credential_status (`"set"`/`"missing"`/`"n_a"`), MCP →
/// connection status, schedule/webhook → kind-specific summary string.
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
}
