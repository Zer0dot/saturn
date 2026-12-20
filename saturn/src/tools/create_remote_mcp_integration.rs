//! `create_remote_mcp_integration` agent tool — connects a remote MCP server
//! over Streamable HTTP. OAuth servers park in `needs_authorization` until
//! the user clicks Authorize; bearer tokens and `{credential:NAME}` URL
//! secrets are collected via ask_user. Secrets never pass through the agent.

mod guide;
pub(crate) use guide::validated_guide;

use super::create_mcp_integration::{
    check_mcp_name_free, clash_note, clashing_tool_names, mcp_name,
};
use super::integration_auth::{create_attached_integration, request_integration_credential};
use super::{ToolContext, ToolResult};
use crate::api::integrations::{CredentialStatus, McpServerKind, McpStatus};
use crate::db;
use crate::events::{self, IntegrationActor, SystemEvent};
use crate::mcp::remote::{self, net, url_secret, BEARER_ENV};
use crate::mcp::McpError;
use genai::chat::Tool;
use serde_json::{json, Value};
use std::collections::HashMap;

pub fn tool() -> Tool {
    Tool::new("create_remote_mcp_integration")
        .with_description(
            "Streamable HTTP MCP → `mcp_<name>_<tool>`. OAuth (default): user clicks Authorize \
             for `needs_authorization`. Supply verified public oauth_guide; repeat name/URL to \
             update pending setup. Saturn prompts users for credentials. Never request or \
             handle secrets or codes.",
        )
        .with_schema(json!({
            "type": "object",
            "properties": {
                "name": {"type": "string", "description": "Unique short name (alphanumeric, -, _)."},
                "url": {"type": "string", "description": "https endpoint (http only for localhost); may hold `{credential:NAME}` in path/query."},
                "auth": {"type": "string", "enum": ["oauth", "bearer"]},
                "oauth_guide": {
                    "type": "object", "additionalProperties": false,
                    "properties": {
                        "steps": {"type": "array", "maxItems": 12, "items": {"type": "string", "maxLength": 512}, "description": "Plain text setup steps, no URLs or secrets (512 bytes each)."},
                        "client_url": {"type": "string", "maxLength": 2048, "description": "Public HTTPS client registration page, only public setup options (apis, clientType, isAgent), no fragment."},
                        "recommended_scopes": {"type": "array", "maxItems": 32, "items": {"type": "string", "maxLength": 256}, "description": "Suggested scope names only. Does not grant or request access."}
                    }
                },
                "token_prompt": {"type": "string", "description": "bearer: where to get the token."},
                "credential_prompts": {"type": "object", "additionalProperties": {"type": "string"}, "description": "NAME → where the user gets each URL credential."}
            },
            "required": ["name", "url"],
            "additionalProperties": false
        }))
}

/// The stored URL and its placeholder names; policy is checked on a
/// stand-in substitution so a placeholder can't hide a bad host or scheme.
fn validate_url(raw: &str) -> Result<(String, Vec<String>), String> {
    let template = url_secret::normalize(raw)?;
    let names = url_secret::names(&template)?;
    let stand_in: HashMap<String, String> =
        names.iter().map(|n| (n.clone(), "x".to_string())).collect();
    let probe = url_secret::substitute(&template, &stand_in)?;
    let parsed = url::Url::parse(&probe).map_err(|e| format!("invalid url: {e}"))?;
    let checked = net::check_url(&probe, net::Reach::for_server(&parsed))?;
    if names.is_empty() {
        return Ok((checked.to_string(), names));
    }
    Ok((template, names))
}

pub async fn exec(
    ctx: &ToolContext<'_>,
    args: &Value,
    activity: Option<&mut super::ToolActivity>,
) -> ToolResult {
    create(ctx, args, activity, None).await
}

pub(super) async fn create(
    ctx: &ToolContext<'_>,
    args: &Value,
    activity: Option<&mut super::ToolActivity>,
    catalog_slug: Option<&str>,
) -> ToolResult {
    let name = match mcp_name(args) {
        Ok(n) => n,
        Err(msg) => return ToolResult::Error(msg),
    };
    let raw_url = match args.get("url").and_then(|v| v.as_str()) {
        Some(u) if !u.trim().is_empty() => u.trim(),
        _ => return ToolResult::Error("Missing or empty 'url'".into()),
    };
    let (url, url_names) = match validate_url(raw_url) {
        Ok(v) => v,
        Err(msg) => return ToolResult::Error(format!("url rejected: {msg}")),
    };
    let bearer = match args.get("auth").and_then(|v| v.as_str()).unwrap_or("oauth") {
        "oauth" => false,
        "bearer" => true,
        other => {
            return ToolResult::Error(format!("auth must be 'oauth' or 'bearer', got '{other}'"))
        }
    };
    let guide = match args.get("oauth_guide") {
        None => None,
        Some(_) if bearer => return ToolResult::Error("oauth_guide requires OAuth".into()),
        Some(value) if catalog_slug.is_some() => match validated_guide(value) {
            Ok(guide) => Some(guide),
            Err(msg) => return ToolResult::Error(msg),
        },
        Some(value) => {
            let guide = match validated_guide(value) {
                Ok(g) => g,
                Err(msg) => return ToolResult::Error(msg),
            };
            match db::update_pending_mcp_guide(ctx.pool, ctx.agent_id, name, &url, &guide).await {
                Ok(Some(id)) => {
                    events::emit(
                        ctx.events,
                        SystemEvent::IntegrationUpdated {
                            id: id.clone(),
                            agent_id: ctx.agent_id.to_string(),
                            kind: "mcp".into(),
                            fields_changed: vec!["oauth_guide".into()],
                            by: IntegrationActor::Agent(ctx.agent_id.to_string()),
                        },
                    );
                    return needs_authorization(name, id, activity);
                }
                Ok(None) => Some(guide),
                Err(e) => return ToolResult::Error(format!("Failed to update OAuth guide: {e}")),
            }
        }
    };
    if let Err(msg) = check_mcp_name_free(ctx, name).await {
        return ToolResult::Error(msg);
    }

    let mut secrets: Vec<String> = Vec::new();
    if bearer {
        secrets.push(BEARER_ENV.to_string());
    }
    secrets.extend(url_names.iter().cloned());
    let pending = !secrets.is_empty();
    let mut config = json!({
        "kind": "mcp",
        "server_target": url,
        "server_kind": McpServerKind::Http,
        "available_tools": [],
        "status": if pending { McpStatus::PendingCredentials } else { McpStatus::Connecting },
        "credential_status": if pending { CredentialStatus::Missing } else { CredentialStatus::NotApplicable },
        "auth": if bearer { "bearer" } else { "oauth" },
        "env_var_names": secrets,
    });
    if let Some(slug) = catalog_slug {
        config["common_install"] = json!({"slug":slug,"prefix":name});
    }
    if let Some(guide) = guide {
        config["oauth_guide"] = guide;
    }
    let integration = match create_attached_integration(
        ctx.pool,
        ctx.events,
        db::NewAttachedIntegration::by_agent("mcp", name, &config.to_string(), ctx.agent_id),
        IntegrationActor::Agent(ctx.agent_id.to_string()),
    )
    .await
    {
        Ok(i) => i,
        Err(e) => return ToolResult::Error(format!("Failed to create integration row: {e}")),
    };

    if pending {
        let agent_title = match db::get_agent(ctx.pool, ctx.agent_id).await {
            Ok(Some(a)) => a.title,
            _ => ctx.agent_id.to_string(),
        };
        let mut callbacks = Vec::with_capacity(secrets.len());
        for secret in &secrets {
            let question = if secret == BEARER_ENV {
                let hint = args
                    .get("token_prompt")
                    .and_then(|v| v.as_str())
                    .unwrap_or("the server's API token");
                format!(
                    "Provide bearer token `{BEARER_ENV}` for remote MCP server '{name}' \
                     (agent '{agent_title}', {url}): {hint}"
                )
            } else {
                let hint = args
                    .get("credential_prompts")
                    .and_then(|p| p.get(secret))
                    .and_then(|v| v.as_str())
                    .unwrap_or("the secret part of the server URL");
                format!(
                    "Provide `{secret}` for remote MCP server '{name}' (agent \
                     '{agent_title}'); Saturn inserts it into {url} and never shows it to \
                     the agent: {hint}"
                )
            };
            match request_integration_credential(
                ctx.pool,
                ctx.events,
                ctx.agent_id,
                &agent_title,
                &integration.id,
                db::CredentialPurpose::Mcp,
                question,
            )
            .await
            {
                Ok(callback_id) => {
                    callbacks.push(json!({"callback_id": callback_id, "name": secret}))
                }
                Err(e) => return ToolResult::Error(format!("Failed to request '{secret}': {e}")),
            }
        }
        return ToolResult::Success(json!({
            "status": McpStatus::PendingCredentials,
            "integration_id": integration.id,
            "pending_credentials": callbacks,
            "note": format!(
                "Remote MCP integration '{name}' created; the user was asked for its \
                 secrets securely. End your turn — Saturn connects once they answer and \
                 the `mcp_{name}_` tools appear next turn."
            ),
        }));
    }

    let spec = match remote::spec_from_row(ctx.pool, ctx.credential_key, &integration).await {
        Ok(spec) => spec,
        Err(e) => return ToolResult::Error(format!("Failed to prepare remote server: {e}")),
    };
    let result = if activity.is_some() {
        ctx.mcp.register_remote_for_tool(spec).await
    } else {
        ctx.mcp.register_remote(spec).await
    };
    match result {
        Ok(tools) => {
            let rows = crate::db::get_integrations_for_agent(ctx.pool, ctx.agent_id)
                .await
                .unwrap_or_default();
            let clashes = clashing_tool_names(ctx.mcp, &rows, &integration).await;
            let names: Vec<String> = tools
                .iter()
                .map(|t| format!("mcp_{}_{}", name, t.name))
                .filter(|n| !clashes.contains(n))
                .collect();
            ToolResult::Success(json!({
                "status": McpStatus::Connected,
                "integration_id": integration.id,
                "tool_names": names,
                "note": format!(
                    "Remote MCP integration '{name}' connected; its tools are callable now.{}",
                    clash_note(&clashes)
                ),
            }))
        }
        Err(McpError::NeedsAuthorization(_)) => needs_authorization(name, integration.id, activity),
        Err(e) => ToolResult::Error(format!(
            "Remote MCP integration '{name}' was created but did not connect yet: {e}. \
             Saturn keeps retrying in the background; its tools appear once it connects."
        )),
    }
}

fn needs_authorization(
    name: &str,
    id: String,
    activity: Option<&mut super::ToolActivity>,
) -> ToolResult {
    let note = if let Some(activity) = activity {
        activity.awaiting_authorization.push(id.clone());
        format!("{name} needs the user to authorize it in chat. End your turn; Saturn will let you know when it connects.")
    } else {
        remote::needs_authorization_message(name)
    };
    ToolResult::Success(json!({
        "status": McpStatus::NeedsAuthorization,
        "integration_id": id,
        "note": note,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_validation_keeps_placeholders_and_rejects_them_in_the_host() {
        let (url, names) =
            validate_url("https://bubbles.example.com/mcp/{credential:BUBBLES}").unwrap();
        assert_eq!(url, "https://bubbles.example.com/mcp/{credential:BUBBLES}");
        assert_eq!(names, ["BUBBLES"]);
        assert!(validate_url("https://{credential:B}.example.com/mcp").is_err());
        assert!(validate_url("http://example.com/mcp/{credential:B}").is_err());
        assert!(validate_url("https://10.0.0.1/mcp/{credential:B}").is_err());
    }
}
