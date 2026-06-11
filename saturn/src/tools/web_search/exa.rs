//! Exa search provider.
//!
//! Exa is a neural/keyword search API. Auth is `x-api-key` (not bearer). Result
//! snippets are OPT-IN via `contents.text: true`; without that flag, results
//! carry only `title`/`url`. Exa exposes a separate `/answer` endpoint for
//! AI-generated summaries; we don't hit it here — agents still get per-result
//! text which is sufficient for research. Adding `/answer` is a future
//! enhancement if agents start asking for summaries from Exa.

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
    // Exa occasionally returns null titles for pages without a <title> tag.
    title: Option<String>,
    url: String,
    // Present only because we asked for it via `contents.text: true`.
    text: Option<String>,
    score: Option<f64>,
}

/// Execute a search against an Exa-compatible endpoint. `url` is the prod API
/// URL in production; tests pass a mock server's URL.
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
