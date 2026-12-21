use serde::Deserialize;

/// `GET /provider-keys` booleans, named after Saturn's `ProviderName`; `jev`
/// is the tool-approval scorer, not an LLM.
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
    fn get_set_round_trip_and_only_llm_keys_count() {
        let mut s = ProviderKeysSummary::default();
        for p in [
            "anthropic",
            "openai",
            "groq",
            "gemini",
            "cohere",
            "xai",
            "deepseek",
            "moonshot",
        ] {
            assert!(!s.get(p), "fresh summary should have {p} unset");
            s.set(p, true);
            assert!(s.get(p) && s.any_set(), "{p}");
            s.set(p, false);
            assert!(!s.get(p), "{p}");
        }
        s.set("not-a-provider", true);
        assert!(!s.get("not-a-provider"));
        s.set("jev", true);
        assert!(s.get("jev"));
        assert!(!s.any_set(), "jev and unknown providers are not LLM keys");
    }

    #[test]
    fn deserializes_with_absent_fields_defaulting_false() {
        let s: ProviderKeysSummary =
            serde_json::from_str(r#"{"anthropic": true, "openai": false, "moonshot": true}"#)
                .unwrap();
        assert!(s.anthropic && s.moonshot && !s.openai && !s.groq);
        assert!(s.any_set());
        let jev: ProviderKeysSummary = serde_json::from_str(r#"{"jev": true}"#).unwrap();
        assert!(jev.jev && !jev.any_set());
    }
}
