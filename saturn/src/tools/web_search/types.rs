//! Provider-agnostic types + dispatch for web search.
//!
//! Adding a new provider means: (a) a module with a `search(...)` fn that
//! returns a `SearchResponse`, (b) a new variant in `SearchProvider`, (c) a
//! `from_str` arm. No hand-rolled dispatch elsewhere.

use serde::Serialize;

/// Supported search providers.
#[derive(Debug, Clone, Copy)]
pub enum SearchProvider {
    Tavily,
    Exa,
}

impl std::str::FromStr for SearchProvider {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "tavily" => Ok(Self::Tavily),
            "exa" => Ok(Self::Exa),
            other => Err(format!(
                "Unknown search provider '{}'. Supported: tavily, exa",
                other
            )),
        }
    }
}

impl SearchProvider {
    /// Execute a search against this provider's production endpoint with the
    /// configured tuning parameters.
    pub async fn search(
        &self,
        api_key: &str,
        request: &SearchRequest,
        cfg: &crate::config::WebSearchConfig,
    ) -> Result<SearchResponse, String> {
        match self {
            Self::Tavily => {
                super::tavily::search(
                    api_key,
                    super::tavily::API_URL,
                    request,
                    &cfg.tavily,
                    cfg.timeout_ms,
                )
                .await
            }
            Self::Exa => {
                super::exa::search(
                    api_key,
                    super::exa::API_URL,
                    request,
                    &cfg.exa,
                    cfg.timeout_ms,
                )
                .await
            }
        }
    }
}

/// Provider-agnostic search request.
pub struct SearchRequest {
    pub query: String,
    pub max_results: usize,
}

/// Provider-agnostic search response.
#[derive(Serialize, Debug)]
pub struct SearchResponse {
    pub query: String,
    pub results: Vec<SearchResult>,
    pub answer: Option<String>,
}

/// A single search result.
#[derive(Serialize, Debug)]
pub struct SearchResult {
    pub title: String,
    pub url: String,
    pub content: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub score: Option<f64>,
}
