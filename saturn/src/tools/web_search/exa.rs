//! Exa search provider. Auth is `x-api-key` (not bearer); result snippets are
//! opt-in via `contents.text: true` (without it results carry only title/url).

use super::fetch_json;
use super::types::{SearchRequest, SearchResponse, SearchResult};
use crate::config::ExaConfig;
use serde::{Deserialize, Serialize};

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
    let body = ExaRequest {
        query: &request.query,
        num_results: request.max_results,
        search_type: &cfg.search_type,
        contents: ExaContents {
            text: cfg.include_text,
        },
    };
    let post = reqwest::Client::new()
        .post(url)
        .header("x-api-key", api_key)
        .json(&body);
    let exa: ExaResponse = fetch_json(post, timeout_ms, "Exa").await?;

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
