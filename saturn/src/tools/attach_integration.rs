//! `attach_integration` tool — let agents attach themselves to an existing
//! integration (HTTP / MCP / schedule / webhook). Behavior is integration-
//! kind-aware:
//! - **http**: requires `config.tool_name`; collision-checked against
//!   builtins + the agent's existing HTTP tool names.
//! - **mcp**: namespace is `mcp_<integration_title>_<tool>`.
//!   Collision-checked against the agent's existing MCP integrations'
//!   titles. Tool catalog surfaces on the next turn (no re-register —
//!   the supervisor's handle is canvas-wide).
//! - **schedule** / **webhook**: trigger-shaped, no tool namespace —
//!   attaching just adds the agent to the trigger's fanout list.

use super::{ToolContext, ToolResult};
use crate::db;
use genai::chat::Tool;
use serde_json::{json, Value};

pub fn tool() -> Tool {
    Tool::new("attach_integration")
        .with_description(
            "Attach yourself to an existing integration so its tools (HTTP) or its trigger \
             messages (schedule / webhook) reach you, or so its MCP tool catalog becomes \
             callable in your next turn (prefixed `mcp_<name>_`). Use `search_integrations` \
             first to discover what's available. Works for all four integration kinds \
             (http / mcp / schedule / webhook).",
        )
        .with_schema(json!({
            "type": "object",
            "properties": {
                "integration_id": {
                    "type": "string",
                    "description": "ID of the integration to attach to. Get this from `search_integrations`."
                }
            },
            "required": ["integration_id"]
        }))
}

pub async fn exec(ctx: &ToolContext<'_>, args: &Value) -> ToolResult {
    let Some(integration_id) = args.get("integration_id").and_then(|v| v.as_str()) else {
        return ToolResult::Error("Missing 'integration_id'".into());
    };

    // Validate integration exists.
    let integration = match db::get_integration(ctx.pool, integration_id).await {
        Ok(Some(i)) => i,
        Ok(None) => {
            return ToolResult::Error(format!("Integration '{}' not found", integration_id))
        }
        Err(e) => return ToolResult::Error(format!("DB error: {}", e)),
    };

    let existing = match db::get_integrations_for_agent(ctx.pool, ctx.agent_id).await {
        Ok(rows) => rows,
        Err(e) => return ToolResult::Error(format!("DB error checking existing: {}", e)),
    };

    // Already attached? Idempotent: return success with a clear message.
    if existing.iter().any(|i| i.id == integration.id) {
        return ToolResult::Success(json!({
            "status": "already_connected",
            "integration_id": integration_id,
            "kind": integration.kind,
            "message": format!(
                "Integration '{}' is already attached to you.", integration.title
            ),
        }));
    }

    // Kind-specific collision checks. Each kind has its own namespace.
    let success_payload: Value = match integration.kind.as_str() {
        "http" => {
            let tool_name = match integration.config.get("tool_name").and_then(|v| v.as_str()) {
                Some(name) if !name.is_empty() => name,
                _ => {
                    return ToolResult::Error(
                        "HTTP integration's config is missing 'tool_name'; the integration row may be corrupt".into(),
                    )
                }
            };
            if let Err(msg) =
                super::validate_http_integration_tool_name(ctx.pool, ctx.agent_id, tool_name).await
            {
                return ToolResult::Error(msg);
            }
            json!({
                "status": "connected",
                "kind": "http",
                "integration_id": integration_id,
                "tool_name": tool_name,
                "message": format!(
                    "Connected to HTTP integration '{}'. The tool '{}' is available immediately — \
                     you can call it in this same turn (the executor refreshes the tool catalog \
                     after integration-mutating tools).",
                    integration.title, tool_name
                ),
            })
        }
        "mcp" => {
            // MCP namespace collision: `mcp_<title>_*` must be unique per agent.
            for e in &existing {
                if e.kind == "mcp" && e.title == integration.title {
                    return ToolResult::Error(format!(
                        "You already have an MCP integration named '{}' attached. Two MCP \
                         integrations with the same name on one agent would produce ambiguous \
                         `mcp_{}_*` tool names. Detach the existing one first or pick a different \
                         integration to attach.",
                        integration.title, integration.title
                    ));
                }
            }
            // Surface the supervisor's current view of the integration so the
            // agent knows whether tools are ready on next turn or whether the
            // upstream creator is still collecting credentials.
            let status = integration
                .config
                .get("status")
                .and_then(|v| v.as_str())
                .unwrap_or("unknown");
            let available_tools: Vec<String> = integration
                .config
                .get("available_tools")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(String::from))
                        .collect()
                })
                .unwrap_or_default();
            let tool_names: Vec<String> = available_tools
                .iter()
                .map(|t| format!("mcp_{}_{}", integration.title, t))
                .collect();
            let note = match status {
                "connected" => format!(
                    "Connected to MCP integration '{}'. {} tool(s) available immediately — \
                     you can call `mcp_{}_<tool>` in this same turn (the executor refreshes \
                     the tool catalog after integration-mutating tools).",
                    integration.title,
                    tool_names.len(),
                    integration.title
                ),
                "pending_credentials" => format!(
                    "Attached to MCP integration '{}', but the upstream creator hasn't finished \
                     collecting credentials yet. Tools will appear once the integration's status \
                     flips to 'connected' (you may need to wait for the creator's user to answer \
                     the credential prompts).",
                    integration.title
                ),
                "error" => format!(
                    "Attached to MCP integration '{}', but it's currently in error state. The \
                     creator should re-run create_mcp_integration to retry.",
                    integration.title
                ),
                other => format!(
                    "Attached to MCP integration '{}' (status: {}).",
                    integration.title, other
                ),
            };
            json!({
                "status": "connected",
                "kind": "mcp",
                "integration_id": integration_id,
                "integration_status": status,
                "tool_names": tool_names,
                "message": note,
            })
        }
        "schedule" | "webhook" => {
            // Triggers don't expose tools to the agent — attaching just adds
            // them to the trigger's fanout. No tool-namespace collision.
            let kind_label = if integration.kind == "schedule" {
                "schedule"
            } else {
                "webhook"
            };
            json!({
                "status": "connected",
                "kind": integration.kind,
                "integration_id": integration_id,
                "message": format!(
                    "Attached to {} integration '{}'. You'll receive its trigger messages in your inbox.",
                    kind_label, integration.title
                ),
            })
        }
        other => {
            return ToolResult::Error(format!(
                "Unsupported integration kind '{}'. Known: http / mcp / schedule / webhook",
                other
            ))
        }
    };

    // Insert the agent_integrations row.
    if let Err(e) = db::create_agent_integration(ctx.pool, ctx.agent_id, integration_id).await {
        return ToolResult::Error(format!("Failed to attach: {}", e));
    }

    ToolResult::Success(success_payload)
}
