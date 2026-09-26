//! search_agents tool - discover agents by title or role.

use super::{ToolContext, ToolResult};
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

pub async fn exec(ctx: &ToolContext<'_>, args: &Value) -> ToolResult {
    let query = args.get("query").and_then(|v| v.as_str());
    let role = args.get("role").and_then(|v| v.as_str());
    let limit = args
        .get("limit")
        .and_then(|v| v.as_i64())
        .unwrap_or(ctx.config.search_default_limit);

    match db::search_agents(ctx.pool, query, role, Some(ctx.agent_id), limit).await {
        Ok(agents) => ToolResult::Success(json!({
            "status": "success",
            "count": agents.len(),
            "agents": agents.iter().map(|a| json!({
                "id": a.id,
                "title": a.title,
                "role": a.role,
                "status": a.status.as_str()
            })).collect::<Vec<_>>()
        })),
        Err(e) => ToolResult::Error(format!("Search failed: {}", e)),
    }
}
