//! BYOK provider API keys: in-memory store loaded from `credentials`
//! (sentinel `system` user), updated via POST/DELETE /api/v1/provider-keys,
//! read on every LLM dispatch by `build_service_target_resolver`.

use genai::adapter::AdapterKind;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// Providers the BYOK UI manages, mostly 1:1 with a genai `AdapterKind`.
/// `Moonshot` never maps there (would steal real-OpenAI dispatches) — it
/// routes via `byok_provider`. `Jev` is not an LLM: it scores auto-mode tool
/// approvals and dispatches no models. New variants must also join `all()`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ProviderName {
    Anthropic,
    OpenAI,
    Groq,
    Gemini,
    Cohere,
    Xai,
    DeepSeek,
    Moonshot,
    Jev,
}

impl ProviderName {
    /// Lowercase canonical name: the `credentials.name` value and the
    /// provider-keys API wire field.
    pub fn as_str(&self) -> &'static str {
        match self {
            ProviderName::Anthropic => "anthropic",
            ProviderName::OpenAI => "openai",
            ProviderName::Groq => "groq",
            ProviderName::Gemini => "gemini",
            ProviderName::Cohere => "cohere",
            ProviderName::Xai => "xai",
            ProviderName::DeepSeek => "deepseek",
            ProviderName::Moonshot => "moonshot",
            ProviderName::Jev => "jev",
        }
    }

    /// Parse the wire-shape name; `None` on unknown (handlers 400, loader warns).
    pub fn parse(s: &str) -> Option<Self> {
        Self::all().iter().copied().find(|p| p.as_str() == s)
    }

    /// `None` for unsupported adapters (e.g. Ollama) and never Moonshot.
    pub fn from_adapter_kind(kind: AdapterKind) -> Option<Self> {
        match kind {
            AdapterKind::Anthropic => Some(ProviderName::Anthropic),
            // Chat Completions and Responses share the same API key.
            AdapterKind::OpenAI | AdapterKind::OpenAIResp => Some(ProviderName::OpenAI),
            AdapterKind::Groq => Some(ProviderName::Groq),
            AdapterKind::Gemini => Some(ProviderName::Gemini),
            AdapterKind::Cohere => Some(ProviderName::Cohere),
            AdapterKind::Xai => Some(ProviderName::Xai),
            AdapterKind::DeepSeek => Some(ProviderName::DeepSeek),
            _ => None,
        }
    }

    /// Every variant, in declaration order.
    pub fn all() -> &'static [ProviderName] {
        &[
            ProviderName::Anthropic,
            ProviderName::OpenAI,
            ProviderName::Groq,
            ProviderName::Gemini,
            ProviderName::Cohere,
            ProviderName::Xai,
            ProviderName::DeepSeek,
            ProviderName::Moonshot,
            ProviderName::Jev,
        ]
    }
}

/// Captured BYOK key values.
#[derive(Default, Clone)]
pub struct ProviderKeys(HashMap<ProviderName, String>);

impl ProviderKeys {
    pub fn empty() -> Self {
        Self::default()
    }

    pub fn get(&self, provider: ProviderName) -> Option<&str> {
        self.0.get(&provider).map(String::as_str)
    }

    pub fn set(&mut self, provider: ProviderName, value: String) {
        self.0.insert(provider, value);
    }

    pub fn remove(&mut self, provider: ProviderName) {
        self.0.remove(&provider);
    }

    /// `{provider: is_set}` for GET /api/v1/provider-keys; never the raw value.
    pub fn status_summary(&self) -> HashMap<&'static str, bool> {
        ProviderName::all()
            .iter()
            .map(|p| (p.as_str(), self.get(*p).is_some()))
            .collect()
    }
}

/// Prints set/unset per provider, never the value.
impl std::fmt::Debug for ProviderKeys {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut dbg = f.debug_struct("ProviderKeys");
        for p in ProviderName::all() {
            let state = if self.get(*p).is_some() {
                "set"
            } else {
                "unset"
            };
            dbg.field(p.as_str(), &state);
        }
        dbg.finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_names_are_pinned_and_unknown_names_are_rejected() {
        let names = [
            ("anthropic", ProviderName::Anthropic),
            ("openai", ProviderName::OpenAI),
            ("groq", ProviderName::Groq),
            ("gemini", ProviderName::Gemini),
            ("cohere", ProviderName::Cohere),
            ("xai", ProviderName::Xai),
            ("deepseek", ProviderName::DeepSeek),
            ("moonshot", ProviderName::Moonshot),
            ("jev", ProviderName::Jev),
        ];
        for (name, provider) in names {
            assert_eq!(provider.as_str(), name);
            assert_eq!(ProviderName::parse(name), Some(provider));
            let config_value: ProviderName =
                serde_json::from_value(serde_json::json!(name)).unwrap();
            assert_eq!(config_value, provider);
        }
        assert_eq!(ProviderName::all(), names.map(|(_, provider)| provider));
        for bad in ["bogus", "", "Anthropic"] {
            assert_eq!(ProviderName::parse(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn provider_name_from_adapter_kind_covers_built_ins() {
        for (kind, want) in [
            (AdapterKind::Anthropic, Some(ProviderName::Anthropic)),
            (AdapterKind::OpenAI, Some(ProviderName::OpenAI)),
            (AdapterKind::OpenAIResp, Some(ProviderName::OpenAI)),
            (AdapterKind::Ollama, None),
        ] {
            assert_eq!(ProviderName::from_adapter_kind(kind), want, "{kind:?}");
        }
    }

    #[test]
    fn slots_are_independent_and_debug_never_leaks_values() {
        let mut keys = ProviderKeys::empty();
        keys.set(ProviderName::Anthropic, "sk-secret-do-not-leak".into());
        keys.set(ProviderName::OpenAI, "sk-openai-also-secret".into());
        keys.set(ProviderName::Groq, "k".into());
        keys.remove(ProviderName::Groq);
        assert_eq!(
            keys.get(ProviderName::OpenAI),
            Some("sk-openai-also-secret")
        );
        assert!(keys.get(ProviderName::Groq).is_none());

        let dbg = format!("{:?}", keys);
        assert!(!dbg.contains("sk-secret-do-not-leak"), "{dbg}");
        assert!(!dbg.contains("sk-openai-also-secret"), "{dbg}");
        assert!(dbg.contains("anthropic") && dbg.contains("set") && dbg.contains("unset"));

        let summary = keys.status_summary();
        assert_eq!(summary.get("anthropic"), Some(&true));
        assert_eq!(summary.get("groq"), Some(&false));
        assert_eq!(summary.get("deepseek"), Some(&false));
        assert_eq!(summary.len(), ProviderName::all().len());
    }
}
