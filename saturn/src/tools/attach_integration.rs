//! `attach_integration` tool — attach an agent to an existing integration
//! (HTTP / MCP / schedule / webhook); kind-aware:
//! - **http**: needs `config.tool_name`; checked vs builtins + agent's other HTTP tools.
//! - **mcp**: namespaced `mcp_<title>_<tool>`; checked vs the agent's other MCP titles;
//!   no re-register — tools surface next turn.
//! - **schedule**/**webhook**: no namespace — just joins the trigger's fanout list.

use super::{ToolContext, ToolResult};
use crate::{
    db,
    events::{self, IntegrationActor, SystemEvent},
};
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

    attach(
        ctx.pool,
        ctx.agent_id,
        integration_id,
        ctx.events,
        ctx.mcp,
        IntegrationActor::Agent(ctx.agent_id.to_owned()),
    )
    .await
}

/// Existing four-kind attachment semantics shared by the agent tool and human REST.
/// Scope is a discovery filter, not a new attach ACL.
pub(crate) async fn attach(
    pool: &sqlx::SqlitePool,
    agent_id: &str,
    integration_id: &str,
    events: &tokio::sync::broadcast::Sender<SystemEvent>,
    mcp: &crate::mcp::McpSupervisor,
    by: IntegrationActor,
) -> ToolResult {
    let integration = match db::get_integration(pool, integration_id).await {
        Ok(Some(i)) => i,
        Ok(None) => {
            return ToolResult::Error(format!("Integration '{}' not found", integration_id))
        }
        Err(e) => return ToolResult::Error(format!("DB error: {}", e)),
    };

    let existing = match db::get_integrations_for_agent(pool, agent_id).await {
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
                super::validate_http_integration_tool_name(pool, agent_id, tool_name).await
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
            let clashes =
                super::create_mcp_integration::clashing_tool_names(mcp, &existing, &integration)
                    .await;
            if !clashes.is_empty() {
                return ToolResult::Error(format!(
                    "Attaching '{}' would give two MCP integrations the same tool name ({}). \
                     Detach the other integration first.",
                    integration.title,
                    clashes.join(", ")
                ));
            }
            // Surface status: tools ready now, or upstream still collecting credentials.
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
            // Triggers just add the agent to the fanout list — no tool namespace/collision.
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

    if let Err(e) = db::create_agent_integration(pool, agent_id, integration_id).await {
        return ToolResult::Error(format!("Failed to attach: {}", e));
    }

    events::emit(
        events,
        SystemEvent::IntegrationUpdated {
            id: integration.id,
            agent_id: agent_id.to_owned(),
            kind: integration.kind,
            fields_changed: vec!["attachments".into()],
            by,
        },
    );
    ToolResult::Success(success_payload)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn agent_membership_event_is_emitted_only_for_a_new_attachment() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        db::run_migrations(&pool).await.unwrap();
        let agent = db::create_agent(&pool, "Target", None, None, None, None, None, None, false)
            .await
            .unwrap();
        let integration = db::create_integration(
            &pool, "webhook", "webhook", "Inbox", "{}", true, "shared", "agent", &agent.id,
        )
        .await
        .unwrap();
        let (events, mut receiver) = tokio::sync::broadcast::channel(8);
        let mcp = crate::mcp::McpSupervisor::new(pool.clone(), Default::default());
        let by = IntegrationActor::Agent(agent.id.clone());
        assert!(matches!(
            attach(&pool, &agent.id, &integration.id, &events, &mcp, by.clone()).await,
            ToolResult::Success(_)
        ));
        let event = receiver.try_recv().unwrap();
        assert!(
            matches!(event, SystemEvent::IntegrationUpdated { id, agent_id, kind, fields_changed, by: IntegrationActor::Agent(actor) }
            if id == integration.id && agent_id == agent.id && kind == "webhook" && fields_changed == ["attachments"] && actor == agent.id)
        );
        assert!(matches!(
            attach(&pool, &agent.id, &integration.id, &events, &mcp, by).await,
            ToolResult::Success(_)
        ));
        assert!(receiver.try_recv().is_err());
    }
}
