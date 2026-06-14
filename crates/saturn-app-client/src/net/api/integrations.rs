use serde::Deserialize;
use std::collections::HashMap;

use super::{api_call, api_call_unit, delete, get, post, put, BASE_URL};
use crate::models::{HttpAuthKind, Integration, IntegrationSummary};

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
