//! `list_http_integrations` agent tool.
//!
//! Lists HTTP integrations visible to the caller (created or attached);
//! read-only, used to find the right `integration_id` for updates/deletes.

use super::{ToolContext, ToolResult};
use crate::db;
use genai::chat::Tool;
use serde_json::{json, Value};

pub fn tool() -> Tool {
    Tool::new("list_http_integrations")
        .with_description(
            "List HTTP integrations visible to you — both ones you created and ones \
             you're currently attached to. Use this before calling update_http_integration / \
             delete_http_integration to find the right integration_id, or to audit which HTTP \
             tools are wired to you. Read-only.",
        )
        .with_schema(json!({
            "type": "object",
            "properties": {
                "creator_only": {
                    "type": "boolean",
                    "description": "If true, return only HTTP integrations you created. Default false (also includes integrations others created that you're attached to)."
                }
            },
            "additionalProperties": false
        }))
}

pub async fn exec(ctx: &ToolContext<'_>, args: &Value) -> ToolResult {
    let creator_only = args
        .get("creator_only")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    let integrations = match db::list_integrations_of_kind_visible_to_agent(
        ctx.pool,
        "http",
        ctx.agent_id,
    )
    .await
    {
        Ok(s) => s,
        Err(e) => return ToolResult::Error(format!("DB error: {}", e)),
    };

    let ids: Vec<String> = integrations.iter().map(|i| i.id.clone()).collect();
    let mut agents_by_integration = db::list_agents_for_integrations(ctx.pool, &ids)
        .await
        .unwrap_or_default();

    let mut out = Vec::with_capacity(integrations.len());
    for i in &integrations {
        let is_creator = i.created_by_kind == "agent" && i.created_by_id == ctx.agent_id;
        if creator_only && !is_creator {
            continue;
        }

        let target_agent_ids = agents_by_integration.remove(&i.id).unwrap_or_default();

        let url = i
            .config
            .get("url")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let method = i
            .config
            .get("method")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let tool_name = i
            .config
            .get("tool_name")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let tool_description = i
            .config
            .get("tool_description")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let auth_kind = i
            .config
            .get("auth_kind")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let credential_status = i
            .config
            .get("credential_status")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();

        out.push(json!({
            "integration_id": i.id,
            "name": i.title,
            "url": url,
            "method": method,
            "tool_name": tool_name,
            "tool_description": tool_description,
            "auth_kind": auth_kind,
            "credential_status": credential_status,
            "target_agent_ids": target_agent_ids,
            "is_creator": is_creator,
            "response_mode": i.config.get("response_mode").cloned().unwrap_or(json!("inline")),
            "max_response_bytes": i.config.get("max_response_bytes").cloned().unwrap_or(json!(2097152)),
            "artifact_owner_id": i.config.get("artifact_owner_id"),
        }));
    }

    ToolResult::Success(json!({
        "integrations": out,
        "count": out.len(),
    }))
}
