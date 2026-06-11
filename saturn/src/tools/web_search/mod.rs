//! web_search tool - query the web for information.

pub mod exa;
pub mod tavily;
pub mod types;

use super::{ToolContext, ToolResult};
use genai::chat::Tool;
use serde_json::{json, Value};
use std::str::FromStr;
use tracing::debug;
use types::{SearchProvider, SearchRequest};

pub fn tool() -> Tool {
    // Name is deliberately NOT "web_search": genai's Anthropic adapter
    // special-cases that exact name as its native web-search builtin, stamping
    // `type: web_search_20250305` and dropping the input_schema — which strict
    // providers (MiniMax via OpenCode) reject with error 2013, and which on
    // real Claude silently routes to Anthropic's native search instead of this
    // handler. `tests/tool_schemas.rs` locks the no-collision invariant.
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

    let provider = match SearchProvider::from_str(&ctx.config.web_search.provider) {
        Ok(p) => p,
        Err(e) => return ToolResult::Error(e),
    };

    let api_key = match ctx.config.web_search.resolved_key() {
        Some(key) if !key.is_empty() => key.to_string(),
        _ => {
            return ToolResult::Error(format!(
                "Web search API key for provider '{0}' not configured. Set SATURN_TOOLS__WEB_SEARCH__KEYS__{1}=<key> (env var name is uppercased).",
                ctx.config.web_search.provider,
                ctx.config.web_search.provider.to_uppercase(),
            ));
        }
    };

    let request = SearchRequest {
        query: query.to_string(),
        max_results,
    };

    debug!(
        agent_id = %ctx.agent_id,
        query = %query,
        max_results = %max_results,
        provider = %ctx.config.web_search.provider,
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
