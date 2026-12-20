//! `update_http_integration` agent tool: partial mutation of HTTP integration
//! config + title. `auth_kind` is immutable — changing it would race
//! in-flight calls and orphan the credential; use delete + recreate instead.
//! Auth: caller must be creator OR currently attached.

use super::{
    http_integration::private_artifact as artifact, validate_http_integration_tool_name,
    ToolContext, ToolResult,
};
use crate::db;
use crate::events::{self, IntegrationActor, SystemEvent};
use crate::tools::integration_auth::{
    integration_target_for_event, parse_integration_id_arg, require_integration_owner_or_attached,
    require_kind,
};
use genai::chat::Tool;
use serde_json::{json, Value};

pub fn tool() -> Tool {
    Tool::new("update_http_integration")
        .with_description(
            "Update an HTTP integration. Pass `integration_id` plus any subset of `name`, \
             `url`, `method`, `headers`, `body_schema`, `tool_name`, `tool_description`, `response_mode`, `max_response_bytes`. \
             Headers/body_schema replace wholesale; `tool_name` changes recheck per-agent collisions. \
             `auth_kind` immutable: changing auth races in-flight calls/orphans credentials; \
             switch via delete_http_integration then create_http_integration. \
             Creator or attached only; confirm list_http_integrations.",
        )
        .with_schema(json!({
            "type": "object",
            "properties": {
                "integration_id": {
                    "type": "string",
                    "description": "The HTTP integration's ID (from list_http_integrations or create_http_integration)."
                },
                "name": {
                    "type": "string",
                    "description": "New display name (also the visualizer title). Optional."
                },
                "url": {
                    "type": "string",
                    "description": "New request URL. May contain {{placeholder}} substrings for tool parameters. Optional."
                },
                "method": {
                    "type": "string",
                    "enum": ["GET", "POST", "PUT", "PATCH", "DELETE"],
                    "description": "New HTTP method. Optional."
                },
                "headers": {
                    "type": "object",
                    "additionalProperties": { "type": "string" },
                    "description": "Replacement headers map (replaces wholesale, not merged). Optional."
                },
                "body_schema": {
                    "type": "object",
                    "description": "Replacement JSON Schema for the request body. Optional."
                },
                "tool_name": {
                    "type": "string",
                    "description": "New tool name (alphanumeric + - + _, ≤64 chars). Re-validated for collision against builtins + your existing integration tool names. Optional."
                },
                "response_mode": {
                    "type": "string", "enum": ["inline", "private_artifact"],
                    "description": "Private mode binds captures to the enabling persistent caller; attached agents and forks cannot invoke or downgrade it."
                },
                "max_response_bytes": {
                    "type": "integer", "minimum": 1, "maximum": 2097152,
                    "description": "Private artifact hard response limit (default 2 MiB)."
                },
                "tool_description": {
                    "type": "string",
                    "description": "New tool description shown to the LLM. Optional."
                }
            },
            "required": ["integration_id"],
            "additionalProperties": false
        }))
}

pub async fn exec(ctx: &ToolContext<'_>, args: &Value) -> ToolResult {
    let integration_id = match parse_integration_id_arg(args) {
        Ok(id) => id,
        Err(e) => return e,
    };

    if args.get("auth_kind").is_some() {
        return ToolResult::Error(
            "auth_kind is not mutable. To change auth, call delete_http_integration then \
             create_http_integration."
                .into(),
        );
    }

    let new_name = args.get("name").and_then(|v| v.as_str());
    let new_url = args.get("url").and_then(|v| v.as_str());
    let new_method_raw = args.get("method").and_then(|v| v.as_str());
    let new_headers = args.get("headers").cloned();
    let new_body_schema = args.get("body_schema").cloned();
    let new_tool_name = args.get("tool_name").and_then(|v| v.as_str());
    let new_tool_description = args.get("tool_description").and_then(|v| v.as_str());

    let new_response_mode = match args.get("response_mode") {
        None => None,
        Some(value) => match serde_json::from_value(value.clone()) {
            Ok(mode) => Some(mode),
            Err(_) => return ToolResult::Error("invalid_response_mode".into()),
        },
    };
    let new_max_response_bytes = match args.get("max_response_bytes") {
        None => None,
        Some(value) => match value.as_u64() {
            Some(bytes) => Some(bytes),
            None => return ToolResult::Error("invalid_response_limit".into()),
        },
    };
    let nothing_to_change = new_name.is_none()
        && new_url.is_none()
        && new_method_raw.is_none()
        && new_headers.is_none()
        && new_body_schema.is_none()
        && new_tool_name.is_none()
        && new_tool_description.is_none()
        && new_response_mode.is_none()
        && new_max_response_bytes.is_none();
    if nothing_to_change {
        return ToolResult::Error(
            "Nothing to update: pass at least one of name, url, method, headers, body_schema, \
             tool_name, tool_description."
                .into(),
        );
    }

    // SSRF guard on updated URL (mirrors create's gate) — blocks
    // create-benign-then-edit-malicious against internal/metadata IPs.
    if let Some(u) = new_url {
        let grants = super::ssrf_guard::agent_host_grants(ctx.pool, ctx.agent_id).await;
        if let Err(reason) = super::ssrf_guard::validate_url_for_ssrf_async(u, &grants).await {
            return ToolResult::Error(format!("URL rejected: {}", reason));
        }
    }

    // Forbidden-header gate on updated headers (same as create) — blocks
    // Authorization/Cookie/Host smuggling via the update path.
    if let Some(obj) = new_headers.as_ref().and_then(|v| v.as_object()) {
        if let Err(msg) = super::ssrf_guard::validate_header_names(obj.keys().map(String::as_str)) {
            return ToolResult::Error(msg);
        }
    }

    let new_method = if let Some(m) = new_method_raw {
        let upper = m.to_uppercase();
        if !matches!(upper.as_str(), "GET" | "POST" | "PUT" | "PATCH" | "DELETE") {
            return ToolResult::Error(format!(
                "Invalid 'method': {}. Must be one of GET, POST, PUT, PATCH, DELETE",
                m
            ));
        }
        Some(upper)
    } else {
        None
    };

    let _policy_guard = artifact::lock_policy(integration_id).await;
    let integration = match db::get_integration(ctx.pool, integration_id).await {
        Ok(Some(i)) => i,
        Ok(None) => {
            return ToolResult::Error(format!("HTTP integration '{}' not found", integration_id))
        }
        Err(e) => return ToolResult::Error(format!("DB error: {}", e)),
    };
    if let Err(e) = require_kind(&integration, "http") {
        return e;
    }

    if let Err(msg) =
        require_integration_owner_or_attached(ctx.pool, ctx.agent_id, &integration).await
    {
        return ToolResult::Error(msg);
    }

    if new_response_mode == Some(artifact::HttpResponseMode::PrivateArtifact)
        && (integration.created_by_kind != "agent" || integration.created_by_id != ctx.agent_id)
        && artifact::mode(&integration.config) != Ok(artifact::HttpResponseMode::PrivateArtifact)
    {
        return ToolResult::Error("private_artifact_creator_required".into());
    }
    if let Err(code) = artifact::require_owner(&integration.config, ctx.agent_id) {
        return ToolResult::Error(code.into());
    }
    if let Some(tn) = new_tool_name {
        let current_tn = integration
            .config
            .get("tool_name")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if tn != current_tn {
            if let Err(msg) = validate_http_integration_tool_name(ctx.pool, ctx.agent_id, tn).await
            {
                return ToolResult::Error(msg);
            }
        }
    }

    if super::mcp_catalog::Chat::installed(&integration.config).is_some() {
        return ToolResult::Error(
            "Chat tools are bound to their channel. Uninstall and reinstall to change it.".into(),
        );
    }
    let mut config = integration.config.clone();
    let obj = match config.as_object_mut() {
        Some(o) => o,
        None => {
            return ToolResult::Error(
                "Existing HTTP integration config is not a JSON object — cannot update".into(),
            )
        }
    };
    let mut fields_changed: Vec<String> = Vec::new();
    if let Some(u) = new_url {
        obj.insert("url".into(), json!(u));
        fields_changed.push("url".into());
    }
    if let Some(m) = new_method {
        obj.insert("method".into(), json!(m));
        fields_changed.push("method".into());
    }
    if let Some(h) = new_headers {
        obj.insert("headers".into(), h);
        fields_changed.push("headers".into());
    }
    if let Some(b) = new_body_schema {
        obj.insert("body_schema".into(), b);
        fields_changed.push("body_schema".into());
    }
    if let Some(tn) = new_tool_name {
        obj.insert("tool_name".into(), json!(tn));
        fields_changed.push("tool_name".into());
    }
    if let Some(td) = new_tool_description {
        obj.insert("tool_description".into(), json!(td));
        fields_changed.push("tool_description".into());
    }

    if new_response_mode.is_some() || new_max_response_bytes.is_some() {
        if let Err(code) = artifact::apply_policy(
            &mut config,
            ctx.agent_id,
            new_response_mode,
            new_max_response_bytes,
        ) {
            return ToolResult::Error(code.into());
        }
        if new_response_mode.is_some() {
            fields_changed.push("response_mode".into());
        }
        if new_max_response_bytes.is_some() {
            fields_changed.push("max_response_bytes".into());
        }
    }
    // `name` lives in integrations.title, not the config blob.
    let title_arg = if let Some(n) = new_name {
        fields_changed.push("name".into());
        Some(n)
    } else {
        None
    };

    // Re-serialize only if config changed; empty string would clobber it.
    let config_changed = fields_changed.iter().any(|f| f != "name");
    let config_str = if config_changed {
        match serde_json::to_string(&config) {
            Ok(s) => Some(s),
            Err(e) => return ToolResult::Error(format!("Failed to serialize config: {}", e)),
        }
    } else {
        None
    };

    if let Err(code) = artifact::guarded_update(
        ctx.pool,
        integration_id,
        ctx.agent_id,
        &integration.config,
        title_arg,
        config_str.as_deref(),
    )
    .await
    {
        return ToolResult::Error(code.into());
    }

    let target_agent_id = integration_target_for_event(ctx.pool, ctx.agent_id, &integration).await;
    events::emit(
        ctx.events,
        SystemEvent::IntegrationUpdated {
            id: integration_id.to_string(),
            agent_id: target_agent_id,
            kind: "http".to_string(),
            fields_changed: fields_changed.clone(),
            by: IntegrationActor::Agent(ctx.agent_id.to_string()),
        },
    );

    ToolResult::Success(json!({
        "status": "updated",
        "integration_id": integration_id,
        "fields_changed": fields_changed,
    }))
}
