use gloo_net::http::Request;
use serde::Deserialize;

use crate::models::{AgentNode, AgentStatus, GraphEdgeData, HistoryEntry, InboxMessage, WorkstreamData};

pub const BASE_URL: &str = "http://localhost:3000/api/v1";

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
        // Random-ish initial positions based on ID hash
        let hash = data.id.bytes().fold(0u32, |a, b| a.wrapping_mul(31).wrapping_add(b as u32));
        let angle = (hash % 360) as f64 * std::f64::consts::PI / 180.0;
        let radius = 100.0 + (hash % 200) as f64;

        AgentNode {
            id: data.id,
            title: data.title,
            role: data.role,
            status,
            workstream: data.workstream,
            parent_id: data.parent_id,
            prompt_addendum: None,
            model: None,
            x: angle.cos() * radius,
            y: angle.sin() * radius,
            vx: 0.0,
            vy: 0.0,
            mass: 1.0,
            pinned: false,
            inbox_count: 0,
            compacting: false,
            interrupted: false,
        }
    }
}

/// Fetch a single agent's full details (includes system_prompt).
pub async fn fetch_agent(id: &str) -> Result<AgentResponse, String> {
    let resp = Request::get(&format!("{BASE_URL}/agents/{id}"))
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
    let resp = Request::get(&format!("{BASE_URL}/graph"))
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
    let resp = Request::get(&format!("{BASE_URL}/workstreams"))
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
    let resp = Request::get(&format!("{BASE_URL}/agents/{agent_id}/history?limit={limit}&offset={offset}"))
        .send()
        .await
        .map_err(|e| format!("fetch_history request failed: {e}"))?;

    if !resp.ok() {
        return Err(format!("fetch_history returned status {}", resp.status()));
    }

    resp.json::<Vec<HistoryEntry>>()
        .await
        .map_err(|e| format!("fetch_history parse failed: {e}"))
}

pub async fn fetch_inbox(agent_id: &str) -> Result<Vec<InboxMessage>, String> {
    let url = format!("{BASE_URL}/agents/{agent_id}/inbox?include_processed=true");
    web_sys::console::log_1(&format!("[fetch_inbox] GET {url}").into());

    let resp = Request::get(&url)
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
    let resp = Request::post(&format!("{BASE_URL}/agents/{agent_id}/inbox"))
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
    let resp = Request::post(&format!("{BASE_URL}/agents/{agent_id}/priority"))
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
    let resp = Request::post(&format!("{BASE_URL}/agents/{agent_id}/terminate"))
        .send()
        .await
        .map_err(|e| format!("terminate_agent request failed: {e}"))?;

    if !resp.ok() {
        return Err(format!("terminate_agent returned status {}", resp.status()));
    }
    Ok(())
}

pub async fn delete_message(agent_id: &str, msg_id: &str) -> Result<(), String> {
    let resp = Request::delete(&format!("{BASE_URL}/agents/{agent_id}/inbox/{msg_id}"))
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
    let resp = Request::get(&format!("{BASE_URL}/settings/system-prompt"))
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

    let resp = Request::post(&format!("{BASE_URL}/files"))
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
    let resp = Request::post(&format!("{BASE_URL}/agents"))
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
    let resp = Request::put(&format!("{BASE_URL}/agents/{id}"))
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
    let resp = Request::get(&format!("{BASE_URL}/effects"))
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
    let resp = Request::get(&format!("{BASE_URL}/agents/{agent_id}/effects"))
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
    let resp = Request::post(&format!("{BASE_URL}/agents/{agent_id}/effects"))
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
    let resp = Request::delete(&format!("{BASE_URL}/agents/{agent_id}/effects/{effect_id}"))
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
    let resp = Request::post(&format!("{BASE_URL}/effects"))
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
    let resp = Request::put(&format!("{BASE_URL}/effects/{id}"))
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
    let resp = Request::delete(&format!("{BASE_URL}/effects/{id}"))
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
    let resp = Request::put(&format!("{BASE_URL}/settings/system-prompt"))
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
