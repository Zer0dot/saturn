//! `create_http_integration` agent tool.
//!
//! Registers an HTTP integration; if `auth_kind != "none"`, asks the user for
//! the credential via `ask_user` (persisted in `handle_callback_response` on
//! answer). Row is written immediately; the tool becomes callable next turn.

use super::{
    http_integration::private_artifact as artifact,
    integration_auth::{create_attached_integration, request_integration_credential},
    ToolContext, ToolResult,
};
use crate::api::integrations::{
    http_credential_status, HttpAuthKind, HttpIntegrationConfig, HttpResponseMode,
};
use crate::db;
use crate::events::IntegrationActor;
use genai::chat::Tool;
use serde_json::{json, Value};
use std::collections::HashMap;
use tracing::info;

pub fn tool() -> Tool {
    Tool::new("create_http_integration")
        .with_description(
            "Register an HTTP integration for an API you call repeatedly, instead of shell \
             pipelines; `auth_kind: \"none\"` for unauthenticated APIs. Becomes a callable tool on your next turn. \
             If `auth_kind != \"none\"`, the user is asked for the credential via ask_user; \
             tool returns `status: \"pending_credential\"`.",
        )
        .with_schema(json!({
            "type": "object",
            "properties": {
                "name": {
                    "type": "string",
                    "description": "Integration name (also the integration's title in the visualizer)"
                },
                "url": {
                    "type": "string",
                    "description": "Request URL. May contain {{placeholder}} substrings — those become tool parameters."
                },
                "method": {
                    "type": "string",
                    "enum": ["GET", "POST", "PUT", "PATCH", "DELETE"],
                    "description": "HTTP method"
                },
                "headers": {
                    "type": "object",
                    "additionalProperties": { "type": "string" },
                    "description": "Static headers to send with every call (excluding Authorization — handled by auth_kind)."
                },
                "body_schema": {
                    "type": "object",
                    "description": "JSON Schema for the request body. Used to derive the tool's parameter list."
                },
                "auth_kind": {
                    "type": "string",
                    "enum": ["none", "bearer", "bot", "api_key", "basic"],
                    "description": "Auth scheme. If not \"none\", Saturn asks the user for the credential value via ask_user."
                },
                "tool_name": {
                    "type": "string",
                    "description": "The name you'll use to call this integration as a tool (alphanumeric + - + _, ≤64 chars). Must not collide with any built-in tool or your existing integration tool names."
                },
                "response_mode": {
                    "type": "string", "enum": ["inline", "private_artifact"],
                    "description": "Default inline; private_artifact captures bounded exact bytes only in the persistent owner's private workspace and returns a metadata receipt."
                },
                "max_response_bytes": {
                    "type": "integer", "minimum": 1, "maximum": 2097152,
                    "description": "Private artifact response limit; defaults to 2 MiB. Oversize/incomplete responses fail closed, never truncate."
                },
                "tool_description": {
                    "type": "string",
                    "description": "Short description shown to the LLM as the tool's docstring."
                }
            },
            "required": ["name", "url", "method", "body_schema", "auth_kind", "tool_name", "tool_description"],
            "additionalProperties": false
        }))
}

pub async fn exec(ctx: &ToolContext<'_>, args: &Value) -> ToolResult {
    let name = match args.get("name").and_then(|v| v.as_str()) {
        Some(n) if !n.is_empty() => n,
        _ => return ToolResult::Error("Missing or empty 'name'".into()),
    };
    let url = match args.get("url").and_then(|v| v.as_str()) {
        Some(u) if !u.is_empty() => u,
        _ => return ToolResult::Error("Missing or empty 'url'".into()),
    };
    // SSRF guard: rejects non-public targets (metadata/loopback/RFC1918/link-local)
    // unless the user approved this agent for the host; {{placeholder}} host
    // templating intentionally fails DNS (SSRF vector).
    let grants = super::ssrf_guard::agent_host_grants(ctx.pool, ctx.agent_id).await;
    if let Err(reason) = super::ssrf_guard::validate_url_for_ssrf_async(url, &grants).await {
        return ToolResult::Error(format!("URL rejected: {}", reason));
    }
    let method = match args.get("method").and_then(|v| v.as_str()) {
        Some(m) if !m.is_empty() => m.to_uppercase(),
        _ => return ToolResult::Error("Missing or empty 'method'".into()),
    };
    if !matches!(method.as_str(), "GET" | "POST" | "PUT" | "PATCH" | "DELETE") {
        return ToolResult::Error(format!(
            "Invalid 'method': {}. Must be one of GET, POST, PUT, PATCH, DELETE",
            method
        ));
    }
    let body_schema = args
        .get("body_schema")
        .cloned()
        .unwrap_or_else(|| json!({}));
    let auth_kind = match args.get("auth_kind").and_then(|v| v.as_str()) {
        Some(k) => k.to_lowercase(),
        None => return ToolResult::Error("Missing 'auth_kind'".into()),
    };
    // url_inline is catalog-only: agents cannot template credentials into URLs.
    let auth_kind_enum = match serde_json::from_value(Value::String(auth_kind.clone())) {
        Ok(HttpAuthKind::UrlInline) | Err(_) => {
            return ToolResult::Error(format!(
                "Invalid 'auth_kind': {}. Must be one of none, bearer, bot, api_key, basic",
                auth_kind
            ))
        }
        Ok(kind) => kind,
    };
    let tool_name = match args.get("tool_name").and_then(|v| v.as_str()) {
        Some(n) => n,
        None => return ToolResult::Error("Missing 'tool_name'".into()),
    };
    let tool_description = args
        .get("tool_description")
        .and_then(|v| v.as_str())
        .unwrap_or("");

    // Shared with the REST POST path so both entry points enforce the same rules.
    if let Err(msg) =
        super::validate_http_integration_tool_name(ctx.pool, ctx.agent_id, tool_name).await
    {
        return ToolResult::Error(msg);
    }

    let headers: HashMap<String, String> = match args.get("headers") {
        None | Some(Value::Null) => HashMap::new(),
        Some(value) => match serde_json::from_value(value.clone()) {
            Ok(headers) => headers,
            Err(_) => {
                return ToolResult::Error(
                    "Invalid 'headers': must be an object of string values".into(),
                )
            }
        },
    };
    // Auth headers (Authorization/Cookie/Host/Proxy-*) barred — use the credential flow.
    if let Err(msg) = super::ssrf_guard::validate_header_names(headers.keys().map(String::as_str)) {
        return ToolResult::Error(msg);
    }

    let typed = HttpIntegrationConfig {
        url: url.to_string(),
        method: method.clone(),
        headers,
        body_schema,
        auth_kind: auth_kind_enum,
        credential_status: http_credential_status(auth_kind_enum),
        tool_name: tool_name.to_string(),
        tool_description: tool_description.to_string(),
        response_mode: HttpResponseMode::Inline,
        max_response_bytes: artifact::MAX_RESPONSE_BYTES,
        artifact_owner_id: None,
        credential_lookup_name: None,
    };
    let mut config = match serde_json::to_value(&typed) {
        Ok(v) => v,
        Err(e) => return ToolResult::Error(format!("Failed to serialize config: {}", e)),
    };
    let response_mode = match args.get("response_mode") {
        None => None,
        Some(value) => match serde_json::from_value(value.clone()) {
            Ok(mode) => Some(mode),
            Err(_) => return ToolResult::Error("invalid_response_mode".into()),
        },
    };
    let max_response_bytes = match args.get("max_response_bytes") {
        None => None,
        Some(value) => match value.as_u64() {
            Some(bytes) => Some(bytes),
            None => return ToolResult::Error("invalid_response_limit".into()),
        },
    };
    if let Err(code) =
        artifact::apply_policy(&mut config, ctx.agent_id, response_mode, max_response_bytes)
    {
        return ToolResult::Error(code.into());
    }
    let config_str = match serde_json::to_string(&config) {
        Ok(s) => s,
        Err(e) => return ToolResult::Error(format!("Failed to serialize config: {}", e)),
    };

    let integration = match create_attached_integration(
        ctx.pool,
        ctx.events,
        db::NewAttachedIntegration::by_agent("http", name, &config_str, ctx.agent_id),
        IntegrationActor::Agent(ctx.agent_id.to_string()),
    )
    .await
    {
        Ok(i) => i,
        Err(e) => return ToolResult::Error(format!("Failed to create integration: {}", e)),
    };

    if auth_kind == "none" {
        info!(
            agent_id = %ctx.agent_id,
            integration_id = %integration.id,
            "create_http_integration: registered without credential prompt"
        );
        return ToolResult::Success(json!({
            "status": "created",
            "integration_id": integration.id,
            "ready": true,
            "note": format!(
                "Integration registered. Tool '{}' is available immediately — you can call it in this same turn.",
                tool_name
            ),
        }));
    }

    let agent_title = match db::get_agent(ctx.pool, ctx.agent_id).await {
        Ok(Some(a)) => a.title,
        _ => ctx.agent_id.to_string(),
    };
    let question = format!(
        "Agent '{}' wants to create the '{}' integration with {} auth. Provide the credential value (it will be encrypted at rest and Saturn-substituted into outgoing requests; you and the agent never see plaintext after this).",
        agent_title, name, auth_kind
    );

    let callback_id = match request_integration_credential(
        ctx.pool,
        ctx.events,
        ctx.agent_id,
        &agent_title,
        &integration.id,
        db::CredentialPurpose::Integration,
        question,
    )
    .await
    {
        Ok(id) => id,
        Err(e) => return ToolResult::Error(format!("Failed to create credential prompt: {}", e)),
    };

    info!(
        agent_id = %ctx.agent_id,
        integration_id = %integration.id,
        callback_id = %callback_id,
        "create_http_integration: registered, awaiting user credential"
    );

    ToolResult::Success(json!({
        "status": "pending_credential",
        "integration_id": integration.id,
        "callback_id": callback_id,
        "note": format!(
            "User has been asked for the {} credential. End your turn; the integration's tool '{}' will be available once the user answers (you'll be woken with the callback response).",
            auth_kind, tool_name
        ),
    }))
}
