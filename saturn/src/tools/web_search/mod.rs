//! web_search tool - query the web for information.

pub mod exa;
pub mod resolve;
pub mod tavily;
pub mod types;

use super::{Args, ToolContext, ToolOut};
use genai::chat::Tool;
use serde::de::DeserializeOwned;
use serde_json::{json, Value};
use std::time::Duration;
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

pub async fn exec(ctx: &ToolContext<'_>, args: &Value) -> ToolOut {
    let query = args.req_str("query")?;
    let max_results = args
        .opt_u64("max_results")
        .map(|v| v as usize)
        .unwrap_or(ctx.config.web_search.max_results)
        .min(20);

    let ws = resolve::resolve(ctx.pool, ctx.credential_key, &ctx.config.web_search)
        .await
        .map_err(|e| format!("Failed to load web-search settings: {}", e))?;
    let (provider, api_key) = ws.active().ok_or(
        "Web search is not configured. Add a Tavily or Exa API key in Settings → Web Search \
         (or set SATURN_TOOLS__WEB_SEARCH__KEYS__<PROVIDER>).",
    )?;
    let request = SearchRequest {
        query: query.to_string(),
        max_results,
    };
    debug!(
        agent_id = %ctx.agent_id,
        query,
        max_results,
        provider = provider.as_str(),
        "web_search: searching"
    );
    let resp = provider
        .search(api_key, &request, &ctx.config.web_search)
        .await?;
    debug!(
        agent_id = %ctx.agent_id,
        query,
        result_count = resp.results.len(),
        "web_search: complete"
    );
    Ok(serde_json::to_value(resp)
        .unwrap_or_else(|e| json!({ "error": format!("Failed to serialize response: {}", e) })))
}

/// Sends a provider request and decodes its JSON response.
async fn fetch_json<R: DeserializeOwned>(
    request: reqwest::RequestBuilder,
    timeout_ms: u64,
    provider: &str,
) -> Result<R, String> {
    let response = request
        .timeout(Duration::from_millis(timeout_ms))
        .send()
        .await
        .map_err(|e| format!("Search failed: HTTP request failed: {}", e))?;
    let status = response.status();
    if !status.is_success() {
        let body_text = response
            .text()
            .await
            .unwrap_or_else(|_| "<unreadable>".into());
        return Err(format!(
            "Search failed: {provider} API error ({}): {}",
            status, body_text
        ));
    }
    response
        .json()
        .await
        .map_err(|e| format!("Search failed: Failed to parse response: {}", e))
}
