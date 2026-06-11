//! `search_integrations` tool — discover existing integrations on the canvas
//! that the agent could attach to via `attach_integration`. Surfaces all four
//! kinds with kind-specific summary fields:
//! - **http**: `tool_name`, `tool_description`
//! - **mcp**: `name` (becomes the `mcp_<name>_*` prefix), `available_tools`
//!   (the catalog snapshotted at handshake), and `status` so the agent knows
//!   if the integration is `connected` (tools ready) vs `pending_credentials`
//!   / `error`
//! - **schedule** / **webhook**: kind-specific summary
//!
//! Scope filter (in `db::search_integrations`): the agent sees integrations
//! that are either explicitly `scope='shared'` or
//! `created_by_kind='agent' AND created_by_id=self`. Other agents'
//! self-only integrations are hidden.

use super::{ToolContext, ToolResult};
use crate::db;
use genai::chat::Tool;
use serde_json::{json, Value};

pub fn tool() -> Tool {
    Tool::new("search_integrations")
        .with_description(
            "Search for existing integrations you could attach to (via `attach_integration`). \
             Surfaces HTTP integrations (single tool each), MCP integrations (multi-tool catalog \
             via stdio MCP server), schedules (recurring triggers), and webhooks (inbound POST \
             triggers). For MCP integrations, `available_tools` lists what the server exposes; \
             attaching makes them callable as `mcp_<name>_<tool>` next turn. Scope-filtered: you \
             see integrations marked `shared` plus your own.",
        )
        .with_schema(json!({
            "type": "object",
            "properties": {
                "query": {
                    "type": "string",
                    "description": "Substring match against integration name"
                },
                "node_type": {
                    "type": "string",
                    "description": "Filter by kind: 'http' | 'mcp' | 'schedule' | 'webhook'"
                },
                "limit": {
                    "type": "integer",
                    "description": "Maximum number of results (default 10)"
                }
            }
        }))
}

pub async fn exec(ctx: &ToolContext<'_>, args: &Value) -> ToolResult {
    let query = args.get("query").and_then(|v| v.as_str());
    let node_type = args.get("node_type").and_then(|v| v.as_str());
    let limit = args.get("limit").and_then(|v| v.as_i64()).unwrap_or(10);

    match db::search_integrations(ctx.pool, ctx.agent_id, query, node_type, limit).await {
        Ok(rows) => ToolResult::Success(json!({
            "status": "success",
            "count": rows.len(),
            "integrations": rows.iter().map(|i| {
                let mut entry = json!({
                    "id": i.id,
                    "title": i.title,
                    "node_type": i.node_type,
                    "kind": i.kind,
                });
                let obj = entry.as_object_mut().unwrap();
                match i.kind.as_str() {
                    "http" => {
                        obj.insert(
                            "tool_name".into(),
                            i.config.get("tool_name").cloned().unwrap_or(Value::Null),
                        );
                        obj.insert(
                            "tool_description".into(),
                            i.config.get("tool_description").cloned().unwrap_or(Value::Null),
                        );
                    }
                    "mcp" => {
                        // The `name` IS the dispatch prefix — surface it
                        // explicitly so the agent doesn't have to guess.
                        let available = i
                            .config
                            .get("available_tools")
                            .cloned()
                            .unwrap_or(Value::Array(vec![]));
                        obj.insert("name".into(), Value::String(i.title.clone()));
                        obj.insert("available_tools".into(), available);
                        obj.insert(
                            "status".into(),
                            i.config.get("status").cloned().unwrap_or(Value::Null),
                        );
                        obj.insert(
                            "command".into(),
                            i.config.get("command").cloned().unwrap_or(Value::Null),
                        );
                    }
                    "schedule" => {
                        obj.insert(
                            "cron".into(),
                            i.config.get("cron").cloned().unwrap_or(Value::Null),
                        );
                        obj.insert(
                            "oneshot".into(),
                            i.config.get("oneshot").cloned().unwrap_or(Value::Bool(false)),
                        );
                        obj.insert(
                            "next_fire_at".into(),
                            json!(i.next_fire_at),
                        );
                    }
                    "webhook" => {
                        obj.insert(
                            "context_prefix".into(),
                            i.config.get("context_prefix").cloned().unwrap_or(Value::Null),
                        );
                        obj.insert(
                            "last_received_at".into(),
                            i.config.get("last_received_at").cloned().unwrap_or(Value::Null),
                        );
                        // Note: webhook URLs are NOT surfaced in search — they're
                        // capability tokens. Only the original creator should see
                        // them. Attaching to a webhook just adds you to its fanout.
                    }
                    _ => {}
                }
                entry
            }).collect::<Vec<_>>()
        })),
        Err(e) => ToolResult::Error(format!("Search failed: {}", e)),
    }
}
