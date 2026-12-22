//! `update_http_integration` agent tool: partial mutation of HTTP integration
//! config + title. `auth_kind` is immutable — changing it would race
//! in-flight calls and orphan the credential; use delete + recreate instead.
//! Auth: caller must be creator OR currently attached.

use super::integration_auth::require_integration_owner_or_attached;
use super::integration_update::{apply_fields, emit_updated, fetch};
use super::{
    http_integration::private_artifact as artifact, validate_http_integration_tool_name, Args,
    ToolContext, ToolOut,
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

pub async fn exec(ctx: &ToolContext<'_>, args: &Value) -> ToolOut {
    let integration_id = args.nonempty_str("integration_id")?;
    if args.get("auth_kind").is_some() {
        return Err(
            "auth_kind is not mutable. To change auth, call delete_http_integration then \
             create_http_integration."
                .into(),
        );
    }

    let new_name = args.opt_str("name");
    let new_url = args.opt_str("url");
    let new_method = args.opt_str("method").map(str::to_uppercase);
    let new_headers = args.get("headers");
    let new_tool_name = args.opt_str("tool_name");
    let new_response_mode = match args.get("response_mode") {
        None => None,
        Some(value) => {
            Some(serde_json::from_value(value.clone()).map_err(|_| "invalid_response_mode")?)
        }
    };
    let new_max_response_bytes = match args.get("max_response_bytes") {
        None => None,
        Some(value) => Some(value.as_u64().ok_or("invalid_response_limit")?),
    };
    let text = |key| args.opt_str(key).map(Value::from);
    let patch = [
        ("url", text("url")),
        ("method", new_method.as_deref().map(Value::from)),
        ("headers", new_headers.cloned()),
        ("body_schema", args.get("body_schema").cloned()),
        ("tool_name", text("tool_name")),
        ("tool_description", text("tool_description")),
    ];
    if patch.iter().all(|(_, value)| value.is_none())
        && new_name.is_none()
        && new_response_mode.is_none()
        && new_max_response_bytes.is_none()
    {
        return Err(
            "Nothing to update: pass at least one of name, url, method, headers, body_schema, \
             tool_name, tool_description."
                .into(),
        );
    }

    // SSRF guard on the updated URL blocks create-benign-then-edit-malicious.
    if let Some(u) = new_url {
        let grants = super::ssrf_guard::agent_host_grants(ctx.pool, ctx.agent_id).await;
        super::ssrf_guard::validate_url_for_ssrf_async(u, &grants)
            .await
            .map_err(|reason| format!("URL rejected: {}", reason))?;
    }
    // Forbidden-header gate blocks Authorization/Cookie/Host smuggling on update.
    if let Some(obj) = new_headers.and_then(Value::as_object) {
        super::ssrf_guard::validate_header_names(obj.keys().map(String::as_str))?;
    }

    if let Some(method) = args.opt_str("method") {
        let known = ["GET", "POST", "PUT", "PATCH", "DELETE"];
        if !new_method.is_some_and(|upper| known.contains(&upper.as_str())) {
            return Err(format!(
                "Invalid 'method': {method}. Must be one of GET, POST, PUT, PATCH, DELETE"
            )
            .into());
        }
    }

    let _policy_guard = artifact::lock_policy(integration_id).await;
    let integration = fetch(ctx, integration_id, "http", "HTTP integration").await?;
    require_integration_owner_or_attached(ctx.pool, ctx.agent_id, &integration).await?;

    if new_response_mode == Some(artifact::HttpResponseMode::PrivateArtifact)
        && (integration.created_by_kind != "agent" || integration.created_by_id != ctx.agent_id)
        && artifact::mode(&integration.config) != Ok(artifact::HttpResponseMode::PrivateArtifact)
    {
        return Err("private_artifact_creator_required".into());
    }
    artifact::require_owner(&integration.config, ctx.agent_id)?;
    if let Some(tn) = new_tool_name {
        if tn != integration.config.opt_str("tool_name").unwrap_or("") {
            validate_http_integration_tool_name(ctx.pool, ctx.agent_id, tn).await?;
        }
    }
    if super::mcp_catalog::Chat::installed(&integration.config).is_some() {
        return Err(
            "Chat tools are bound to their channel. Uninstall and reinstall to change it.".into(),
        );
    }

    let mut config = integration.config.clone();
    let obj = config
        .as_object_mut()
        .ok_or("Existing HTTP integration config is not a JSON object — cannot update")?;
    let mut fields_changed = apply_fields(obj, patch);
    if new_response_mode.is_some() || new_max_response_bytes.is_some() {
        artifact::apply_policy(
            &mut config,
            ctx.agent_id,
            new_response_mode,
            new_max_response_bytes,
        )?;
        if new_response_mode.is_some() {
            fields_changed.push("response_mode".into());
        }
        if new_max_response_bytes.is_some() {
            fields_changed.push("max_response_bytes".into());
        }
    }
    // Only re-serialize a changed config; an empty string would clobber it.
    let config_str = if fields_changed.is_empty() {
        None
    } else {
        Some(
            serde_json::to_string(&config)
                .map_err(|e| format!("Failed to serialize config: {}", e))?,
        )
    };
    // `name` lives in integrations.title, not the config blob.
    if new_name.is_some() {
        fields_changed.push("name".into());
    }

    artifact::guarded_update(
        ctx.pool,
        integration_id,
        ctx.agent_id,
        &integration.config,
        new_name,
        config_str.as_deref(),
    )
    .await?;

    emit_updated(ctx, &integration, &fields_changed).await;
    Ok(json!({
        "status": "updated",
        "integration_id": integration_id,
        "fields_changed": fields_changed,
    }))
}
