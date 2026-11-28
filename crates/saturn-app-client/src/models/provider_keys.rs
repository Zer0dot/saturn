use serde::Deserialize;

/// `GET /provider-keys` response — booleans only, never the captured bytes.
/// Fields named to match Saturn's `ProviderName` enum: eight LLM providers
/// plus `jev`, the auto-mode tool-approval scorer.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct ProviderKeysSummary {
    #[serde(default)]
    pub anthropic: bool,
    #[serde(default)]
    pub openai: bool,
    #[serde(default)]
    pub groq: bool,
    #[serde(default)]
    pub gemini: bool,
    #[serde(default)]
    pub cohere: bool,
    #[serde(default)]
    pub xai: bool,
    #[serde(default)]
    pub deepseek: bool,
    #[serde(default)]
    pub moonshot: bool,
    /// Not an LLM: never counts toward `any_set`.
    #[serde(default)]
    pub jev: bool,
}

impl ProviderKeysSummary {
    pub fn any_set(&self) -> bool {
        self.anthropic
            || self.openai
            || self.groq
            || self.gemini
            || self.cohere
            || self.xai
            || self.deepseek
            || self.moonshot
    }

    pub fn get(&self, provider: &str) -> bool {
        match provider {
            "anthropic" => self.anthropic,
            "openai" => self.openai,
            "groq" => self.groq,
            "gemini" => self.gemini,
            "cohere" => self.cohere,
            "xai" => self.xai,
            "deepseek" => self.deepseek,
            "moonshot" => self.moonshot,
            "jev" => self.jev,
            _ => false,
        }
    }

    pub fn set(&mut self, provider: &str, value: bool) {
        match provider {
            "anthropic" => self.anthropic = value,
            "openai" => self.openai = value,
            "groq" => self.groq = value,
            "gemini" => self.gemini = value,
            "cohere" => self.cohere = value,
            "xai" => self.xai = value,
            "deepseek" => self.deepseek = value,
            "moonshot" => self.moonshot = value,
            "jev" => self.jev = value,
            _ => {}
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ProviderKeysState {
    pub summary: ProviderKeysSummary,
    pub loaded: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn get_set_round_trip_for_all_eight() {
        let mut s = ProviderKeysSummary::default();
        let providers = [
            "anthropic",
            "openai",
            "groq",
            "gemini",
            "cohere",
            "xai",
            "deepseek",
            "moonshot",
        ];
        for p in providers {
            assert!(!s.get(p), "fresh summary should have {p} unset");
            s.set(p, true);
            assert!(s.get(p), "after set({p}, true), get({p}) should be true");
            assert!(s.any_set(), "any_set should be true after setting {p}");
            s.set(p, false);
            assert!(!s.get(p), "after set({p}, false), get({p}) should be false");
        }
    }

    #[test]
    fn jev_key_does_not_count_as_an_llm_key() {
        let mut s = ProviderKeysSummary::default();
        s.set("jev", true);
        assert!(s.get("jev"));
        assert!(!s.any_set());
        let parsed: ProviderKeysSummary = serde_json::from_str(r#"{"jev": true}"#).unwrap();
        assert!(parsed.jev && !parsed.any_set());
    }

    #[test]
    fn unknown_provider_is_inert() {
        let mut s = ProviderKeysSummary::default();
        assert!(!s.get("not-a-provider"));
        s.set("not-a-provider", true); // silently ignored, no panic
        assert!(!s.any_set());
    }

    #[test]
    fn deserializes_8_field_response() {
        // Locks the wire shape — Saturn returns exactly these 8 fields.
        let json = r#"{
            "anthropic": true,
            "openai": false,
            "groq": false,
            "gemini": false,
            "cohere": false,
            "xai": false,
            "deepseek": false,
            "moonshot": true
        }"#;
        let s: ProviderKeysSummary = serde_json::from_str(json).unwrap();
        assert!(s.anthropic);
        assert!(s.moonshot);
        assert!(!s.openai);
        assert!(s.any_set());
    }

    #[test]
    fn deserializes_missing_fields_via_default() {
        // Forward-compat: absent fields default to false, not a parse failure.
        let json = r#"{"anthropic": true}"#;
        let s: ProviderKeysSummary = serde_json::from_str(json).unwrap();
        assert!(s.anthropic);
        assert!(!s.moonshot);
    }
}
