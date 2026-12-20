use serde::Deserialize;
use std::collections::HashMap;

use super::{api_call, api_call_unit, delete, get, post, put, BASE_URL};
use crate::models::{HttpAuthKind, Integration, IntegrationEmbed, IntegrationSummary};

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

pub async fn fetch_integration_embeds(agent_id: &str) -> Result<Vec<IntegrationEmbed>, String> {
    api_call(
        get(&format!("{BASE_URL}/agents/{agent_id}/integration-embeds"))
            .cache(web_sys::RequestCache::NoStore),
        None,
        "fetch_integration_embeds",
        false,
    )
    .await
}

/// `GET /agents/{id}/integrations/{int_id}`: full detail w/ kind config, for Edit modal.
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

/// `POST /agents/{id}/integrations`: creates an HTTP integration (only kind
/// Saturn accepts; others 501). credential_token write-only — response has
/// credential_status instead.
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
        HttpAuthKind::Bot => "bot",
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

/// `PUT /agents/{id}/integrations/{int_id}`: partial update `{name?, config_patch?}`;
/// kind/credential fixed, config_patch merges recursively into existing config.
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
    #[serde(default)]
    pub error: Option<String>,
}

/// `POST /agents/{id}/integrations/{int_id}/test`: HTTP only; non-2xx/3xx Ok(ok=false).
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

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct IntegrationInventoryEntry {
    pub id: String,
    pub kind: String,
    pub name: String,
    pub scope: String,
    pub created_by_kind: String,
    pub created_by_id: String,
    pub created_at: i64,
    pub agents: Vec<String>,
    pub status: String,
    pub diagnostics: Vec<(String, String)>,
    pub editable: bool,
    pub attach_supported: bool,
    pub artifact_owner_id: Option<String>,
}

pub async fn fetch_integration_inventory() -> Result<Vec<IntegrationInventoryEntry>, String> {
    api_call(
        get(&format!("{BASE_URL}/integrations")),
        None,
        "integration_inventory",
        false,
    )
    .await
}

#[cfg(feature = "ui-production")]
pub async fn attach_agent_integration(agent: &str, id: &str) -> Result<(), String> {
    api_call_unit(
        post(&format!(
            "{BASE_URL}/agents/{agent}/integrations/{id}/attach"
        )),
        None,
        "attach_integration",
        false,
    )
    .await
}

#[cfg(feature = "ui-production")]
#[derive(Deserialize)]
pub struct IntegrationDetachOutcome {
    pub status: String,
}

#[cfg(feature = "ui-production")]
pub async fn detach_agent_integration(
    agent: &str,
    id: &str,
) -> Result<IntegrationDetachOutcome, String> {
    api_call(
        delete(&format!(
            "{BASE_URL}/agents/{agent}/integrations/{id}/attachment"
        )),
        None,
        "detach_integration",
        false,
    )
    .await
}

#[cfg(feature = "ui-production")]
pub async fn delete_integration_definition(id: &str) -> Result<(), String> {
    api_call_unit(
        delete(&format!("{BASE_URL}/integrations/{id}")),
        None,
        "delete_integration_definition",
        false,
    )
    .await
}

#[cfg(feature = "ui-production")]
pub async fn create_http_definition(
    agent: &str,
    body: &serde_json::Value,
) -> Result<HttpDefinition, String> {
    api_call(
        post(&format!("{BASE_URL}/agents/{agent}/integrations")),
        Some(body),
        "create_http_definition",
        false,
    )
    .await
}

#[cfg(feature = "ui-production")]
#[derive(Clone, Debug, Deserialize)]
pub struct HttpDefinition {
    pub id: String,
    pub name: String,
    pub config: serde_json::Value,
}

#[cfg(feature = "ui-production")]
pub async fn fetch_http_definition(agent: &str, id: &str) -> Result<HttpDefinition, String> {
    api_call(
        get(&format!("{BASE_URL}/agents/{agent}/integrations/{id}")),
        None,
        "http_definition",
        false,
    )
    .await
}

#[cfg(feature = "ui-production")]
pub async fn save_http_definition(
    agent: &str,
    id: &str,
    name: &str,
    patch: &serde_json::Value,
) -> Result<HttpDefinition, String> {
    api_call(
        put(&format!("{BASE_URL}/agents/{agent}/integrations/{id}")),
        Some(&serde_json::json!({"name":name, "config_patch":patch})),
        "save_http_definition",
        false,
    )
    .await
}

#[cfg(feature = "ui-production")]
#[derive(Clone, Debug, Deserialize)]
pub struct SafeIntegrationDetail {
    pub id: String,
    pub kind: String,
    pub status: String,
    pub fields: Vec<(String, serde_json::Value)>,
    pub content_withheld: bool,
}

#[cfg(feature = "ui-production")]
pub async fn fetch_safe_integration_detail(id: &str) -> Result<SafeIntegrationDetail, String> {
    api_call(
        get(&format!("{BASE_URL}/integrations/{id}")),
        None,
        "safe_integration_detail",
        false,
    )
    .await
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct McpGuide {
    pub steps: Vec<String>,
    pub client_url: Option<String>,
    pub recommended_scopes: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct McpSetup {
    pub server: String,
    pub issuer: String,
    pub authorization_endpoint: String,
    pub token_endpoint: String,
    pub redirect_uri: String,
    pub scopes: Vec<String>,
    pub client_saved: bool,
    pub secret_required: bool,
    pub secret_supported: bool,
    pub guide: Option<McpGuide>,
}

#[derive(Deserialize)]
#[serde(untagged)]
pub enum McpAuthorization {
    Setup {
        setup: Box<McpSetup>,
    },
    Ready {
        authorization_url: String,
        #[serde(default)]
        authorization_server: String,
        #[serde(default)]
        server: String,
    },
}

/// `POST /integrations/{id}/mcp/authorize`: prepares the provider consent
/// link. Desktop must set the nonce in the system browser, not WebKit.
pub async fn authorize_mcp_integration(
    id: &str,
    agent_id: Option<&str>,
    submission: Option<serde_json::Value>,
) -> Result<McpAuthorization, String> {
    let endpoint = format!("{BASE_URL}/integrations/{id}/mcp/authorize");
    let mut request = post(&endpoint);
    if saturn_app_client::desktop_platform().0 {
        request = request.query([("desktop", "true")]);
    }
    if let Some(agent) = agent_id {
        request = request.query([("agent_id", agent)]);
    }
    let submitting = submission.is_some();
    let response = match submission {
        Some(body) => {
            request
                .json(&body)
                .map_err(|_| "Check client details.")?
                .send()
                .await
        }
        None => request.send().await,
    }
    .map_err(|_| "Could not reach Saturn. Check your connection and retry.")?;
    if !response.ok() {
        return Err(authorization_failure(response.status(), submitting).into());
    }
    response
        .json()
        .await
        .map_err(|_| "Unexpected OAuth response. Reload Saturn and retry.".into())
}

// Never echo a response body from a credential submission.
fn authorization_failure(status: u16, submitting: bool) -> &'static str {
    match status {
        401 | 403 => "Reopen Saturn from the launcher and sign in again.",
        404 | 409 => "Integration or callback unavailable. Refresh Integrations and retry.",
        501 => "Remote MCP OAuth requires self-hosted Saturn.",
        _ if submitting => {
            "Reopen setup. Check the registered redirect URI, client details and scopes."
        }
        _ => "Could not prepare sign-in. Check the MCP server URL and OAuth support.",
    }
}

#[derive(Deserialize)]
pub struct SlackPairingCode {
    pub code: String,
    pub expires: i64,
}

pub async fn generate_slack_code(agent: &str, id: &str) -> Result<SlackPairingCode, &'static str> {
    const FAILED: &str = "Could not generate a code. Try again.";
    let response = post(&format!(
        "{BASE_URL}/agents/{agent}/integrations/{id}/slack-pair"
    ))
    .cache(web_sys::RequestCache::NoStore)
    .send()
    .await
    .map_err(|_| FAILED)?;
    match response.status() {
        200 => response.json().await.map_err(|_| FAILED),
        403 => Err("Only the owner of both Slack tokens can generate a code."),
        409 => {
            let body = response
                .json::<serde_json::Value>()
                .await
                .map_err(|_| FAILED)?;
            Err(match body["code"].as_str() {
                Some("slack_already_paired") => "Slack is already paired.",
                Some("slack_not_ready") => {
                    "Enable Slack and complete both token prompts. Reinstall legacy watchers."
                }
                _ => FAILED,
            })
        }
        _ => Err(FAILED),
    }
}
