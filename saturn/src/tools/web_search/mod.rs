//! web_search tool - query the web for information.

pub mod exa;
pub mod resolve;
pub mod tavily;
pub mod types;

use super::{ToolContext, ToolResult};
use genai::chat::Tool;
use serde_json::{json, Value};
use tracing::debug;
use types::SearchRequest;

pub fn tool() -> Tool {
    // Deliberately NOT "web_search": genai's Anthropic adapter treats that
    // name as its native builtin (drops schema, bypasses this handler), and
    // other providers hard-reject the stamped type. `tool_schemas.rs` pins this.
    Tool::new("search_web")
        .with_description(
            "Search the web for information. Returns a list of results with titles, \
             URLs, and content snippets, plus an AI-generated summary when available.",
        )
        .with_schema(json!({
            "type": "object",
            "properties": {
                "query": {
                    "type": "string",
                    "description": "The search query"
                },
                "max_results": {
                    "type": "integer",
                    "description": "Maximum number of results to return (default: 5, max: 20)"
                }
            },
            "required": ["query"]
        }))
}

pub async fn exec(ctx: &ToolContext<'_>, args: &Value) -> ToolResult {
    let Some(query) = args.get("query").and_then(|v| v.as_str()) else {
        return ToolResult::Error("Missing 'query'".into());
    };

    let max_results = args
        .get("max_results")
        .and_then(|v| v.as_u64())
        .map(|v| v as usize)
        .unwrap_or(ctx.config.web_search.max_results)
        .min(20);

    let ws = match resolve::resolve(ctx.pool, ctx.credential_key, &ctx.config.web_search).await {
        Ok(ws) => ws,
        Err(e) => return ToolResult::Error(format!("Failed to load web-search settings: {}", e)),
    };
    let Some((provider, api_key)) = ws.active() else {
        return ToolResult::Error(
            "Web search is not configured. Add a Tavily or Exa API key in Settings → Web Search \
             (or set SATURN_TOOLS__WEB_SEARCH__KEYS__<PROVIDER>)."
                .into(),
        );
    };
    let api_key = api_key.to_string();

    let request = SearchRequest {
        query: query.to_string(),
        max_results,
    };

    debug!(
        agent_id = %ctx.agent_id,
        query = %query,
        max_results = %max_results,
        provider = %provider.as_str(),
        "web_search: searching"
    );

    let response = provider
        .search(&api_key, &request, &ctx.config.web_search)
        .await;

    match response {
        Ok(resp) => {
            debug!(
                agent_id = %ctx.agent_id,
                query = %query,
                result_count = %resp.results.len(),
                "web_search: complete"
            );
            ToolResult::Success(serde_json::to_value(resp).unwrap_or_else(
                |e| json!({ "error": format!("Failed to serialize response: {}", e) }),
            ))
        }
        Err(e) => ToolResult::Error(e),
    }
}
