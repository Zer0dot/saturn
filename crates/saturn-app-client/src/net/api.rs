use gloo_net::http::RequestBuilder;
use serde::de::DeserializeOwned;
use serde::Deserialize;
use web_sys::RequestCredentials;

use crate::models::{
    AgentNode, AgentStatus, AskedQuestion, AskedQuestionStatus, Asker, CustomProvider,
    DefaultTierResponse, GithubAuthState, GraphEdgeData, HistoryEntry, HttpAuthKind, InboxMessage,
    Integration, IntegrationSummary, ListProvidersResponse, ModelEntry, ModelsResponse,
    ProviderKeysSummary, ReasoningEffortResponse, TestResult, TierModels, TierName, User, UserRef,
    WorkstreamData,
};
use std::collections::HashMap;

pub const BASE_URL: &str = "/api/v1";

// Credential-aware request constructors. Every API call must go through these
// so the Saturn session cookie is sent with every request — Saturn gates all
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

// Most JSON endpoints share four failure modes — body serialize, network send,
// non-2xx status, response parse — each needing a distinctly-prefixed error so
// the message points at the failing layer. These helpers fold that chain into
// one call while preserving per-endpoint name prefixes and the two error-body
// formats Saturn speaks (status-only vs status + response text).
async fn api_call<T: DeserializeOwned>(
    req: RequestBuilder,
    body: Option<&serde_json::Value>,
    name: &str,
    verbose_error: bool,
) -> Result<T, String> {
    let resp = match body {
        Some(b) => {
            req.json(b)
                .map_err(|e| format!("{name} serialize failed: {e}"))?
                .send()
                .await
        }
        None => req.send().await,
    }
    .map_err(|e| format!("{name} request failed: {e}"))?;

    if !resp.ok() {
        let status = resp.status();
        if verbose_error {
            let text = resp.text().await.unwrap_or_default();
            return Err(format!("{name} returned {status}: {text}"));
        }
        return Err(format!("{name} returned status {status}"));
    }

    resp.json::<T>()
        .await
        .map_err(|e| format!("{name} parse failed: {e}"))
}

async fn api_call_unit(
    req: RequestBuilder,
    body: Option<&serde_json::Value>,
    name: &str,
    verbose_error: bool,
) -> Result<(), String> {
    let resp = match body {
        Some(b) => {
            req.json(b)
                .map_err(|e| format!("{name} serialize failed: {e}"))?
                .send()
                .await
        }
        None => req.send().await,
    }
    .map_err(|e| format!("{name} request failed: {e}"))?;

    if !resp.ok() {
        let status = resp.status();
        if verbose_error {
            let text = resp.text().await.unwrap_or_default();
            return Err(format!("{name} returned {status}: {text}"));
        }
        return Err(format!("{name} returned status {status}"));
    }
    Ok(())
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
    #[serde(default)]
    pub ephemeral_parent_id: Option<String>,
    /// Populated when `status == "errored"`. Persisted on the Saturn side so
    /// late-arriving clients see the banner without needing the live
    /// `agent.errored` SSE event.
    #[serde(default)]
    pub error_message: Option<String>,
}

impl From<GraphNodeData> for AgentNode {
    fn from(data: GraphNodeData) -> Self {
        let status = match data.status.as_str() {
            "idle" => AgentStatus::Idle,
            "executing" => AgentStatus::Executing,
            "errored" => AgentStatus::Errored,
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
            ephemeral_parent_id: data.ephemeral_parent_id,
            prompt_addendum: None,
            model: None,
            reasoning_effort: None,
            inbox_count: 0,
            compacting: false,
            interrupted: false,
            error_message: data.error_message,
        }
    }
}

/// Whether a `/graph` edge should survive bootstrap hydration: both endpoints
/// must exist as nodes AND neither may be an ephemeral fork. Mirrors the live
/// `handle_message_sent` invariant (net/sse.rs) — a persistent message edge
/// to/from a fork outlives the fork's ~1s lifetime and, after a refresh, would
/// render as a stray solid line straight to the orbiting fork. The live path
/// never creates such edges; the hydration path must drop them to match.
pub fn keep_bootstrap_edge(nodes: &HashMap<String, AgentNode>, from: &str, to: &str) -> bool {
    let persistent = |id: &str| nodes.get(id).is_some_and(|n| !n.is_ephemeral());
    persistent(from) && persistent(to)
}

/// Deterministic fallback position for a node id. Used when bootstrap or a
/// spawn event doesn't have a better position (no localStorage, no viz-server
/// seed). Produces a ring around the origin scaled by the id hash so nodes
/// don't all stack at (0, 0).
pub fn initial_position_for(id: &str) -> (f64, f64) {
    let hash = id
        .bytes()
        .fold(0u32, |a, b| a.wrapping_mul(31).wrapping_add(b as u32));
    let angle = (hash % 360) as f64 * std::f64::consts::PI / 180.0;
    let radius = 100.0 + (hash % 200) as f64;
    (angle.cos() * radius, angle.sin() * radius)
}

/// Fetch a single agent's full details (includes system_prompt).
pub async fn fetch_agent(id: &str) -> Result<AgentResponse, String> {
    api_call(
        get(&format!("{BASE_URL}/agents/{id}")),
        None,
        "fetch_agent",
        false,
    )
    .await
}

pub async fn fetch_graph() -> Result<GraphResponse, String> {
    api_call(
        get(&format!("{BASE_URL}/graph")),
        None,
        "fetch_graph",
        false,
    )
    .await
}

pub async fn fetch_workstreams() -> Result<Vec<WorkstreamData>, String> {
    api_call(
        get(&format!("{BASE_URL}/workstreams")),
        None,
        "fetch_workstreams",
        false,
    )
    .await
}

pub async fn fetch_history(
    agent_id: &str,
    limit: u32,
    offset: u32,
) -> Result<Vec<HistoryEntry>, String> {
    // Always request DESC so `offset` paginates older→older from the most recent entry.
    // Reverse client-side so callers still see ASC (oldest-first) — preserves the
    // chat-rendering contract while fixing the >200-entry truncation bug.
    let mut entries: Vec<HistoryEntry> = api_call(
        get(&format!(
            "{BASE_URL}/agents/{agent_id}/history?limit={limit}&offset={offset}&order=desc"
        )),
        None,
        "fetch_history",
        false,
    )
    .await?;
    entries.reverse();
    Ok(entries)
}

/// `GET /agents/{id}/integrations` — list summaries connected to this agent.
pub async fn fetch_integrations(agent_id: &str) -> Result<Vec<IntegrationSummary>, String> {
    api_call(
        get(&format!("{BASE_URL}/agents/{agent_id}/integrations")),
        None,
        "fetch_integrations",
        false,
    )
    .await
}

/// `GET /agents/{id}/integrations/{int_id}` — full integration detail with
/// the kind-specific `config` block. Used to populate the Edit modal.
pub async fn fetch_integration_detail(agent_id: &str, int_id: &str) -> Result<Integration, String> {
    api_call(
        get(&format!(
            "{BASE_URL}/agents/{agent_id}/integrations/{int_id}"
        )),
        None,
        "fetch_integration_detail",
        false,
    )
    .await
}

/// `POST /agents/{id}/integrations` — create an HTTP integration. Saturn only
/// accepts `kind=http` in Stream 3 (MCP/Schedule/Webhook return 501).
/// `credential_token` is sent only on create; Saturn persists the credential
/// (Stream 1 primitive) and returns `credential_status: "set" | "missing"`.
#[allow(clippy::too_many_arguments)]
pub async fn create_http_integration(
    agent_id: &str,
    name: &str,
    url: &str,
    method: &str,
    headers: &HashMap<String, String>,
    body_schema: &serde_json::Value,
    auth_kind: HttpAuthKind,
    credential_token: Option<&str>,
    tool_name: &str,
    tool_description: &str,
) -> Result<Integration, String> {
    let auth_str = match auth_kind {
        HttpAuthKind::None => "none",
        HttpAuthKind::Bearer => "bearer",
        HttpAuthKind::ApiKey => "api_key",
        HttpAuthKind::Basic => "basic",
        HttpAuthKind::UrlInline => "url_inline",
    };
    let mut body = serde_json::json!({
        "kind": "http",
        "name": name,
        "url": url,
        "method": method,
        "headers": headers,
        "body_schema": body_schema,
        "auth_kind": auth_str,
        "tool_name": tool_name,
        "tool_description": tool_description,
    });
    if let Some(tok) = credential_token {
        if !tok.is_empty() {
            body["credential_token"] = serde_json::json!(tok);
        }
    }

    api_call(
        post(&format!("{BASE_URL}/agents/{agent_id}/integrations")),
        Some(&body),
        "create_http_integration",
        true,
    )
    .await
}

/// `PUT /agents/{id}/integrations/{int_id}` — partial update. Body shape:
/// `{ name?, config_patch? }`. Kind cannot change; credential cannot be set
/// here (no Saturn endpoint until Stream 4a's agent flow). `config_patch` is
/// recursively merged into the existing config.
pub async fn update_integration(
    agent_id: &str,
    int_id: &str,
    name: Option<&str>,
    config_patch: Option<&serde_json::Value>,
) -> Result<Integration, String> {
    let mut body = serde_json::json!({});
    if let Some(n) = name {
        body["name"] = serde_json::json!(n);
    }
    if let Some(patch) = config_patch {
        body["config_patch"] = patch.clone();
    }

    api_call(
        put(&format!(
            "{BASE_URL}/agents/{agent_id}/integrations/{int_id}"
        )),
        Some(&body),
        "update_integration",
        true,
    )
    .await
}

/// `DELETE /agents/{id}/integrations/{int_id}` — works for all kinds.
pub async fn delete_integration(agent_id: &str, int_id: &str) -> Result<(), String> {
    api_call_unit(
        delete(&format!(
            "{BASE_URL}/agents/{agent_id}/integrations/{int_id}"
        )),
        None,
        "delete_integration",
        false,
    )
    .await
}

/// HTTP `/test` response. `ok` is `true` iff Saturn got a 2xx/3xx back.
#[derive(Debug, Deserialize)]
pub struct IntegrationTestResponse {
    pub ok: bool,
    #[serde(default)]
    pub status: Option<u16>,
    // Wire contract with Saturn (`integrations-contract/claude-AMS reply.md`):
    // Saturn returns a body preview on /test responses. Currently unused — the
    // test pill only flashes pass/fail/status — but the field stays so we
    // can surface it in the form once the integrations UI grows a details view.
    #[allow(dead_code)]
    #[serde(default)]
    pub body_preview: Option<String>,
    #[serde(default)]
    pub error: Option<String>,
}

/// `POST /agents/{id}/integrations/{int_id}/test` — HTTP integrations only.
/// Optional payload is sent as the request body for non-GET methods. Saturn
/// emits `integration.test_failed` on non-2xx/3xx; we still return Ok with
/// `ok=false` so the form can flash a status pill inline.
pub async fn test_http_integration(
    agent_id: &str,
    int_id: &str,
    payload: Option<&serde_json::Value>,
) -> Result<IntegrationTestResponse, String> {
    let body = match payload {
        Some(p) => serde_json::json!({ "payload": p }),
        None => serde_json::json!({}),
    };
    api_call(
        post(&format!(
            "{BASE_URL}/agents/{agent_id}/integrations/{int_id}/test"
        )),
        Some(&body),
        "test_http_integration",
        true,
    )
    .await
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

    let text = resp
        .text()
        .await
        .map_err(|e| format!("fetch_inbox read body failed: {e}"))?;

    let msgs = serde_json::from_str::<Vec<InboxMessage>>(&text).map_err(|e| {
        let msg = format!("fetch_inbox parse failed: {e}");
        web_sys::console::warn_1(&msg.clone().into());
        msg
    })?;

    web_sys::console::log_1(
        &format!("[fetch_inbox] {} items ({} bytes)", msgs.len(), text.len()).into(),
    );

    Ok(msgs)
}

pub async fn send_message(
    agent_id: &str,
    payload: &str,
    attachments: &[String],
) -> Result<(), String> {
    let body = if attachments.is_empty() {
        serde_json::json!({ "payload": payload })
    } else {
        serde_json::json!({ "payload": payload, "attachments": attachments })
    };
    api_call_unit(
        post(&format!("{BASE_URL}/agents/{agent_id}/inbox")),
        Some(&body),
        "send_message",
        false,
    )
    .await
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
    api_call_unit(
        post(&format!("{BASE_URL}/agents/{agent_id}/priority")),
        Some(&body),
        "send_priority",
        false,
    )
    .await
}

pub async fn terminate_agent(agent_id: &str) -> Result<(), String> {
    api_call_unit(
        post(&format!("{BASE_URL}/agents/{agent_id}/terminate")),
        None,
        "terminate_agent",
        false,
    )
    .await
}

/// Clear an agent's `errored` state so the dispatcher re-picks it up. The
/// queued message that originally tripped the LLM stays in the inbox and
/// re-runs on the next tick — caller is responsible for deleting that message
/// first if the message itself is the problem.
pub async fn retry_agent(agent_id: &str) -> Result<(), String> {
    api_call_unit(
        post(&format!("{BASE_URL}/agents/{agent_id}/retry")),
        None,
        "retry_agent",
        false,
    )
    .await
}

/// Response shape for `POST /agents/{id}/stop`. Used to drive the toast copy
/// — `was_executing` predicts whether an `agent.interrupted` event will
/// follow, `obligations_failed` is the cascade count.
#[derive(Debug, Deserialize)]
pub struct StopAgentResponse {
    #[allow(dead_code)]
    pub stopped: bool,
    pub was_executing: bool,
    pub obligations_failed: u32,
}

/// Halt an agent's current turn without terminating it. Idempotent on already-
/// idle agents (returns `was_executing: false`). 409 on already-terminated.
pub async fn stop_agent(agent_id: &str) -> Result<StopAgentResponse, String> {
    api_call(
        post(&format!("{BASE_URL}/agents/{agent_id}/stop")),
        None,
        "stop_agent",
        false,
    )
    .await
}

/// Response shape for `POST /agents/stop-all`. Saturn fans the per-agent stop
/// primitive across every non-terminated agent; per-agent errors are logged
/// but don't fail the call.
#[derive(Debug, Deserialize)]
pub struct StopAllResponse {
    pub stopped: u32,
    pub obligations_failed_total: u32,
}

pub async fn stop_all() -> Result<StopAllResponse, String> {
    api_call(
        post(&format!("{BASE_URL}/agents/stop-all")),
        None,
        "stop_all",
        false,
    )
    .await
}

/// Response shape for `POST /agents/clear-all`. Two-pass drain: pass 1 fails
/// every outbound asker callback (incl. awaiting-user `ask_user`s), pass 2
/// drains every agent's unprocessed inbox. Saturn de-dups the inbound-callback
/// cascade so pass-1 failures don't get re-cascaded in pass 2.
#[derive(Debug, Deserialize)]
pub struct ClearAllResponse {
    pub agents_cleared: u32,
    pub messages_deleted_total: u32,
    pub outbound_callbacks_failed: u32,
    pub awaiting_user_callbacks_failed: u32,
    pub inbound_callbacks_failed: u32,
    pub auto_terminated_forks: u32,
}

/// Canvas-wide drain. Pairs with `pause_dispatcher` for the panic-button
/// composition. Per-row UI drain still flows through the existing
/// `message.deleted { reason: "cleared" }` SSE events; this call's return body
/// carries the aggregate counters for the operator toast.
pub async fn clear_all() -> Result<ClearAllResponse, String> {
    api_call(
        post(&format!("{BASE_URL}/agents/clear-all")),
        None,
        "clear_all",
        false,
    )
    .await
}

/// Response shape for `GET /dispatcher/status` and `POST /dispatcher/pause`.
/// `paused_since` is `None` when not paused; `Some(unix_seconds)` otherwise.
/// Saturn doesn't emit `paused_since` on the `/resume` response, which carries
/// just `{ "paused": false }` — see `resume_dispatcher` (returns `()`).
#[derive(Debug, Clone, Deserialize)]
pub struct DispatcherStatus {
    pub paused: bool,
    #[serde(default)]
    pub paused_since: Option<u64>,
}

/// Current pause state. Cheap call; the bootstrap path fires this on every
/// SSE (re)connect so the client reconciles after disconnect windows.
pub async fn fetch_dispatcher_status() -> Result<DispatcherStatus, String> {
    api_call(
        get(&format!("{BASE_URL}/dispatcher/status")),
        None,
        "fetch_dispatcher_status",
        false,
    )
    .await
}

/// Freeze the dispatcher loop. Idempotent — repeated calls return the existing
/// `paused_since`. Saturn emits `dispatcher.paused` only on actual state flip;
/// callers can update local state from this response without waiting for SSE.
pub async fn pause_dispatcher() -> Result<DispatcherStatus, String> {
    api_call(
        post(&format!("{BASE_URL}/dispatcher/pause")),
        None,
        "pause_dispatcher",
        false,
    )
    .await
}

/// Unfreeze the dispatcher loop. Idempotent. Response is `{ paused: false }`
/// — we discard it; local state flips to `paused = false` on Ok and the SSE
/// `dispatcher.resumed` event re-asserts the same state shortly after.
pub async fn resume_dispatcher() -> Result<(), String> {
    api_call_unit(
        post(&format!("{BASE_URL}/dispatcher/resume")),
        None,
        "resume_dispatcher",
        false,
    )
    .await
}

/// Response shape for `POST /agents/{id}/inbox/clear`. Saturn drains every
/// unprocessed message in one call; cascade per row matches single-delete
/// (linked callback fails → asker notified → `auto_terminate_after_callback`
/// fires on ephemeral askers).
#[derive(Debug, Deserialize)]
pub struct ClearInboxResponse {
    pub deleted: u32,
    pub callbacks_failed: u32,
    pub auto_terminated_forks: u32,
}

/// Idempotent on empty inbox (returns all zeros). Already-processed messages
/// are not affected. Saturn silently skips rows that complete processing
/// between fetch and per-row delete — partial completion under concurrent
/// load is normal and does NOT 409.
pub async fn clear_inbox(agent_id: &str) -> Result<ClearInboxResponse, String> {
    api_call(
        post(&format!("{BASE_URL}/agents/{agent_id}/inbox/clear")),
        None,
        "clear_inbox",
        false,
    )
    .await
}

pub async fn delete_message(agent_id: &str, msg_id: &str) -> Result<(), String> {
    api_call_unit(
        delete(&format!("{BASE_URL}/agents/{agent_id}/inbox/{msg_id}")),
        None,
        "delete_message",
        false,
    )
    .await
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
    let data: SystemPromptResponse = api_call(
        get(&format!("{BASE_URL}/settings/system-prompt")),
        None,
        "fetch_system_prompt",
        false,
    )
    .await?;
    Ok(data.value)
}

pub async fn upload_file(file: &web_sys::File) -> Result<UploadFileResponse, String> {
    let form_data = web_sys::FormData::new().map_err(|e| format!("FormData::new failed: {e:?}"))?;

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
/// `model`: `None` → omit from body (Saturn applies default tier); `Some(s)` → send as model override.
pub async fn create_agent(
    title: &str,
    system_prompt: Option<&str>,
    model: Option<&str>,
    reasoning_effort: Option<&str>,
) -> Result<AgentResponse, String> {
    let mut body = serde_json::json!({ "title": title });
    if let Some(sp) = system_prompt {
        body["system_prompt"] = serde_json::json!(sp);
    }
    if let Some(m) = model {
        body["model"] = serde_json::json!(m);
    }
    if let Some(e) = reasoning_effort {
        body["reasoning_effort"] = serde_json::json!(e);
    }
    api_call(
        post(&format!("{BASE_URL}/agents")),
        Some(&body),
        "create_agent",
        // Verbose so the 409 body's `code: name_collision` reaches the caller
        // for an inline "name already exists" message (see config.rs).
        true,
    )
    .await
}

/// Update an existing agent via PUT /agents/{id}. Partial update.
/// `model` is always sent: `Some(s)` → set to `s`; `None` → explicit JSON `null` (revert to tier default).
/// This matches the config panel semantics where the dropdown always carries an explicit state.
pub async fn update_agent(
    id: &str,
    title: Option<&str>,
    system_prompt: Option<&str>,
    model: Option<&str>,
    reasoning_effort: Option<&str>,
) -> Result<AgentResponse, String> {
    let mut body = serde_json::json!({});
    if let Some(t) = title {
        body["title"] = serde_json::json!(t);
    }
    if let Some(sp) = system_prompt {
        body["system_prompt"] = serde_json::json!(sp);
    }
    // Always include model — `None` serializes to JSON null (Saturn: use default tier).
    body["model"] = serde_json::json!(model);
    // Same semantics for reasoning effort — `None` → JSON null (inherit global default).
    body["reasoning_effort"] = serde_json::json!(reasoning_effort);
    api_call(
        put(&format!("{BASE_URL}/agents/{id}")),
        Some(&body),
        "update_agent",
        // Verbose so a rename's 409 `code: name_collision` reaches the caller
        // for the inline message (same path as create — see config.rs).
        true,
    )
    .await
}

#[derive(Debug, Deserialize)]
pub struct AgentResponse {
    pub id: String,
    #[allow(dead_code)]
    pub status: String,
    pub system_prompt: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub reasoning_effort: Option<String>,
}

// ============================================================================
// BYOK provider-keys + tier-model settings — see docs/api/http.md → Provider
// keys (BYOK) and the 2026-05-25 contract for tier-models endpoints.
// ============================================================================

pub async fn fetch_provider_keys() -> Result<ProviderKeysSummary, String> {
    api_call(
        get(&format!("{BASE_URL}/provider-keys")),
        None,
        "fetch_provider_keys",
        false,
    )
    .await
}

pub async fn set_provider_key(provider: &str, value: &str) -> Result<(), String> {
    let body = serde_json::json!({ "provider": provider, "value": value });
    api_call_unit(
        post(&format!("{BASE_URL}/provider-keys")),
        Some(&body),
        "set_provider_key",
        true,
    )
    .await
}

pub async fn delete_provider_key(provider: &str) -> Result<(), String> {
    api_call_unit(
        delete(&format!("{BASE_URL}/provider-keys/{provider}")),
        None,
        "delete_provider_key",
        false,
    )
    .await
}

// ============================================================================
// Custom LLM providers — user-registered OpenAI-compatible endpoints + their
// models. See docs/api/http.md → Custom providers. Distinct from BYOK keys
// above: a separate store, never surfaced in `/provider-keys`. The create/add/
// test calls pass `verbose_error: true` so Saturn's structured 400/409 bodies
// (`invalid_base_url`, `ssrf_blocked`, `duplicate_model`, …) reach the user.
// ============================================================================

#[derive(Deserialize)]
struct IdResponse {
    id: String,
}

pub async fn fetch_custom_providers() -> Result<Vec<CustomProvider>, String> {
    let resp: ListProvidersResponse = api_call(
        get(&format!("{BASE_URL}/custom-providers")),
        None,
        "fetch_custom_providers",
        false,
    )
    .await?;
    Ok(resp.providers)
}

pub async fn create_custom_provider(
    display_name: &str,
    base_url: &str,
    wire_protocol: &str,
    api_key: &str,
) -> Result<String, String> {
    let body = serde_json::json!({
        "display_name": display_name,
        "base_url": base_url,
        "wire_protocol": wire_protocol,
        "api_key": api_key,
    });
    let resp: IdResponse = api_call(
        post(&format!("{BASE_URL}/custom-providers")),
        Some(&body),
        "create_custom_provider",
        true,
    )
    .await?;
    Ok(resp.id)
}

pub async fn delete_custom_provider(id: &str) -> Result<(), String> {
    api_call_unit(
        delete(&format!("{BASE_URL}/custom-providers/{id}")),
        None,
        "delete_custom_provider",
        false,
    )
    .await
}

pub async fn add_custom_model(
    provider_id: &str,
    model_id: &str,
    display_label: &str,
) -> Result<String, String> {
    let body = serde_json::json!({
        "model_id": model_id,
        "display_label": display_label,
    });
    let resp: IdResponse = api_call(
        post(&format!("{BASE_URL}/custom-providers/{provider_id}/models")),
        Some(&body),
        "add_custom_model",
        true,
    )
    .await?;
    Ok(resp.id)
}

pub async fn delete_custom_model(model_id: &str) -> Result<(), String> {
    api_call_unit(
        delete(&format!("{BASE_URL}/custom-models/{model_id}")),
        None,
        "delete_custom_model",
        false,
    )
    .await
}

/// Validate a base_url + key and discover models in one call. Reaches Saturn,
/// which proxies `GET {base}models`. Never fatal on a bad `/models` response —
/// `TestResult.ok = false` with `error` set still lets the user add models by
/// hand.
pub async fn test_custom_provider(base_url: &str, api_key: &str) -> Result<TestResult, String> {
    let body = serde_json::json!({ "base_url": base_url, "api_key": api_key });
    api_call(
        post(&format!("{BASE_URL}/custom-providers/test")),
        Some(&body),
        "test_custom_provider",
        true,
    )
    .await
}

pub async fn fetch_tier_models() -> Result<TierModels, String> {
    api_call(
        get(&format!("{BASE_URL}/settings/tier-models")),
        None,
        "fetch_tier_models",
        false,
    )
    .await
}

/// Sparse update: each of `cheap` / `normal` / `powerful` is sent only when
/// `Some`. All-`None` is short-circuited locally — Saturn would 400 with
/// `empty_body`; surfacing that as a wire error rather than a no-op invites
/// caller bugs ("why didn't my POST work? oh, I forgot to pass anything").
pub async fn set_tier_models(
    cheap: Option<&str>,
    normal: Option<&str>,
    powerful: Option<&str>,
) -> Result<(), String> {
    if cheap.is_none() && normal.is_none() && powerful.is_none() {
        return Err("set_tier_models called with no fields".into());
    }
    let mut body = serde_json::json!({});
    if let Some(v) = cheap {
        body["cheap"] = serde_json::json!(v);
    }
    if let Some(v) = normal {
        body["normal"] = serde_json::json!(v);
    }
    if let Some(v) = powerful {
        body["powerful"] = serde_json::json!(v);
    }
    api_call_unit(
        post(&format!("{BASE_URL}/settings/tier-models")),
        Some(&body),
        "set_tier_models",
        true,
    )
    .await
}

/// Built-in model catalog. Returns `[{id, genai_name, provider, label,
/// dispatchable}]`. `dispatchable` is a server-computed snapshot against the
/// current BYOK state — refresh on `models.updated` SSE events.
pub async fn fetch_models() -> Result<Vec<ModelEntry>, String> {
    let resp: ModelsResponse = api_call(
        get(&format!("{BASE_URL}/models")),
        None,
        "fetch_models",
        false,
    )
    .await?;
    Ok(resp.models)
}

/// Revert a single tier's alias to the compile default. Idempotent on Saturn
/// side. Pairs with the `tier_models_updated { model: null }` SSE event.
pub async fn delete_tier_model(tier: TierName) -> Result<(), String> {
    api_call_unit(
        delete(&format!(
            "{BASE_URL}/settings/tier-models/{}",
            tier.as_str()
        )),
        None,
        "delete_tier_model",
        false,
    )
    .await
}

pub async fn fetch_default_tier() -> Result<TierName, String> {
    let resp: DefaultTierResponse = api_call(
        get(&format!("{BASE_URL}/settings/models/default")),
        None,
        "fetch_default_tier",
        false,
    )
    .await?;
    Ok(resp.tier)
}

pub async fn set_default_tier(tier: TierName) -> Result<(), String> {
    let body = serde_json::json!({ "tier": tier.as_str() });
    api_call_unit(
        post(&format!("{BASE_URL}/settings/models/default")),
        Some(&body),
        "set_default_tier",
        true,
    )
    .await
}

pub async fn fetch_default_reasoning_effort() -> Result<String, String> {
    let resp: ReasoningEffortResponse = api_call(
        get(&format!("{BASE_URL}/settings/reasoning-effort")),
        None,
        "fetch_default_reasoning_effort",
        false,
    )
    .await?;
    Ok(resp.value)
}

pub async fn set_default_reasoning_effort(value: &str) -> Result<(), String> {
    let body = serde_json::json!({ "value": value });
    api_call_unit(
        post(&format!("{BASE_URL}/settings/reasoning-effort")),
        Some(&body),
        "set_default_reasoning_effort",
        true,
    )
    .await
}

pub async fn set_system_prompt(value: &str) -> Result<(), String> {
    let body = serde_json::json!({ "value": value });
    api_call_unit(
        put(&format!("{BASE_URL}/settings/system-prompt")),
        Some(&body),
        "set_system_prompt",
        false,
    )
    .await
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

/// `POST /login {display_name, timezone?}` — creates or fetches the user,
/// sets the `saturn_session` cookie. The browser handles cookie storage
/// automatically. `timezone` is the browser's IANA zone name; if `None`,
/// the field is omitted from the body (server keeps any previously-stored
/// value rather than clearing it).
pub async fn login(display_name: &str, timezone: Option<&str>) -> Result<User, AuthError> {
    let mut body = serde_json::json!({ "display_name": display_name });
    if let Some(tz) = timezone {
        body["timezone"] = serde_json::Value::String(tz.to_string());
    }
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
    Err(AuthError::Network(format!(
        "login returned status {status}"
    )))
}

/// `PUT /me/display-name {display_name}` — rename the current user. Primary
/// use case: edge-OAuth onboarding where Saturn auto-provisioned the row
/// with a `user-<8hex>` fallback (name collision) and the user wants a real
/// name. Trimmed + 64-char cap + reserved `"system"` rejected server-side;
/// collisions with existing users / active agent titles return 409.
pub async fn set_display_name(display_name: &str) -> Result<User, AuthError> {
    let body = serde_json::json!({ "display_name": display_name });
    let resp = put(&format!("{BASE_URL}/me/display-name"))
        .json(&body)
        .map_err(|e| AuthError::Network(format!("set_display_name serialize failed: {e}")))?
        .send()
        .await
        .map_err(|e| AuthError::Network(format!("set_display_name request failed: {e}")))?;

    let status = resp.status();
    if status == 200 {
        return resp
            .json::<User>()
            .await
            .map_err(|e| AuthError::Network(format!("set_display_name parse failed: {e}")));
    }
    if status == 401 {
        return Err(AuthError::Unauthorized);
    }
    if status == 400 || status == 409 {
        let msg = resp
            .json::<ApiErrorBody>()
            .await
            .map(|b| b.error)
            .unwrap_or_else(|_| match status {
                400 => "invalid display name".to_string(),
                409 => "that name is taken".to_string(),
                _ => "rename failed".to_string(),
            });
        return Err(AuthError::InvalidDisplayName(msg));
    }
    Err(AuthError::Network(format!(
        "set_display_name returned status {status}"
    )))
}

/// `PUT /me/timezone {timezone}` — set, change, or clear the stored zone.
/// `Some(tz)` writes; `None` sends JSON null to clear.
pub async fn set_timezone(timezone: Option<&str>) -> Result<(), AuthError> {
    let body = serde_json::json!({
        "timezone": timezone.map_or(serde_json::Value::Null, |s| s.into()),
    });
    let resp = put(&format!("{BASE_URL}/me/timezone"))
        .json(&body)
        .map_err(|e| AuthError::Network(format!("set_timezone serialize failed: {e}")))?
        .send()
        .await
        .map_err(|e| AuthError::Network(format!("set_timezone request failed: {e}")))?;

    let status = resp.status();
    if status == 204 {
        return Ok(());
    }
    if status == 401 {
        return Err(AuthError::Unauthorized);
    }
    Err(AuthError::Network(format!(
        "set_timezone returned status {status}"
    )))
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
    Err(AuthError::Network(format!(
        "fetch_me returned status {status}"
    )))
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
    Err(AuthError::Network(format!(
        "fetch_users returned status {status}"
    )))
}

/// Typed asker on a `Callback` row. `id` is omitted when `kind == "system"`
/// per `docs/api/models.md` → Callback.
#[derive(Debug, Deserialize)]
pub struct AskerRef {
    pub kind: String,
    #[serde(default)]
    pub id: Option<String>,
}

/// Pending user-facing callbacks from `GET /callbacks/pending`. Shape matches
/// the `Callback` model — only the fields the visualizer consumes are listed
/// (serde ignores unknown fields by default).
#[derive(Debug, Deserialize)]
pub struct PendingCallback {
    pub id: String,
    pub asker: AskerRef,
    pub created_at: i64,
    #[serde(default)]
    pub target_user_id: Option<String>,
    #[serde(default)]
    pub question: Option<String>,
    #[serde(default)]
    pub options: Option<Vec<String>>,
    #[serde(default)]
    pub purpose: Option<String>,
}

pub async fn fetch_pending_callbacks() -> Result<Vec<PendingCallback>, String> {
    api_call(
        get(&format!("{BASE_URL}/callbacks/pending")),
        None,
        "fetch_pending_callbacks",
        false,
    )
    .await
}

/// One of the current user's outbound ephemeral asks from `POST /agents/{id}/ask`.
/// Returned by `GET /callbacks/asked`. Pending entries have `response_payload = None`;
/// fulfilled entries carry the fork's reply inline.
#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
pub struct AskedCallback {
    pub id: String,
    /// The fork that's answering. Persistent target is reachable via the
    /// fork's `ephemeral_parent_id`.
    pub to_agent: String,
    pub created_at: i64,
    #[serde(default)]
    pub question: Option<String>,
    #[serde(default)]
    pub options: Option<Vec<String>>,
    #[serde(default)]
    pub response_payload: Option<String>,
}

#[allow(dead_code)] // bootstrap surface for the asked-questions panel — pending follow-up
pub async fn fetch_asked_callbacks() -> Result<Vec<AskedCallback>, String> {
    api_call(
        get(&format!("{BASE_URL}/callbacks/asked")),
        None,
        "fetch_asked_callbacks",
        false,
    )
    .await
}

#[allow(dead_code)]
#[derive(Debug, Deserialize)]
pub struct AskAgentResponse {
    pub fork_id: String,
    pub callback_id: String,
}

/// Fork the target agent into a one-turn ephemeral responder.
/// `POST /agents/{id}/ask` — see docs/api/http.md.
pub async fn ask_agent(
    target_id: &str,
    question: &str,
    options: &[String],
) -> Result<AskAgentResponse, String> {
    let mut body = serde_json::json!({ "question": question });
    if !options.is_empty() {
        body["options"] = serde_json::json!(options);
    }
    api_call(
        post(&format!("{BASE_URL}/agents/{target_id}/ask")),
        Some(&body),
        "ask_agent",
        false,
    )
    .await
}

/// One row from `GET /agents/{id}/asked-questions` — the `Callback` shape,
/// limited to the fields the Asked tab consumes (serde ignores the rest). All
/// nullable fields are `#[serde(default)]` so an older Saturn that predates
/// `resolved_at`/`fail_reason` still parses (resolution time then falls back to
/// `created_at`).
#[derive(Debug, Deserialize)]
pub struct AskedQuestionRow {
    pub id: String,
    pub asker: AskerRef,
    /// The answering ephemeral fork. The persistent target is the route param.
    pub to_agent: String,
    pub created_at: i64,
    pub status: String,
    #[serde(default)]
    pub question: Option<String>,
    #[serde(default)]
    pub options: Option<Vec<String>>,
    #[serde(default)]
    pub response_payload: Option<String>,
    #[serde(default)]
    pub resolved_at: Option<i64>,
    #[serde(default)]
    pub fail_reason: Option<String>,
}

impl From<AskedQuestionRow> for AskedQuestion {
    fn from(row: AskedQuestionRow) -> Self {
        let asker = match row.asker.kind.as_str() {
            "agent" => Asker::Agent(row.asker.id.unwrap_or_default()),
            "user" => Asker::User(row.asker.id.unwrap_or_default()),
            _ => Asker::System,
        };
        let options = row.options.unwrap_or_default();
        // SSE timestamps are `Date::now()` millis (net/sse.rs); server seconds
        // × 1000 keeps hydrated and live rows on the same scale. `resolved_at`
        // falls back to `created_at` when absent.
        let resolved_at_ms = row.resolved_at.unwrap_or(row.created_at) as f64 * 1000.0;
        let status = match row.status.as_str() {
            "fulfilled" => AskedQuestionStatus::Resolved {
                response: row.response_payload.unwrap_or_default(),
                options: options.clone(),
                at: resolved_at_ms,
            },
            "failed" => AskedQuestionStatus::Failed {
                reason: row.fail_reason.unwrap_or_else(|| "failed".to_string()),
                at: resolved_at_ms,
            },
            _ => AskedQuestionStatus::Pending,
        };
        AskedQuestion {
            callback_id: row.id,
            asker,
            fork_id: row.to_agent,
            question: row.question.unwrap_or_default(),
            options,
            asked_at: row.created_at as f64 * 1000.0,
            status,
        }
    }
}

/// Every question asked of an agent (all asker kinds), newest first, paginated.
/// Canvas-shared: `GET /agents/{id}/asked-questions?limit=&offset=`.
pub async fn fetch_asked_questions(
    agent_id: &str,
    limit: u32,
    offset: u32,
) -> Result<Vec<AskedQuestionRow>, String> {
    api_call(
        get(&format!(
            "{BASE_URL}/agents/{agent_id}/asked-questions?limit={limit}&offset={offset}"
        )),
        None,
        "fetch_asked_questions",
        false,
    )
    .await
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
    connected_by: Option<UserRef>,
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
        return Err(format!(
            "fetch_github_status returned status {}",
            resp.status()
        ));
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
        connected_by: body.connected_by,
    })
}

/// `POST /auth/github/disconnect` — clears the GitHub connection. Idempotent.
pub async fn post_github_disconnect() -> Result<(), String> {
    api_call_unit(
        post(&format!("{BASE_URL}/auth/github/disconnect")),
        None,
        "post_github_disconnect",
        false,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn nodes_for(entries: &[(&str, Option<&str>)]) -> HashMap<String, AgentNode> {
        entries
            .iter()
            .map(|(id, ephemeral_parent)| {
                (
                    id.to_string(),
                    AgentNode::new(
                        id.to_string(),
                        id.to_string(),
                        None,
                        None,
                        ephemeral_parent.map(str::to_string),
                    ),
                )
            })
            .collect()
    }

    #[test]
    fn keeps_edge_between_two_persistent_nodes() {
        let nodes = nodes_for(&[("a", None), ("b", None)]);
        assert!(keep_bootstrap_edge(&nodes, "a", "b"));
    }

    #[test]
    fn drops_edge_to_ephemeral_fork() {
        // A → fork(of B): the live path skips this; bootstrap must too, else it
        // rehydrates as a stray solid line to the orbiting fork.
        let nodes = nodes_for(&[("a", None), ("fork", Some("b"))]);
        assert!(!keep_bootstrap_edge(&nodes, "a", "fork"));
    }

    #[test]
    fn drops_edge_from_ephemeral_fork() {
        let nodes = nodes_for(&[("fork", Some("b")), ("a", None)]);
        assert!(!keep_bootstrap_edge(&nodes, "fork", "a"));
    }

    #[test]
    fn drops_edge_with_missing_endpoint() {
        let nodes = nodes_for(&[("a", None)]);
        assert!(!keep_bootstrap_edge(&nodes, "a", "ghost"));
        assert!(!keep_bootstrap_edge(&nodes, "ghost", "a"));
    }

    fn row(kind: &str, id: Option<&str>, status: &str) -> AskedQuestionRow {
        AskedQuestionRow {
            id: "cb1".to_string(),
            asker: AskerRef {
                kind: kind.to_string(),
                id: id.map(str::to_string),
            },
            to_agent: "fork1".to_string(),
            created_at: 1_700,
            status: status.to_string(),
            question: Some("q?".to_string()),
            options: Some(vec!["a".to_string()]),
            response_payload: Some("answer".to_string()),
            resolved_at: Some(1_900),
            fail_reason: Some("responder_terminated".to_string()),
        }
    }

    #[test]
    fn maps_asker_kinds_including_system() {
        assert!(matches!(
            AskedQuestion::from(row("agent", Some("a1"), "pending")).asker,
            Asker::Agent(a) if a == "a1"
        ));
        assert!(matches!(
            AskedQuestion::from(row("user", Some("u1"), "pending")).asker,
            Asker::User(u) if u == "u1"
        ));
        assert!(matches!(
            AskedQuestion::from(row("system", None, "pending")).asker,
            Asker::System
        ));
    }

    #[test]
    fn maps_status_and_scales_timestamps_to_millis() {
        let pending = AskedQuestion::from(row("user", Some("u"), "pending"));
        assert_eq!(pending.status, AskedQuestionStatus::Pending);
        assert_eq!(pending.callback_id, "cb1");
        assert_eq!(pending.fork_id, "fork1");
        assert_eq!(pending.asked_at, 1_700_000.0, "created_at seconds × 1000");

        let done = AskedQuestion::from(row("agent", Some("a"), "fulfilled"));
        match done.status {
            AskedQuestionStatus::Resolved { response, at, .. } => {
                assert_eq!(response, "answer");
                assert_eq!(at, 1_900_000.0, "resolved_at seconds × 1000");
            }
            _ => panic!("expected Resolved"),
        }

        let failed = AskedQuestion::from(row("agent", Some("a"), "failed"));
        assert!(matches!(
            failed.status,
            AskedQuestionStatus::Failed { reason, .. } if reason == "responder_terminated"
        ));
    }

    #[test]
    fn resolved_at_falls_back_to_created_at_when_absent() {
        let mut r = row("agent", Some("a"), "fulfilled");
        r.resolved_at = None;
        match AskedQuestion::from(r).status {
            AskedQuestionStatus::Resolved { at, .. } => assert_eq!(at, 1_700_000.0),
            _ => panic!("expected Resolved"),
        }
    }
}
