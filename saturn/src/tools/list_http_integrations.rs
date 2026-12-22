//! `list_http_integrations` agent tool.
//!
//! Lists HTTP integrations visible to the caller (created or attached);
//! read-only, used to find the right `integration_id` for updates/deletes.

use super::{integration_auth::visible_integrations, Args, ToolContext, ToolOut};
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

pub async fn exec(ctx: &ToolContext<'_>, args: &Value) -> ToolOut {
    let integrations = visible_integrations(ctx, "http", args).await?;
    let ids: Vec<String> = integrations.iter().map(|(i, _)| i.id.clone()).collect();
    let mut agents_by_integration = crate::db::list_agents_for_integrations(ctx.pool, &ids)
        .await
        .unwrap_or_default();

    let mut out = Vec::with_capacity(integrations.len());
    for (i, is_creator) in &integrations {
        let text = |key| i.config.opt_str(key).unwrap_or_default();
        out.push(json!({
            "integration_id": i.id,
            "name": i.title,
            "url": text("url"),
            "method": text("method"),
            "tool_name": text("tool_name"),
            "tool_description": text("tool_description"),
            "auth_kind": text("auth_kind"),
            "credential_status": text("credential_status"),
            "target_agent_ids": agents_by_integration.remove(&i.id).unwrap_or_default(),
            "is_creator": is_creator,
            "response_mode": i.config.get("response_mode").cloned().unwrap_or(json!("inline")),
            "max_response_bytes": i.config.get("max_response_bytes").cloned().unwrap_or(json!(2097152)),
            "artifact_owner_id": i.config.get("artifact_owner_id"),
        }));
    }

    Ok(json!({
        "integrations": out,
        "count": out.len(),
    }))
}
