//! search_agents tool - discover agents by title or role.

use super::{Args, ToolContext, ToolOut};
use crate::db;
use genai::chat::Tool;
use serde_json::{json, Value};

pub fn tool() -> Tool {
    Tool::new("search_agents")
        .with_description(
            "Search for other live agents by title or role. Excludes terminated agents and ephemeral forks.",
        )
        .with_schema(json!({
            "type": "object",
            "properties": {
                "query": {
                    "type": "string",
                    "description": "Search term to match against agent titles (substring match)"
                },
                "role": {
                    "type": "string",
                    "description": "Filter by exact role (e.g., 'researcher', 'validator')"
                },
                "limit": {
                    "type": "integer",
                    "description": "Maximum number of results (default 10)"
                }
            }
        }))
}

pub async fn exec(ctx: &ToolContext<'_>, args: &Value) -> ToolOut {
    let limit = args
        .opt_i64("limit")
        .unwrap_or(ctx.config.search_default_limit);
    let agents = db::search_agents(
        ctx.pool,
        args.opt_str("query"),
        args.opt_str("role"),
        Some(ctx.agent_id),
        limit,
    )
    .await
    .map_err(|e| format!("Search failed: {e}"))?;
    let agents: Vec<Value> = agents
        .iter()
        .map(|a| json!({"id": a.id, "title": a.title, "role": a.role, "status": a.status.as_str()}))
        .collect();
    Ok(json!({"status": "success", "count": agents.len(), "agents": agents}))
}
