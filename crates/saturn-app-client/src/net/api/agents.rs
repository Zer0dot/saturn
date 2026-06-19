use serde::Deserialize;

use super::{api_call, api_call_unit, get, post, put, BASE_URL};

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

/// Fork an ephemeral ask into a brand-new persistent agent that inherits the
/// ask's full conversation (source history up to the ask + the question and
/// answer). `fork_id` is the ask's `fork_id`. `title` omitted → Saturn
/// auto-derives `"<source> (continued)"`. Returns the new agent. Verbose so a
/// 429 `agent_cap_reached` / 409 `name_collision` reaches the caller inline.
pub async fn continue_conversation(
    fork_id: &str,
    title: Option<&str>,
) -> Result<AgentResponse, String> {
    let mut body = serde_json::json!({});
    if let Some(t) = title {
        body["title"] = serde_json::json!(t);
    }
    api_call(
        post(&format!("{BASE_URL}/agents/{fork_id}/continue")),
        Some(&body),
        "continue_conversation",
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

/// A terminated agent as listed by `GET /agents?status=terminated`. Only the
/// fields the restore UI needs — the full `Agent` shape carries far more.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct TerminatedAgent {
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub role: Option<String>,
    /// Set on ephemeral forks. The panel filters these out — forks are not
    /// restorable (the restore endpoint also rejects them with `not_revivable`).
    #[serde(default)]
    pub ephemeral_parent_id: Option<String>,
}

/// List every terminated agent (persistent + ephemeral) so the agents panel can
/// surface restorable ones. The restore endpoint itself rejects ephemeral
/// forks, but the list is filtered client-side to persistent agents before
/// rendering restore affordances.
pub async fn fetch_terminated_agents() -> Result<Vec<TerminatedAgent>, String> {
    api_call(
        get(&format!("{BASE_URL}/agents?status=terminated")),
        None,
        "fetch_terminated_agents",
        false,
    )
    .await
}

/// Bring a terminated persistent agent back to idle. Verbose so a 409
/// `name_collision` (a live agent reclaimed the name) reaches the caller for an
/// inline message, matching `create_agent`/`update_agent`.
pub async fn restore_agent(agent_id: &str) -> Result<(), String> {
    api_call_unit(
        post(&format!("{BASE_URL}/agents/{agent_id}/restore")),
        None,
        "restore_agent",
        true,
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
