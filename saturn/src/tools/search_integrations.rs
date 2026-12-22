//! `search_integrations` tool — discover attachable integrations, with
//! kind-specific summary fields per row. Scope filter (in the db layer):
//! only `scope='shared'` rows plus the agent's own creations are visible.

use super::{Args, ToolContext, ToolOut};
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

pub async fn exec(ctx: &ToolContext<'_>, args: &Value) -> ToolOut {
    let query = args.opt_str("query");
    let node_type = args.opt_str("node_type");
    let limit = args.opt_i64("limit").unwrap_or(10);
    let rows = db::search_integrations(ctx.pool, ctx.agent_id, query, node_type, limit)
        .await
        .map_err(|e| format!("Search failed: {e}"))?;
    let mut integrations = Vec::with_capacity(rows.len());
    for i in &rows {
        let mut entry = json!({
            "id": i.id,
            "title": i.title,
            "node_type": i.node_type,
            "kind": i.kind,
        });
        let field = |key: &str| i.config.get(key).cloned().unwrap_or(Value::Null);
        match i.kind.as_str() {
            "http" => {
                entry["tool_name"] = field("tool_name");
                entry["tool_description"] = field("tool_description");
            }
            "mcp" => {
                // `name` IS the `mcp_<name>_*` dispatch prefix
                entry["name"] = json!(i.title);
                entry["available_tools"] = i
                    .config
                    .get("available_tools")
                    .cloned()
                    .unwrap_or(json!([]));
                entry["status"] = field("status");
                entry["command"] = field("command");
            }
            "schedule" => {
                entry["cron"] = field("cron");
                entry["oneshot"] = i.config.get("oneshot").cloned().unwrap_or(json!(false));
                entry["next_fire_at"] = json!(i.next_fire_at);
            }
            // Webhook URLs are capability tokens, never surfaced.
            "webhook" => {
                entry["context_prefix"] = field("context_prefix");
                entry["last_received_at"] = field("last_received_at");
            }
            _ => {}
        }
        integrations.push(entry);
    }
    Ok(json!({
        "status": "success",
        "count": rows.len(),
        "integrations": integrations,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn rows_carry_kind_fields_and_never_a_webhook_url() {
        let pool = crate::test_support::pool().await;
        let agent = crate::test_support::agent(&pool, "searcher").await;
        let rig = crate::tools::test_rig::Rig::new(&pool);
        for (kind, title, config, extra) in [
            (
                "http",
                "http-row",
                json!({"tool_name": "t", "tool_description": "d", "url": "https://x"}),
                json!({"tool_name": "t", "tool_description": "d"}),
            ),
            (
                "mcp",
                "mcp-row",
                json!({"command": "npx", "status": "ready", "available_tools": ["a"]}),
                json!({"name": "mcp-row", "available_tools": ["a"], "status": "ready", "command": "npx"}),
            ),
            (
                "mcp",
                "mcp-bare",
                json!({}),
                json!({"name": "mcp-bare", "available_tools": [], "status": null, "command": null}),
            ),
            (
                "schedule",
                "schedule-row",
                json!({"cron": "0 * * * * *", "oneshot": true}),
                json!({"cron": "0 * * * * *", "oneshot": true, "next_fire_at": null}),
            ),
            (
                "schedule",
                "schedule-bare",
                json!({}),
                json!({"cron": null, "oneshot": false, "next_fire_at": null}),
            ),
            (
                "webhook",
                "webhook-row",
                json!({"context_prefix": "p", "last_received_at": 5, "url": "https://hook/secret"}),
                json!({"context_prefix": "p", "last_received_at": 5}),
            ),
            (
                "webhook",
                "webhook-bare",
                json!({"url": "https://hook/secret"}),
                json!({"context_prefix": null, "last_received_at": null}),
            ),
        ] {
            let row = db::create_integration(
                &pool,
                kind,
                kind,
                title,
                &config.to_string(),
                true,
                "shared",
                "agent",
                &agent.id,
            )
            .await
            .unwrap();
            let out = exec(&rig.ctx(&agent.id), &json!({"query": title}))
                .await
                .unwrap();
            let mut expected =
                json!({"id": row.id, "title": title, "node_type": kind, "kind": kind});
            expected
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            assert_eq!(out["count"], 1, "{title}");
            assert_eq!(out["integrations"][0], expected, "{title}");
        }
    }
}
