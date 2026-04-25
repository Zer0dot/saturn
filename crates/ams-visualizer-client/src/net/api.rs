use gloo_net::http::RequestBuilder;
use serde::Deserialize;
use web_sys::RequestCredentials;

use crate::models::{
    AgentNode, AgentStatus, CredentialStatus, GithubAuthState, GithubConnectedBy, GraphEdgeData,
    HistoryEntry, HttpAuthKind, HttpIntegrationConfig, InboxMessage, Integration,
    IntegrationConfig, IntegrationScope, McpIntegrationConfig, McpServerKind, McpStatus,
    ScheduleConfig, User, UserRef, WebhookConfig, WorkstreamData,
};
use std::collections::HashMap;

pub const BASE_URL: &str = "/api/v1";

// Credential-aware request constructors. Every API call must go through these
// so the AMS session cookie is sent with every request — AMS gates all
// non-/login endpoints behind cookie auth and CORS is configured with
// allow_credentials: true. Never call `gloo_net::http::Request::*` directly.
//
// The bodies below use the fully-qualified path to avoid name collision with
// these wrappers themselves (and to immunize them from a future blanket
// search-and-replace pass).

fn get(url: &str) -> RequestBuilder {
    gloo_net::http::Request::get(url).credentials(RequestCredentials::Include)
}

fn post(url: &str) -> RequestBuilder {
    gloo_net::http::Request::post(url).credentials(RequestCredentials::Include)
}

fn put(url: &str) -> RequestBuilder {
    gloo_net::http::Request::put(url).credentials(RequestCredentials::Include)
}

fn delete(url: &str) -> RequestBuilder {
    gloo_net::http::Request::delete(url).credentials(RequestCredentials::Include)
}

/// Errors specific to auth-flow endpoints (`/login`, `/logout`, `/me`, `/users`).
/// Other API functions still return `Result<T, String>` for now.
#[derive(Debug, Clone)]
pub enum AuthError {
    /// 401 — no valid session cookie. The visualizer should bounce to login.
    Unauthorized,
    /// 400 from `/login` with code `invalid_display_name`.
    InvalidDisplayName(String),
    /// Network failure, JSON parse error, or unexpected status.
    Network(String),
}

impl std::fmt::Display for AuthError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AuthError::Unauthorized => write!(f, "not logged in"),
            AuthError::InvalidDisplayName(msg) => write!(f, "{msg}"),
            AuthError::Network(msg) => write!(f, "{msg}"),
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct GraphResponse {
    pub nodes: Vec<GraphNodeData>,
    pub edges: Vec<GraphEdgeData>,
}

#[derive(Debug, Deserialize)]
pub struct GraphNodeData {
    pub id: String,
    pub title: String,
    pub role: Option<String>,
    pub status: String,
    pub workstream: Option<String>,
    pub parent_id: Option<String>,
}

impl From<GraphNodeData> for AgentNode {
    fn from(data: GraphNodeData) -> Self {
        let status = match data.status.as_str() {
            "idle" => AgentStatus::Idle,
            "executing" => AgentStatus::Executing,
            "terminated" => AgentStatus::Terminated,
            _ => AgentStatus::Idle,
        };
        AgentNode {
            id: data.id,
            title: data.title,
            role: data.role,
            status,
            workstream: data.workstream,
            parent_id: data.parent_id,
            prompt_addendum: None,
            model: None,
            inbox_count: 0,
            compacting: false,
            interrupted: false,
        }
    }
}

/// Deterministic fallback position for a node id. Used when bootstrap or a
/// spawn event doesn't have a better position (no localStorage, no viz-server
/// seed). Produces a ring around the origin scaled by the id hash so nodes
/// don't all stack at (0, 0).
pub fn initial_position_for(id: &str) -> (f64, f64) {
    let hash = id.bytes().fold(0u32, |a, b| a.wrapping_mul(31).wrapping_add(b as u32));
    let angle = (hash % 360) as f64 * std::f64::consts::PI / 180.0;
    let radius = 100.0 + (hash % 200) as f64;
    (angle.cos() * radius, angle.sin() * radius)
}

/// Fetch a single agent's full details (includes system_prompt).
pub async fn fetch_agent(id: &str) -> Result<AgentResponse, String> {
    let resp = get(&format!("{BASE_URL}/agents/{id}"))
        .send()
        .await
        .map_err(|e| format!("fetch_agent request failed: {e}"))?;

    if !resp.ok() {
        return Err(format!("fetch_agent returned status {}", resp.status()));
    }

    resp.json::<AgentResponse>()
        .await
        .map_err(|e| format!("fetch_agent parse failed: {e}"))
}

pub async fn fetch_graph() -> Result<GraphResponse, String> {
    let resp = get(&format!("{BASE_URL}/graph"))
        .send()
        .await
        .map_err(|e| format!("fetch_graph request failed: {e}"))?;

    if !resp.ok() {
        return Err(format!("fetch_graph returned status {}", resp.status()));
    }

    resp.json::<GraphResponse>()
        .await
        .map_err(|e| format!("fetch_graph parse failed: {e}"))
}

pub async fn fetch_workstreams() -> Result<Vec<WorkstreamData>, String> {
    let resp = get(&format!("{BASE_URL}/workstreams"))
        .send()
        .await
        .map_err(|e| format!("fetch_workstreams request failed: {e}"))?;

    if !resp.ok() {
        return Err(format!("fetch_workstreams returned status {}", resp.status()));
    }

    resp.json::<Vec<WorkstreamData>>()
        .await
        .map_err(|e| format!("fetch_workstreams parse failed: {e}"))
}

pub async fn fetch_history(agent_id: &str, limit: u32, offset: u32) -> Result<Vec<HistoryEntry>, String> {
    // Always request DESC so `offset` paginates older→older from the most recent entry.
    // Reverse client-side so callers still see ASC (oldest-first) — preserves the
    // chat-rendering contract while fixing the >200-entry truncation bug.
    let resp = get(&format!(
        "{BASE_URL}/agents/{agent_id}/history?limit={limit}&offset={offset}&order=desc"
    ))
    .send()
    .await
    .map_err(|e| format!("fetch_history request failed: {e}"))?;

    if !resp.ok() {
        return Err(format!("fetch_history returned status {}", resp.status()));
    }

    let mut entries = resp
        .json::<Vec<HistoryEntry>>()
        .await
        .map_err(|e| format!("fetch_history parse failed: {e}"))?;
    entries.reverse();
    Ok(entries)
}

/// PHASE 1 STUB — replace with real `GET /agents/{agent_id}/integrations` in
/// Phase 3 once AMS streams 1–3 land. Signature matches the eventual real one,
/// so the swap is mechanical.
///
/// Returns a hardcoded mix that exercises every rendering path: HTTP
/// user-created with missing creds, HTTP agent-created with set creds, MCP
/// connecting + error states, schedule with future fire-time, webhook with
/// past-receipt, and a `PendingReview` HTTP entry to validate that the badge
/// renders without greying out the row (per AMS reply's scope clarification).
pub async fn fetch_integrations(agent_id: &str) -> Result<Vec<Integration>, String> {
    let aid = agent_id.to_string();
    let now = (js_sys::Date::now() / 1000.0) as i64;
    Ok(vec![
        // HTTP user-created, credential missing.
        Integration {
            id: "stub-http-user".to_string(),
            agent_id: aid.clone(),
            name: "slack_post".to_string(),
            scope: IntegrationScope::SelfOnly,
            created_by: Some(UserRef {
                id: "stub-user-alice".to_string(),
                display_name: "alice".to_string(),
            }),
            created_by_agent: None,
            created_at: now - 86_400 * 3,
            config: IntegrationConfig::Http(HttpIntegrationConfig {
                url: "https://hooks.slack.com/services/{{channel}}".to_string(),
                method: "POST".to_string(),
                headers: HashMap::new(),
                body_schema: serde_json::json!({ "text": "string" }),
                auth_kind: HttpAuthKind::Bearer,
                credential_status: CredentialStatus::Missing,
                tool_name: "slack_post".to_string(),
                tool_description: "Post a message to a Slack channel".to_string(),
            }),
        },
        // HTTP agent-created, credential set. Provenance resolves to "by this agent".
        Integration {
            id: "stub-http-agent".to_string(),
            agent_id: aid.clone(),
            name: "weather_lookup".to_string(),
            scope: IntegrationScope::SelfOnly,
            created_by: None,
            created_by_agent: Some(aid.clone()),
            created_at: now - 3600 * 6,
            config: IntegrationConfig::Http(HttpIntegrationConfig {
                url: "https://api.weather.example.com/{{lat}},{{lon}}".to_string(),
                method: "GET".to_string(),
                headers: HashMap::new(),
                body_schema: serde_json::json!({}),
                auth_kind: HttpAuthKind::ApiKey,
                credential_status: CredentialStatus::Set,
                tool_name: "weather_lookup".to_string(),
                tool_description: "Look up current weather for a coordinate".to_string(),
            }),
        },
        // HTTP under review. Creator keeps tool access; row is NOT greyed.
        Integration {
            id: "stub-http-pending".to_string(),
            agent_id: aid.clone(),
            name: "internal_kb_search".to_string(),
            scope: IntegrationScope::PendingReview,
            created_by: None,
            created_by_agent: Some(aid.clone()),
            created_at: now - 1800,
            config: IntegrationConfig::Http(HttpIntegrationConfig {
                url: "https://kb.internal/search".to_string(),
                method: "POST".to_string(),
                headers: HashMap::new(),
                body_schema: serde_json::json!({ "q": "string" }),
                auth_kind: HttpAuthKind::Bearer,
                credential_status: CredentialStatus::Set,
                tool_name: "kb_search".to_string(),
                tool_description: "Search the internal knowledge base".to_string(),
            }),
        },
        // MCP connecting — child-process spawn in flight.
        Integration {
            id: "stub-mcp-connecting".to_string(),
            agent_id: aid.clone(),
            name: "linear".to_string(),
            scope: IntegrationScope::SelfOnly,
            created_by: Some(UserRef {
                id: "stub-user-alice".to_string(),
                display_name: "alice".to_string(),
            }),
            created_by_agent: None,
            created_at: now - 300,
            config: IntegrationConfig::Mcp(McpIntegrationConfig {
                server_target: "linear-mcp-server".to_string(),
                server_kind: McpServerKind::Stdio,
                available_tools: Vec::new(),
                status: McpStatus::Connecting,
                credential_status: CredentialStatus::Set,
                last_error: None,
            }),
        },
        // MCP error — failed to spawn.
        Integration {
            id: "stub-mcp-error".to_string(),
            agent_id: aid.clone(),
            name: "slack-mcp".to_string(),
            scope: IntegrationScope::SelfOnly,
            created_by: Some(UserRef {
                id: "stub-user-alice".to_string(),
                display_name: "alice".to_string(),
            }),
            created_by_agent: None,
            created_at: now - 86_400,
            config: IntegrationConfig::Mcp(McpIntegrationConfig {
                server_target: "slack-mcp-server".to_string(),
                server_kind: McpServerKind::Stdio,
                available_tools: Vec::new(),
                status: McpStatus::Error,
                credential_status: CredentialStatus::Set,
                last_error: Some("Failed to spawn slack-mcp-server: ENOENT".to_string()),
            }),
        },
        // Schedule firing 4h from now.
        Integration {
            id: "stub-schedule".to_string(),
            agent_id: aid.clone(),
            name: "morning_greeting".to_string(),
            scope: IntegrationScope::SelfOnly,
            created_by: None,
            created_by_agent: Some(aid.clone()),
            created_at: now - 86_400 * 2,
            config: IntegrationConfig::Schedule(ScheduleConfig {
                cron: "0 8 * * *".to_string(),
                message: "Get NYC weather and greet the user via baymax_speak.".to_string(),
                next_fire_at: Some(now + 3600 * 4 + 720),
                last_fire_at: Some(now - 3600 * 20),
                enabled: true,
            }),
        },
        // Webhook last received 2 days ago.
        Integration {
            id: "stub-webhook".to_string(),
            agent_id: aid.clone(),
            name: "baymax_reply".to_string(),
            scope: IntegrationScope::SelfOnly,
            created_by: Some(UserRef {
                id: "stub-user-alice".to_string(),
                display_name: "alice".to_string(),
            }),
            created_by_agent: None,
            created_at: now - 86_400 * 7,
            config: IntegrationConfig::Webhook(WebhookConfig {
                context_prefix: Some("User said: ".to_string()),
                url: "/webhooks/abc123".to_string(),
                shared_secret_set: true,
                last_received_at: Some(now - 86_400 * 2),
            }),
        },
    ])
}

pub async fn fetch_inbox(agent_id: &str) -> Result<Vec<InboxMessage>, String> {
    let url = format!("{BASE_URL}/agents/{agent_id}/inbox?include_processed=true");
    web_sys::console::log_1(&format!("[fetch_inbox] GET {url}").into());

    let resp = get(&url)
        .send()
        .await
        .map_err(|e| format!("fetch_inbox request failed: {e}"))?;

    if !resp.ok() {
        let msg = format!("fetch_inbox returned status {}", resp.status());
        web_sys::console::warn_1(&msg.clone().into());
        return Err(msg);
    }

    let text = resp.text().await.map_err(|e| format!("fetch_inbox read body failed: {e}"))?;

    let msgs = serde_json::from_str::<Vec<InboxMessage>>(&text)
        .map_err(|e| {
            let msg = format!("fetch_inbox parse failed: {e}");
            web_sys::console::warn_1(&msg.clone().into());
            msg
        })?;

    web_sys::console::log_1(
        &format!("[fetch_inbox] {} items ({} bytes)", msgs.len(), text.len()).into(),
    );

    Ok(msgs)
}

pub async fn send_message(agent_id: &str, payload: &str, attachments: &[String]) -> Result<(), String> {
    let body = if attachments.is_empty() {
        serde_json::json!({ "payload": payload })
    } else {
        serde_json::json!({ "payload": payload, "attachments": attachments })
    };
    let resp = post(&format!("{BASE_URL}/agents/{agent_id}/inbox"))
        .json(&body)
        .map_err(|e| format!("send_message serialize failed: {e}"))?
        .send()
        .await
        .map_err(|e| format!("send_message request failed: {e}"))?;

    if !resp.ok() {
        return Err(format!("send_message returned status {}", resp.status()));
    }
    Ok(())
}

pub async fn send_priority_message(
    agent_id: &str,
    payload: &str,
    attachments: &[String],
    callback_id: Option<&str>,
) -> Result<(), String> {
    let mut body = serde_json::json!({ "payload": payload });
    if !attachments.is_empty() {
        body["attachments"] = serde_json::json!(attachments);
    }
    if let Some(cid) = callback_id {
        body["callback_id"] = serde_json::json!(cid);
    }
    let resp = post(&format!("{BASE_URL}/agents/{agent_id}/priority"))
        .json(&body)
        .map_err(|e| format!("send_priority serialize failed: {e}"))?
        .send()
        .await
        .map_err(|e| format!("send_priority request failed: {e}"))?;

    if !resp.ok() {
        return Err(format!("send_priority returned status {}", resp.status()));
    }
    Ok(())
}

pub async fn terminate_agent(agent_id: &str) -> Result<(), String> {
    let resp = post(&format!("{BASE_URL}/agents/{agent_id}/terminate"))
        .send()
        .await
        .map_err(|e| format!("terminate_agent request failed: {e}"))?;

    if !resp.ok() {
        return Err(format!("terminate_agent returned status {}", resp.status()));
    }
    Ok(())
}

pub async fn delete_message(agent_id: &str, msg_id: &str) -> Result<(), String> {
    let resp = delete(&format!("{BASE_URL}/agents/{agent_id}/inbox/{msg_id}"))
        .send()
        .await
        .map_err(|e| format!("delete_message request failed: {e}"))?;

    if !resp.ok() {
        return Err(format!("delete_message returned status {}", resp.status()));
    }
    Ok(())
}

#[derive(Debug, Deserialize)]
pub struct UploadFileResponse {
    pub path: String,
    #[allow(dead_code)]
    pub size_bytes: u64,
    #[allow(dead_code)]
    pub mime_type: String,
}

#[derive(Debug, Deserialize)]
pub struct SystemPromptResponse {
    pub value: Option<String>,
}

pub async fn fetch_system_prompt() -> Result<Option<String>, String> {
    let resp = get(&format!("{BASE_URL}/settings/system-prompt"))
        .send()
        .await
        .map_err(|e| format!("fetch_system_prompt request failed: {e}"))?;

    if !resp.ok() {
        return Err(format!("fetch_system_prompt returned status {}", resp.status()));
    }

    let data = resp.json::<SystemPromptResponse>()
        .await
        .map_err(|e| format!("fetch_system_prompt parse failed: {e}"))?;
    Ok(data.value)
}

pub async fn upload_file(file: &web_sys::File) -> Result<UploadFileResponse, String> {
    let form_data = web_sys::FormData::new()
        .map_err(|e| format!("FormData::new failed: {e:?}"))?;

    form_data
        .append_with_blob("file", file)
        .map_err(|e| format!("FormData append failed: {e:?}"))?;

    let resp = post(&format!("{BASE_URL}/files"))
        .body(form_data)
        .map_err(|e| format!("upload_file body failed: {e}"))?
        .send()
        .await
        .map_err(|e| format!("upload_file request failed: {e}"))?;

    if !resp.ok() {
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        return Err(format!("upload_file returned status {status}: {text}"));
    }

    resp.json::<UploadFileResponse>()
        .await
        .map_err(|e| format!("upload_file parse failed: {e}"))
}

/// Create a new agent via POST /agents. Returns the server-assigned agent.
/// `model`: `None` → omit from body (AMS applies default tier); `Some(s)` → send as model override.
pub async fn create_agent(
    title: &str,
    system_prompt: Option<&str>,
    model: Option<&str>,
) -> Result<AgentResponse, String> {
    let mut body = serde_json::json!({ "title": title });
    if let Some(sp) = system_prompt {
        body["system_prompt"] = serde_json::json!(sp);
    }
    if let Some(m) = model {
        body["model"] = serde_json::json!(m);
    }
    let resp = post(&format!("{BASE_URL}/agents"))
        .json(&body)
        .map_err(|e| format!("create_agent serialize failed: {e}"))?
        .send()
        .await
        .map_err(|e| format!("create_agent request failed: {e}"))?;

    if !resp.ok() {
        return Err(format!("create_agent returned status {}", resp.status()));
    }

    resp.json::<AgentResponse>()
        .await
        .map_err(|e| format!("create_agent parse failed: {e}"))
}

/// Update an existing agent via PUT /agents/{id}. Partial update.
/// `model` is always sent: `Some(s)` → set to `s`; `None` → explicit JSON `null` (revert to tier default).
/// This matches the config panel semantics where the dropdown always carries an explicit state.
pub async fn update_agent(
    id: &str,
    title: Option<&str>,
    system_prompt: Option<&str>,
    model: Option<&str>,
) -> Result<AgentResponse, String> {
    let mut body = serde_json::json!({});
    if let Some(t) = title {
        body["title"] = serde_json::json!(t);
    }
    if let Some(sp) = system_prompt {
        body["system_prompt"] = serde_json::json!(sp);
    }
    // Always include model — `None` serializes to JSON null (AMS: use default tier).
    body["model"] = serde_json::json!(model);
    let resp = put(&format!("{BASE_URL}/agents/{id}"))
        .json(&body)
        .map_err(|e| format!("update_agent serialize failed: {e}"))?
        .send()
        .await
        .map_err(|e| format!("update_agent request failed: {e}"))?;

    if !resp.ok() {
        return Err(format!("update_agent returned status {}", resp.status()));
    }

    resp.json::<AgentResponse>()
        .await
        .map_err(|e| format!("update_agent parse failed: {e}"))
}

#[derive(Debug, Deserialize)]
pub struct AgentResponse {
    pub id: String,
    pub title: String,
    #[allow(dead_code)]
    pub status: String,
    pub system_prompt: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
}

/// Create a new effect node via POST /effects.
/// Fetch all effect nodes.
pub async fn fetch_effects() -> Result<Vec<EffectData>, String> {
    let resp = get(&format!("{BASE_URL}/effects"))
        .send()
        .await
        .map_err(|e| format!("fetch_effects request failed: {e}"))?;

    if !resp.ok() {
        return Err(format!("fetch_effects returned status {}", resp.status()));
    }

    resp.json::<Vec<EffectData>>()
        .await
        .map_err(|e| format!("fetch_effects parse failed: {e}"))
}

#[derive(Debug, Deserialize)]
pub struct EffectData {
    pub id: String,
    pub title: String,
    pub node_type: String,
    pub config: serde_json::Value,
    #[serde(default)]
    pub discoverable: bool,
}

/// Fetch effect nodes connected to an agent.
pub async fn fetch_agent_effects(agent_id: &str) -> Result<Vec<EffectData>, String> {
    let resp = get(&format!("{BASE_URL}/agents/{agent_id}/effects"))
        .send()
        .await
        .map_err(|e| format!("fetch_agent_effects request failed: {e}"))?;

    if !resp.ok() {
        return Err(format!("fetch_agent_effects returned status {}", resp.status()));
    }

    resp.json::<Vec<EffectData>>()
        .await
        .map_err(|e| format!("fetch_agent_effects parse failed: {e}"))
}

/// Connect an agent to an effect node (injects tool).
pub async fn connect_effect(agent_id: &str, effect_id: &str) -> Result<(), String> {
    let body = serde_json::json!({ "effect_id": effect_id });
    let resp = post(&format!("{BASE_URL}/agents/{agent_id}/effects"))
        .json(&body)
        .map_err(|e| format!("connect_effect serialize failed: {e}"))?
        .send()
        .await
        .map_err(|e| format!("connect_effect request failed: {e}"))?;

    if !resp.ok() {
        return Err(format!("connect_effect returned status {}", resp.status()));
    }
    Ok(())
}

/// Disconnect an agent from an effect node (removes tool).
pub async fn disconnect_effect(agent_id: &str, effect_id: &str) -> Result<(), String> {
    let resp = delete(&format!("{BASE_URL}/agents/{agent_id}/effects/{effect_id}"))
        .send()
        .await
        .map_err(|e| format!("disconnect_effect request failed: {e}"))?;

    if !resp.ok() {
        return Err(format!("disconnect_effect returned status {}", resp.status()));
    }
    Ok(())
}

pub async fn create_effect(
    title: &str,
    node_type: &str,
    config: &serde_json::Value,
    discoverable: bool,
) -> Result<EffectResponse, String> {
    let body = serde_json::json!({
        "title": title,
        "node_type": node_type,
        "config": config,
        "discoverable": discoverable,
    });
    let resp = post(&format!("{BASE_URL}/effects"))
        .json(&body)
        .map_err(|e| format!("create_effect serialize failed: {e}"))?
        .send()
        .await
        .map_err(|e| format!("create_effect request failed: {e}"))?;

    if !resp.ok() {
        return Err(format!("create_effect returned status {}", resp.status()));
    }

    resp.json::<EffectResponse>()
        .await
        .map_err(|e| format!("create_effect parse failed: {e}"))
}

/// Update an existing effect node via PUT /effects/{id}.
pub async fn update_effect(
    id: &str,
    title: Option<&str>,
    config: Option<&serde_json::Value>,
    discoverable: Option<bool>,
) -> Result<EffectResponse, String> {
    let mut body = serde_json::json!({});
    if let Some(t) = title {
        body["title"] = serde_json::json!(t);
    }
    if let Some(c) = config {
        body["config"] = c.clone();
    }
    if let Some(d) = discoverable {
        body["discoverable"] = serde_json::json!(d);
    }
    let resp = put(&format!("{BASE_URL}/effects/{id}"))
        .json(&body)
        .map_err(|e| format!("update_effect serialize failed: {e}"))?
        .send()
        .await
        .map_err(|e| format!("update_effect request failed: {e}"))?;

    if !resp.ok() {
        return Err(format!("update_effect returned status {}", resp.status()));
    }

    resp.json::<EffectResponse>()
        .await
        .map_err(|e| format!("update_effect parse failed: {e}"))
}

/// Delete an effect node via DELETE /effects/{id}.
pub async fn delete_effect(id: &str) -> Result<(), String> {
    let resp = delete(&format!("{BASE_URL}/effects/{id}"))
        .send()
        .await
        .map_err(|e| format!("delete_effect request failed: {e}"))?;

    if !resp.ok() {
        return Err(format!("delete_effect returned status {}", resp.status()));
    }
    Ok(())
}

#[derive(Debug, Deserialize)]
pub struct EffectResponse {
    pub id: String,
}

pub async fn set_system_prompt(value: &str) -> Result<(), String> {
    let body = serde_json::json!({ "value": value });
    let resp = put(&format!("{BASE_URL}/settings/system-prompt"))
        .json(&body)
        .map_err(|e| format!("set_system_prompt serialize failed: {e}"))?
        .send()
        .await
        .map_err(|e| format!("set_system_prompt request failed: {e}"))?;

    if !resp.ok() {
        return Err(format!("set_system_prompt returned status {}", resp.status()));
    }
    Ok(())
}

// ============================================================================
// Auth endpoints — see docs/api/http.md → Auth, docs/api/models.md → User
// ============================================================================

#[derive(Debug, Deserialize)]
struct ApiErrorBody {
    #[serde(default)]
    error: String,
    #[allow(dead_code)]
    #[serde(default)]
    code: String,
}

/// `POST /login {display_name}` — creates or fetches the user, sets the
/// `ams_session` cookie. The browser handles cookie storage automatically.
pub async fn login(display_name: &str) -> Result<User, AuthError> {
    let body = serde_json::json!({ "display_name": display_name });
    let resp = post(&format!("{BASE_URL}/login"))
        .json(&body)
        .map_err(|e| AuthError::Network(format!("login serialize failed: {e}")))?
        .send()
        .await
        .map_err(|e| AuthError::Network(format!("login request failed: {e}")))?;

    let status = resp.status();
    if status == 200 {
        return resp
            .json::<User>()
            .await
            .map_err(|e| AuthError::Network(format!("login parse failed: {e}")));
    }
    if status == 400 {
        // Try to parse the structured error body for the user-facing message.
        let msg = resp
            .json::<ApiErrorBody>()
            .await
            .map(|b| b.error)
            .unwrap_or_else(|_| "invalid display name".to_string());
        return Err(AuthError::InvalidDisplayName(msg));
    }
    Err(AuthError::Network(format!("login returned status {status}")))
}

/// `POST /logout` — clears the session cookie. Best-effort: callers usually
/// ignore the result and clear local state regardless.
pub async fn logout() -> Result<(), AuthError> {
    let resp = post(&format!("{BASE_URL}/logout"))
        .send()
        .await
        .map_err(|e| AuthError::Network(format!("logout request failed: {e}")))?;
    if resp.ok() {
        Ok(())
    } else if resp.status() == 401 {
        Err(AuthError::Unauthorized)
    } else {
        Err(AuthError::Network(format!(
            "logout returned status {}",
            resp.status()
        )))
    }
}

/// `GET /me` — returns the current user, or `Unauthorized` if there's no
/// valid session cookie. Used for the initial bootstrap probe.
pub async fn fetch_me() -> Result<User, AuthError> {
    let resp = get(&format!("{BASE_URL}/me"))
        .send()
        .await
        .map_err(|e| AuthError::Network(format!("fetch_me request failed: {e}")))?;
    let status = resp.status();
    if status == 200 {
        return resp
            .json::<User>()
            .await
            .map_err(|e| AuthError::Network(format!("fetch_me parse failed: {e}")));
    }
    if status == 401 {
        return Err(AuthError::Unauthorized);
    }
    Err(AuthError::Network(format!("fetch_me returned status {status}")))
}

/// `GET /users` — full list of users who've ever logged in. Used to resolve
/// sender display names for multi-user message attribution. Not called in the
pub async fn fetch_users() -> Result<Vec<User>, AuthError> {
    let resp = get(&format!("{BASE_URL}/users"))
        .send()
        .await
        .map_err(|e| AuthError::Network(format!("fetch_users request failed: {e}")))?;
    let status = resp.status();
    if status == 200 {
        return resp
            .json::<Vec<User>>()
            .await
            .map_err(|e| AuthError::Network(format!("fetch_users parse failed: {e}")));
    }
    if status == 401 {
        return Err(AuthError::Unauthorized);
    }
    Err(AuthError::Network(format!("fetch_users returned status {status}")))
}

/// Pending user-facing callbacks from `GET /callbacks/pending`.
#[derive(Debug, Deserialize)]
pub struct PendingCallback {
    pub id: String,
    pub from_agent: String,
    #[serde(default)]
    pub target_user_id: Option<String>,
    #[serde(default)]
    pub question: Option<String>,
    #[serde(default)]
    pub options: Option<Vec<String>>,
}

pub async fn fetch_pending_callbacks() -> Result<Vec<PendingCallback>, String> {
    let resp = get(&format!("{BASE_URL}/callbacks/pending"))
        .send()
        .await
        .map_err(|e| format!("fetch_pending_callbacks request failed: {e}"))?;

    if !resp.ok() {
        return Err(format!("fetch_pending_callbacks returned status {}", resp.status()));
    }

    resp.json::<Vec<PendingCallback>>()
        .await
        .map_err(|e| format!("fetch_pending_callbacks parse failed: {e}"))
}

// ============================================================================
// GitHub OAuth endpoints — see docs/api/http.md → GitHub Auth
// ============================================================================

#[derive(Debug, Deserialize)]
struct GithubStatusResponse {
    configured: bool,
    connected: bool,
    github_login: Option<String>,
    github_name: Option<String>,
    scopes: Option<String>,
    connected_by: Option<GithubConnectedByResponse>,
}

#[derive(Debug, Deserialize)]
struct GithubConnectedByResponse {
    id: String,
    display_name: String,
}

/// `GET /auth/github/status` — current GitHub connection state. Never returns
/// the access token. Translates HTTP 503 (`github_not_configured`) into
/// `GithubAuthState::NotConfigured`.
pub async fn fetch_github_status() -> Result<GithubAuthState, String> {
    let resp = get(&format!("{BASE_URL}/auth/github/status"))
        .send()
        .await
        .map_err(|e| format!("fetch_github_status request failed: {e}"))?;

    if resp.status() == 503 {
        return Ok(GithubAuthState::NotConfigured);
    }
    if !resp.ok() {
        return Err(format!("fetch_github_status returned status {}", resp.status()));
    }

    let body: GithubStatusResponse = resp
        .json()
        .await
        .map_err(|e| format!("fetch_github_status parse failed: {e}"))?;

    if !body.configured {
        return Ok(GithubAuthState::NotConfigured);
    }
    if !body.connected {
        return Ok(GithubAuthState::Disconnected);
    }
    Ok(GithubAuthState::Connected {
        login: body.github_login.unwrap_or_default(),
        name: body.github_name,
        scopes: body.scopes.unwrap_or_default(),
        connected_by: body.connected_by.map(|cb| GithubConnectedBy {
            id: cb.id,
            display_name: cb.display_name,
        }),
    })
}

/// `POST /auth/github/disconnect` — clears the GitHub connection. Idempotent.
pub async fn post_github_disconnect() -> Result<(), String> {
    let resp = post(&format!("{BASE_URL}/auth/github/disconnect"))
        .send()
        .await
        .map_err(|e| format!("post_github_disconnect request failed: {e}"))?;

    if !resp.ok() {
        return Err(format!(
            "post_github_disconnect returned status {}",
            resp.status()
        ));
    }
    Ok(())
}
