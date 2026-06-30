//! `create_http_integration` agent tool.
//!
//! Lets an agent register a new HTTP integration for itself. When
//! `auth_kind != "none"`, the tool triggers the existing `ask_user` flow to
//! collect the credential from the user; persistence happens in
//! `src/api/messages.rs::handle_callback_response` once the user answers
//! (looking for `callback.purpose == "integration_credential"`).
//!
//! On success the integration row is written immediately. The actual tool
//! the agent will call (with name `tool_name`) becomes available on the next
//! turn via the existing executor tool-injection path.

use super::{ToolContext, ToolResult};
use crate::api::integrations::{http_credential_status, CredentialStatus, HttpAuthKind};
use crate::db;
use crate::events::{self, IntegrationActor, SystemEvent};
use genai::chat::Tool;
use serde_json::{json, Value};
use tracing::info;

pub fn tool() -> Tool {
    Tool::new("create_http_integration")
        .with_description(
            "Register an HTTP integration. Becomes a callable tool on your next turn. \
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
    // -- Argument extraction & validation --
    let name = match args.get("name").and_then(|v| v.as_str()) {
        Some(n) if !n.is_empty() => n,
        _ => return ToolResult::Error("Missing or empty 'name'".into()),
    };
    let url = match args.get("url").and_then(|v| v.as_str()) {
        Some(u) if !u.is_empty() => u,
        _ => return ToolResult::Error("Missing or empty 'url'".into()),
    };
    // SSRF guard: reject URLs that resolve to non-public addresses (cloud
    // metadata, loopback, RFC1918, link-local, etc.) at create time. Catches
    // the obvious case with a clear agent-visible error. Note: URLs with
    // `{{placeholder}}` in the path/query are fine — the host stays static
    // and gets validated. URLs that template the *host itself* are rejected
    // here because they fail DNS resolution (intentional — host-templating
    // would be its own SSRF vector at runtime).
    if let Err(reason) = super::ssrf_guard::validate_url_for_ssrf(url) {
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
    if !matches!(
        auth_kind.as_str(),
        "none" | "bearer" | "bot" | "api_key" | "basic"
    ) {
        return ToolResult::Error(format!(
            "Invalid 'auth_kind': {}. Must be one of none, bearer, bot, api_key, basic",
            auth_kind
        ));
    }
    let tool_name = match args.get("tool_name").and_then(|v| v.as_str()) {
        Some(n) => n,
        None => return ToolResult::Error("Missing 'tool_name'".into()),
    };
    let tool_description = args
        .get("tool_description")
        .and_then(|v| v.as_str())
        .unwrap_or("");

    // Format + builtin collision + per-agent collision are now in a
    // single helper shared with the REST POST path so the two entry
    // points stay in lockstep.
    if let Err(msg) =
        super::validate_http_integration_tool_name(ctx.pool, ctx.agent_id, tool_name).await
    {
        return ToolResult::Error(msg);
    }

    // headers — accept object, default to empty
    let headers_json = args.get("headers").cloned().unwrap_or_else(|| json!({}));
    // Forbidden-header gate: Authorization/Cookie/Host/Proxy-* never enter
    // stored config — auth goes through the credential flow, and the runtime
    // refuses to send these (see `ssrf_guard::validate_header_names`).
    if let Some(obj) = headers_json.as_object() {
        if let Err(msg) = super::ssrf_guard::validate_header_names(obj.keys().map(String::as_str)) {
            return ToolResult::Error(msg);
        }
    }

    // -- Build config (matching the API-side HttpIntegrationConfig shape so
    // the visualizer can read from either entry point) --
    let auth_kind_enum = match auth_kind.as_str() {
        "none" => HttpAuthKind::None,
        "bearer" => HttpAuthKind::Bearer,
        "bot" => HttpAuthKind::Bot,
        "api_key" => HttpAuthKind::ApiKey,
        "basic" => HttpAuthKind::Basic,
        _ => unreachable!("auth_kind validated above"),
    };
    let credential_status = match http_credential_status(auth_kind_enum) {
        CredentialStatus::Set => "set",
        CredentialStatus::Missing => "missing",
        CredentialStatus::NotApplicable => "n_a",
    };
    let config = json!({
        "url": url,
        "method": method,
        "headers": headers_json,
        "body_schema": body_schema,
        "auth_kind": auth_kind,
        "credential_status": credential_status,
        "tool_name": tool_name,
        "tool_description": tool_description,
    });
    let config_str = match serde_json::to_string(&config) {
        Ok(s) => s,
        Err(e) => return ToolResult::Error(format!("Failed to serialize config: {}", e)),
    };

    // -- Persist the integration row & connect it to this agent --
    let integration = match db::create_integration(
        ctx.pool,
        "http",
        "http",
        name,
        &config_str,
        true, // discoverable
        "self_only",
        "agent",
        ctx.agent_id,
    )
    .await
    {
        Ok(i) => i,
        Err(e) => return ToolResult::Error(format!("Failed to create integration: {}", e)),
    };

    if let Err(e) = db::create_agent_integration(ctx.pool, ctx.agent_id, &integration.id).await {
        return ToolResult::Error(format!(
            "Integration row created but failed to link to agent: {}",
            e
        ));
    }

    events::emit(
        ctx.events,
        SystemEvent::IntegrationCreated {
            id: integration.id.clone(),
            agent_id: ctx.agent_id.to_string(),
            kind: "http".to_string(),
            by: IntegrationActor::Agent(ctx.agent_id.to_string()),
        },
    );

    // -- If no auth required, we're done --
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

    // -- Otherwise create a callback to ask the user for the credential --
    let agent_title = match db::get_agent(ctx.pool, ctx.agent_id).await {
        Ok(Some(a)) => a.title,
        _ => ctx.agent_id.to_string(),
    };
    let question = format!(
        "Agent '{}' wants to create the '{}' integration with {} auth. Provide the credential value (it will be encrypted at rest and Saturn-substituted into outgoing requests; you and the agent never see plaintext after this).",
        agent_title, name, auth_kind
    );

    let callback = match db::create_callback(
        ctx.pool,
        &db::MessageSender::Agent(ctx.agent_id.to_string()),
        None, // user-facing
        3600, // 1h before first ping
        None, // any user can answer
        Some(&question),
        None, // free-form input (no options)
        None,
        Some(db::CredentialPurpose::Integration.as_str()),
        Some(&integration.id),
    )
    .await
    {
        Ok(cb) => cb,
        Err(e) => return ToolResult::Error(format!("Failed to create credential prompt: {}", e)),
    };

    events::emit(
        ctx.events,
        SystemEvent::CallbackCreated {
            id: callback.id.clone(),
            from: ctx.agent_id.to_string(),
            to: "user".to_string(),
        },
    );
    events::emit(
        ctx.events,
        SystemEvent::AgentAskUser {
            agent_id: ctx.agent_id.to_string(),
            agent_title,
            callback_id: callback.id.clone(),
            question: question.clone(),
            options: vec![],
            sub_questions: Vec::new(),
            target_user: None,
            purpose: Some(db::CredentialPurpose::Integration.as_str().to_string()),
        },
    );

    info!(
        agent_id = %ctx.agent_id,
        integration_id = %integration.id,
        callback_id = %callback.id,
        "create_http_integration: registered, awaiting user credential"
    );

    ToolResult::Success(json!({
        "status": "pending_credential",
        "integration_id": integration.id,
        "callback_id": callback.id,
        "note": format!(
            "User has been asked for the {} credential. End your turn; the integration's tool '{}' will be available once the user answers (you'll be woken with the callback response).",
            auth_kind, tool_name
        ),
    }))
}
