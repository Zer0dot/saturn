//! Tavily search provider.

use super::fetch_json;
use super::types::{SearchRequest, SearchResponse, SearchResult};
use crate::config::TavilyConfig;
use serde::{Deserialize, Serialize};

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

/// Search a Tavily-compatible endpoint; tests pass a mock server's `url`.
pub async fn search(
    api_key: &str,
    url: &str,
    request: &SearchRequest,
    cfg: &TavilyConfig,
    timeout_ms: u64,
) -> Result<SearchResponse, String> {
    let body = TavilyRequest {
        query: &request.query,
        max_results: request.max_results,
        include_answer: cfg.include_answer,
        search_depth: &cfg.search_depth,
    };
    let post = reqwest::Client::new()
        .post(url)
        .bearer_auth(api_key)
        .json(&body);
    let tavily: TavilyResponse = fetch_json(post, timeout_ms, "Tavily").await?;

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
