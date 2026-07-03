//! Exa search provider. Auth is `x-api-key` (not bearer); result snippets are
//! opt-in via `contents.text: true` (without it results carry only title/url).

use super::types::{SearchRequest, SearchResponse, SearchResult};
use crate::config::ExaConfig;
use serde::{Deserialize, Serialize};
use std::time::Duration;

pub const API_URL: &str = "https://api.exa.ai/search";

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ExaRequest<'a> {
    query: &'a str,
    num_results: usize,
    #[serde(rename = "type")]
    search_type: &'a str,
    contents: ExaContents,
}

#[derive(Serialize)]
struct ExaContents {
    text: bool,
}

#[derive(Deserialize)]
struct ExaResponse {
    results: Vec<ExaResult>,
}

#[derive(Deserialize)]
struct ExaResult {
    // Null for pages without a <title> tag.
    title: Option<String>,
    url: String,
    // Present only when requested via `contents.text: true`.
    text: Option<String>,
    score: Option<f64>,
}

/// Search an Exa-compatible endpoint; tests pass a mock server's `url`.
pub async fn search(
    api_key: &str,
    url: &str,
    request: &SearchRequest,
    cfg: &ExaConfig,
    timeout_ms: u64,
) -> Result<SearchResponse, String> {
    let client = reqwest::Client::new();

    let body = ExaRequest {
        query: &request.query,
        num_results: request.max_results,
        search_type: &cfg.search_type,
        contents: ExaContents {
            text: cfg.include_text,
        },
    };

    let response = client
        .post(url)
        .header("x-api-key", api_key)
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
            "Search failed: Exa API error ({}): {}",
            status, body_text
        ));
    }

    let exa: ExaResponse = response
        .json()
        .await
        .map_err(|e| format!("Search failed: Failed to parse response: {}", e))?;

    Ok(SearchResponse {
        query: request.query.clone(),
        results: exa
            .results
            .into_iter()
            .map(|r| SearchResult {
                title: r.title.unwrap_or_default(),
                url: r.url,
                content: r.text.unwrap_or_default(),
                score: r.score,
            })
            .collect(),
        answer: None,
    })
}
