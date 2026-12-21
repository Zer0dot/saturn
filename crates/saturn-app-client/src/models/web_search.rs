use serde::Deserialize;

/// One provider's entry in `GET /web-search` — booleans only, never the key.
/// `set` = a key exists (DB or server config); `removable` = a DB row exists.
#[derive(Debug, Clone, Copy, Default, PartialEq, Deserialize)]
pub struct WebSearchProviderStatus {
    #[serde(default)]
    pub set: bool,
    #[serde(default)]
    pub removable: bool,
}

/// Strict provider list, mirroring the runtime's `SearchProvider` enum.
#[derive(Debug, Clone, Copy, Default, PartialEq, Deserialize)]
pub struct WebSearchProviders {
    #[serde(default)]
    pub tavily: WebSearchProviderStatus,
    #[serde(default)]
    pub exa: WebSearchProviderStatus,
}

/// `GET /web-search` response: per-provider key status + effective selection
/// (`None` when no provider has a key).
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct WebSearchStatus {
    #[serde(default)]
    pub providers: WebSearchProviders,
    #[serde(default)]
    pub selected: Option<String>,
}

impl WebSearchStatus {
    pub fn provider(&self, id: &str) -> WebSearchProviderStatus {
        match id {
            "tavily" => self.providers.tavily,
            "exa" => self.providers.exa,
            _ => WebSearchProviderStatus::default(),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct WebSearchState {
    pub status: WebSearchStatus,
    pub loaded: bool,
    /// In-flight mutation count; the SSE handler skips its refetch while > 0.
    pub pending: u32,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deserializes_status_and_defaults_missing_or_unknown_providers() {
        let json = r#"{
            "providers": {
                "tavily": { "set": true, "removable": true },
                "exa": { "set": true, "removable": false }
            },
            "selected": "tavily"
        }"#;
        let s: WebSearchStatus = serde_json::from_str(json).unwrap();
        let status = |set, removable| WebSearchProviderStatus { set, removable };
        assert_eq!(s.provider("tavily"), status(true, true));
        assert_eq!(s.provider("exa"), status(true, false));
        assert_eq!(s.provider("bing"), status(false, false));
        assert_eq!(s.selected.as_deref(), Some("tavily"));
        let empty: WebSearchStatus =
            serde_json::from_str(r#"{ "providers": {}, "selected": null }"#).unwrap();
        assert_eq!(empty, WebSearchStatus::default());
    }
}
