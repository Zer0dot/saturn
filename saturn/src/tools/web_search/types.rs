//! Provider-agnostic types + dispatch for web search. New provider = module
//! with a `search()` fn, a `SearchProvider` variant, and arms in `from_str`,
//! `as_str`, and `all()` (whose order sets the default-selection preference).

use serde::Serialize;

/// Supported search providers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchProvider {
    Tavily,
    Exa,
}

impl SearchProvider {
    /// Lowercase canonical name: credentials suffix, settings value, wire field.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Tavily => "tavily",
            Self::Exa => "exa",
        }
    }

    /// Every provider, in selector order — the default is the first with a key.
    pub fn all() -> &'static [SearchProvider] {
        &[Self::Tavily, Self::Exa]
    }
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
    /// Search this provider's production endpoint with configured tuning.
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
