//! Tavily search provider.

use super::types::{SearchRequest, SearchResponse, SearchResult};
use crate::config::TavilyConfig;
use serde::{Deserialize, Serialize};
use std::time::Duration;

pub const API_URL: &str = "https://api.tavily.com/search";

#[derive(Serialize)]
struct TavilyRequest<'a> {
    query: &'a str,
    max_results: usize,
    include_answer: bool,
    search_depth: &'a str,
}

#[derive(Deserialize)]
struct TavilyResponse {
    query: String,
    results: Vec<TavilyResult>,
    answer: Option<String>,
}

#[derive(Deserialize)]
struct TavilyResult {
    title: String,
    url: String,
    content: String,
    score: Option<f64>,
}

/// Execute a search against a Tavily-compatible endpoint. `url` is the prod
/// API URL in production; tests pass a mock server's URL.
pub async fn search(
    api_key: &str,
    url: &str,
    request: &SearchRequest,
    cfg: &TavilyConfig,
    timeout_ms: u64,
) -> Result<SearchResponse, String> {
    let client = reqwest::Client::new();

    let body = TavilyRequest {
        query: &request.query,
        max_results: request.max_results,
        include_answer: cfg.include_answer,
        search_depth: &cfg.search_depth,
    };

    let response = client
        .post(url)
        .bearer_auth(api_key)
        .json(&body)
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
            "Search failed: Tavily API error ({}): {}",
            status, body_text
        ));
    }

    let tavily: TavilyResponse = response
        .json()
        .await
        .map_err(|e| format!("Search failed: Failed to parse response: {}", e))?;

    Ok(SearchResponse {
        query: tavily.query,
        results: tavily
            .results
            .into_iter()
            .map(|r| SearchResult {
                title: r.title,
                url: r.url,
                content: r.content,
                score: r.score,
            })
            .collect(),
        answer: tavily.answer,
    })
}
