//! `create_remote_mcp_integration` agent tool — connects a remote MCP server
//! over Streamable HTTP. OAuth servers park in `needs_authorization` until
//! the user clicks Authorize; bearer servers collect their token via ask_user.
//! Tokens never pass through the agent.

use super::create_mcp_integration::{
    check_mcp_name_free, clash_note, clashing_tool_names, mcp_name,
};
use super::integration_auth::{create_attached_integration, request_integration_credential};
use super::{ToolContext, ToolResult};
use crate::api::integrations::{CredentialStatus, McpServerKind, McpStatus};
use crate::db;
use crate::events::IntegrationActor;
use crate::mcp::remote::{self, net, RemoteAuthMode, RemoteSpec, BEARER_ENV};
use crate::mcp::McpError;
use genai::chat::Tool;
use serde_json::{json, Value};

pub fn tool() -> Tool {
    Tool::new("create_remote_mcp_integration")
        .with_description(
            "Connect a remote MCP server by Streamable HTTP URL; tools appear as \
             `mcp_<name>_<tool>`. `oauth` (default) may return `needs_authorization`: \
             the user clicks Authorize in Saturn, which runs OAuth. Never ask for or \
             handle tokens or codes. `bearer` asks the user for a static token.",
        )
        .with_schema(json!({
            "type": "object",
            "properties": {
                "name": {"type": "string", "description": "Unique short name (alphanumeric, -, _)."},
                "url": {"type": "string", "description": "https endpoint (http only for localhost)."},
                "auth": {"type": "string", "enum": ["oauth", "bearer"]},
                "token_prompt": {"type": "string", "description": "bearer: where to get the token."}
            },
            "required": ["name", "url"],
            "additionalProperties": false
        }))
}

fn validate_url(raw: &str) -> Result<url::Url, String> {
    let parsed = url::Url::parse(raw).map_err(|e| format!("invalid url: {e}"))?;
    net::check_url(raw, net::Reach::for_server(&parsed))
}

pub async fn exec(ctx: &ToolContext<'_>, args: &Value) -> ToolResult {
    let name = match mcp_name(args) {
        Ok(n) => n,
        Err(msg) => return ToolResult::Error(msg),
    };
    let raw_url = match args.get("url").and_then(|v| v.as_str()) {
        Some(u) if !u.trim().is_empty() => u.trim(),
        _ => return ToolResult::Error("Missing or empty 'url'".into()),
    };
    let url = match validate_url(raw_url) {
        Ok(u) => u.to_string(),
        Err(msg) => return ToolResult::Error(format!("url rejected: {msg}")),
    };
    let bearer = match args.get("auth").and_then(|v| v.as_str()).unwrap_or("oauth") {
        "oauth" => false,
        "bearer" => true,
        other => {
            return ToolResult::Error(format!("auth must be 'oauth' or 'bearer', got '{other}'"))
        }
    };
    if let Err(msg) = check_mcp_name_free(ctx, name).await {
        return ToolResult::Error(msg);
    }

    let config = json!({
        "kind": "mcp",
        "server_target": url,
        "server_kind": McpServerKind::Http,
        "available_tools": [],
        "status": if bearer { McpStatus::PendingCredentials } else { McpStatus::Connecting },
        "credential_status": if bearer { CredentialStatus::Missing } else { CredentialStatus::NotApplicable },
        "auth": if bearer { "bearer" } else { "oauth" },
        "env_var_names": if bearer { vec![BEARER_ENV] } else { vec![] },
    });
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

    if bearer {
        let agent_title = match db::get_agent(ctx.pool, ctx.agent_id).await {
            Ok(Some(a)) => a.title,
            _ => ctx.agent_id.to_string(),
        };
        let hint = args
            .get("token_prompt")
            .and_then(|v| v.as_str())
            .unwrap_or("the server's API token");
        let question = format!(
            "Agent '{agent_title}' wants to connect remote MCP server '{name}' at {url}. \
             Provide its bearer token `{BEARER_ENV}`: {hint}"
        );
        return match request_integration_credential(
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
            Ok(callback_id) => ToolResult::Success(json!({
                "status": McpStatus::PendingCredentials,
                "integration_id": integration.id,
                "pending_credentials": [{"callback_id": callback_id}],
                "note": format!(
                    "Remote MCP integration '{name}' created; the user was asked for its \
                     token securely. End your turn — Saturn connects once they answer and \
                     the `mcp_{name}_` tools appear next turn."
                ),
            })),
            Err(e) => ToolResult::Error(format!("Failed to request the token: {e}")),
        };
    }

    let spec = RemoteSpec {
        integration_id: integration.id.clone(),
        url,
        auth: RemoteAuthMode::OAuth,
        credential_key: ctx.credential_key.clone(),
    };
    match ctx.mcp.register_remote(spec).await {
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
        Err(McpError::NeedsAuthorization(_)) => ToolResult::Success(json!({
            "status": McpStatus::NeedsAuthorization,
            "integration_id": integration.id,
            "note": remote::needs_authorization_message(name),
        })),
        Err(e) => ToolResult::Error(format!(
            "Remote MCP integration '{name}' was created but did not connect yet: {e}. \
             Saturn keeps retrying in the background; its tools appear once it connects."
        )),
    }
}
