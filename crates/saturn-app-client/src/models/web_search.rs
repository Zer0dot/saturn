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
    fn deserializes_full_response() {
        let json = r#"{
            "providers": {
                "tavily": { "set": true, "removable": true },
                "exa": { "set": true, "removable": false }
            },
            "selected": "tavily"
        }"#;
        let s: WebSearchStatus = serde_json::from_str(json).unwrap();
        assert!(s.provider("tavily").set);
        assert!(s.provider("tavily").removable);
        assert!(s.provider("exa").set);
        assert!(!s.provider("exa").removable);
        assert_eq!(s.selected.as_deref(), Some("tavily"));
    }

    #[test]
    fn deserializes_null_selected_and_missing_fields() {
        // Forward-compat: absent providers default to unset, not a parse failure.
        let json = r#"{ "providers": {}, "selected": null }"#;
        let s: WebSearchStatus = serde_json::from_str(json).unwrap();
        assert!(!s.provider("tavily").set);
        assert!(!s.provider("exa").set);
        assert_eq!(s.selected, None);
    }

    #[test]
    fn unknown_provider_reads_unset() {
        let s = WebSearchStatus::default();
        assert!(!s.provider("bing").set);
        assert!(!s.provider("bing").removable);
    }
}
