use serde::Deserialize;
use serde_json::json;
use std::collections::HashMap;
use web_sys::RequestCache;

use super::{delete, get, post, put, ApiError, Stage};
use crate::models::{HttpAuthKind, Integration, IntegrationEmbed, IntegrationSummary};

/// `GET /agents/{id}/integrations` — list summaries connected to this agent.
pub async fn fetch_integrations(agent_id: &str) -> Result<Vec<IntegrationSummary>, String> {
    get(format!("agents/{agent_id}/integrations"))
        .json("fetch_integrations")
        .await
}

pub async fn fetch_integration_embeds(agent_id: &str) -> Result<Vec<IntegrationEmbed>, String> {
    get(format!("agents/{agent_id}/integration-embeds"))
        .map(|req| req.cache(RequestCache::NoStore))
        .json("fetch_integration_embeds")
        .await
}

/// `GET /agents/{id}/integrations/{int_id}`: full detail w/ kind config, for Edit modal.
pub async fn fetch_integration_detail(agent_id: &str, int_id: &str) -> Result<Integration, String> {
    get(format!("agents/{agent_id}/integrations/{int_id}"))
        .json("fetch_integration_detail")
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
    let mut body = json!({
        "kind": "http",
        "name": name,
        "url": url,
        "method": method,
        "headers": headers,
        "body_schema": body_schema,
        "auth_kind": auth_kind,
        "tool_name": tool_name,
        "tool_description": tool_description,
    });
    if let Some(tok) = credential_token.filter(|tok| !tok.is_empty()) {
        body["credential_token"] = json!(tok);
    }
    post(format!("agents/{agent_id}/integrations"))
        .body(body)
        .verbose()
        .json("create_http_integration")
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
    let mut body = json!({});
    if let Some(n) = name {
        body["name"] = json!(n);
    }
    if let Some(patch) = config_patch {
        body["config_patch"] = patch.clone();
    }
    put(format!("agents/{agent_id}/integrations/{int_id}"))
        .body(body)
        .verbose()
        .json("update_integration")
        .await
}

/// `DELETE /agents/{id}/integrations/{int_id}` — works for all kinds.
pub async fn delete_integration(agent_id: &str, int_id: &str) -> Result<(), String> {
    delete(format!("agents/{agent_id}/integrations/{int_id}"))
        .unit("delete_integration")
        .await
}

/// HTTP `/test` response. `ok` is `true` iff Saturn got a 2xx/3xx back.
#[derive(Debug, Deserialize)]
pub struct IntegrationTestResponse {
    pub ok: bool,
    pub status: Option<u16>,
    pub error: Option<String>,
}

/// `POST /agents/{id}/integrations/{int_id}/test`: HTTP only; non-2xx/3xx Ok(ok=false).
pub async fn test_http_integration(
    agent_id: &str,
    int_id: &str,
    payload: Option<&serde_json::Value>,
) -> Result<IntegrationTestResponse, String> {
    let body = match payload {
        Some(p) => json!({ "payload": p }),
        None => json!({}),
    };
    post(format!("agents/{agent_id}/integrations/{int_id}/test"))
        .body(body)
        .verbose()
        .json("test_http_integration")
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
    get("integrations").json("integration_inventory").await
}

#[cfg(feature = "ui-production")]
pub async fn attach_agent_integration(agent: &str, id: &str) -> Result<(), String> {
    post(format!("agents/{agent}/integrations/{id}/attach"))
        .unit("attach_integration")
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
    delete(format!("agents/{agent}/integrations/{id}/attachment"))
        .json("detach_integration")
        .await
}

#[cfg(feature = "ui-production")]
pub async fn delete_integration_definition(id: &str) -> Result<(), String> {
    delete(format!("integrations/{id}"))
        .unit("delete_integration_definition")
        .await
}

#[cfg(feature = "ui-production")]
pub async fn create_http_definition(
    agent: &str,
    body: &serde_json::Value,
) -> Result<HttpDefinition, String> {
    post(format!("agents/{agent}/integrations"))
        .body(body.clone())
        .json("create_http_definition")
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
    get(format!("agents/{agent}/integrations/{id}"))
        .json("http_definition")
        .await
}

#[cfg(feature = "ui-production")]
pub async fn save_http_definition(
    agent: &str,
    id: &str,
    name: &str,
    patch: &serde_json::Value,
) -> Result<HttpDefinition, String> {
    put(format!("agents/{agent}/integrations/{id}"))
        .body(json!({"name":name, "config_patch":patch}))
        .json("save_http_definition")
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
    get(format!("integrations/{id}"))
        .json("safe_integration_detail")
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
    let mut call = post(format!("integrations/{id}/mcp/authorize"));
    if saturn_app_client::desktop_platform().0 {
        call = call.map(|req| req.query([("desktop", "true")]));
    }
    if let Some(agent) = agent_id {
        call = call.map(|req| req.query([("agent_id", agent)]));
    }
    let submitting = submission.is_some();
    if let Some(body) = submission {
        call = call.body(body);
    }
    let result = call.json::<_, ApiError>("authorize_mcp").await;
    result.map_err(|e| authorization_failure(e.stage, submitting).into())
}

// Never echo a response body from a credential submission.
fn authorization_failure(stage: Stage, submitting: bool) -> &'static str {
    match stage {
        Stage::Build => "Check client details.",
        Stage::Send => "Could not reach Saturn. Check your connection and retry.",
        Stage::Decode => "Unexpected OAuth response. Reload Saturn and retry.",
        Stage::Status(401 | 403) => "Reopen Saturn from the launcher and sign in again.",
        Stage::Status(404 | 409) => {
            "Integration or callback unavailable. Refresh Integrations and retry."
        }
        Stage::Status(501) => "Remote MCP OAuth requires self-hosted Saturn.",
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
    let result = post(format!("agents/{agent}/integrations/{id}/slack-pair"))
        .map(|req| req.cache(RequestCache::NoStore))
        .accept(200..=200)
        .json::<_, ApiError>("slack_pair")
        .await;
    result.map_err(|e| pairing_failure(e.status(), &e.code()))
}

fn pairing_failure(status: Option<u16>, code: &str) -> &'static str {
    match (status, code) {
        (Some(403), _) => "Only the owner of both Slack tokens can generate a code.",
        (Some(409), "slack_already_paired") => "Slack is already paired.",
        (Some(409), "slack_not_ready") => {
            "Enable Slack and complete both token prompts. Reinstall legacy watchers."
        }
        _ => "Could not generate a code. Try again.",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auth_kinds_serialize_to_their_wire_names() {
        for (kind, wire) in [
            (HttpAuthKind::None, "none"),
            (HttpAuthKind::Bearer, "bearer"),
            (HttpAuthKind::Bot, "bot"),
            (HttpAuthKind::ApiKey, "api_key"),
            (HttpAuthKind::Basic, "basic"),
            (HttpAuthKind::UrlInline, "url_inline"),
        ] {
            assert_eq!(json!({ "auth_kind": kind })["auth_kind"], wire);
        }
    }

    #[test]
    fn mcp_authorization_failures_never_depend_on_the_response_body() {
        let reopen = "Reopen setup. Check the registered redirect URI, client details and scopes.";
        let prepare = "Could not prepare sign-in. Check the MCP server URL and OAuth support.";
        let unavailable = "Integration or callback unavailable. Refresh Integrations and retry.";
        for (stage, submitting, expected) in [
            (Stage::Build, true, "Check client details."),
            (
                Stage::Send,
                false,
                "Could not reach Saturn. Check your connection and retry.",
            ),
            (
                Stage::Decode,
                true,
                "Unexpected OAuth response. Reload Saturn and retry.",
            ),
            (
                Stage::Status(401),
                true,
                "Reopen Saturn from the launcher and sign in again.",
            ),
            (
                Stage::Status(403),
                false,
                "Reopen Saturn from the launcher and sign in again.",
            ),
            (Stage::Status(404), true, unavailable),
            (Stage::Status(409), false, unavailable),
            (
                Stage::Status(501),
                true,
                "Remote MCP OAuth requires self-hosted Saturn.",
            ),
            (Stage::Status(400), true, reopen),
            (Stage::Status(500), false, prepare),
        ] {
            assert_eq!(authorization_failure(stage, submitting), expected);
        }
    }

    #[test]
    fn slack_pairing_failures_follow_status_and_wire_code() {
        let retry = "Could not generate a code. Try again.";
        for (status, code, expected) in [
            (
                Some(403),
                "",
                "Only the owner of both Slack tokens can generate a code.",
            ),
            (
                Some(409),
                "slack_already_paired",
                "Slack is already paired.",
            ),
            (
                Some(409),
                "slack_not_ready",
                "Enable Slack and complete both token prompts. Reinstall legacy watchers.",
            ),
            (Some(409), "other", retry),
            (Some(500), "slack_already_paired", retry),
            (None, "", retry),
        ] {
            assert_eq!(pairing_failure(status, code), expected);
        }
    }
}
