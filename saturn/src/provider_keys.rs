//! BYOK provider API keys: in-memory store loaded from `credentials`
//! (sentinel `system` user), updated via POST/DELETE /api/v1/provider-keys,
//! read on every LLM dispatch by `build_service_target_resolver`.
//!
//! Typed enum (not `HashMap<String,String>`) so rustc's exhaustive match
//! catches any new variant missing a downstream case.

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
        match s {
            "anthropic" => Some(ProviderName::Anthropic),
            "openai" => Some(ProviderName::OpenAI),
            "groq" => Some(ProviderName::Groq),
            "gemini" => Some(ProviderName::Gemini),
            "cohere" => Some(ProviderName::Cohere),
            "xai" => Some(ProviderName::Xai),
            "deepseek" => Some(ProviderName::DeepSeek),
            "moonshot" => Some(ProviderName::Moonshot),
            "jev" => Some(ProviderName::Jev),
            _ => None,
        }
    }

    /// Maps a genai `AdapterKind` to its `ProviderName`; `None` for unsupported
    /// adapters (e.g. Ollama). No arm for Moonshot — it routes via
    /// `ModelConfig.byok_provider` first.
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

    /// Iterate every variant; extends `status_summary`'s shape automatically.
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

/// In-memory captured BYOK key values; wrapped in `Arc<RwLock<…>>` at the
/// app layer, read every dispatch, written rarely on operator POST/DELETE.
#[derive(Default, Clone)]
pub struct ProviderKeys {
    anthropic: Option<String>,
    openai: Option<String>,
    groq: Option<String>,
    gemini: Option<String>,
    cohere: Option<String>,
    xai: Option<String>,
    deepseek: Option<String>,
    moonshot: Option<String>,
    jev: Option<String>,
}

impl ProviderKeys {
    /// Empty store. All providers report `None`.
    pub fn empty() -> Self {
        Self::default()
    }

    /// Read the captured value for `provider`. Returns `None` if unset.
    pub fn get(&self, provider: ProviderName) -> Option<&str> {
        match provider {
            ProviderName::Anthropic => self.anthropic.as_deref(),
            ProviderName::OpenAI => self.openai.as_deref(),
            ProviderName::Groq => self.groq.as_deref(),
            ProviderName::Gemini => self.gemini.as_deref(),
            ProviderName::Cohere => self.cohere.as_deref(),
            ProviderName::Xai => self.xai.as_deref(),
            ProviderName::DeepSeek => self.deepseek.as_deref(),
            ProviderName::Moonshot => self.moonshot.as_deref(),
            ProviderName::Jev => self.jev.as_deref(),
        }
    }

    /// Look up by adapter kind; `None` if unmapped (e.g. Ollama).
    pub fn get_by_adapter(&self, kind: AdapterKind) -> Option<&str> {
        ProviderName::from_adapter_kind(kind).and_then(|p| self.get(p))
    }

    pub fn set(&mut self, provider: ProviderName, value: String) {
        match provider {
            ProviderName::Anthropic => self.anthropic = Some(value),
            ProviderName::OpenAI => self.openai = Some(value),
            ProviderName::Groq => self.groq = Some(value),
            ProviderName::Gemini => self.gemini = Some(value),
            ProviderName::Cohere => self.cohere = Some(value),
            ProviderName::Xai => self.xai = Some(value),
            ProviderName::DeepSeek => self.deepseek = Some(value),
            ProviderName::Moonshot => self.moonshot = Some(value),
            ProviderName::Jev => self.jev = Some(value),
        }
    }

    pub fn remove(&mut self, provider: ProviderName) {
        match provider {
            ProviderName::Anthropic => self.anthropic = None,
            ProviderName::OpenAI => self.openai = None,
            ProviderName::Groq => self.groq = None,
            ProviderName::Gemini => self.gemini = None,
            ProviderName::Cohere => self.cohere = None,
            ProviderName::Xai => self.xai = None,
            ProviderName::DeepSeek => self.deepseek = None,
            ProviderName::Moonshot => self.moonshot = None,
            ProviderName::Jev => self.jev = None,
        }
    }

    /// `{provider: is_set}` for GET /api/v1/provider-keys; never the raw value.
    pub fn status_summary(&self) -> HashMap<&'static str, bool> {
        ProviderName::all()
            .iter()
            .map(|p| (p.as_str(), self.get(*p).is_some()))
            .collect()
    }
}

/// Manual `Debug` — prints set/unset per field only, never the value.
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
    fn provider_name_round_trip() {
        for p in ProviderName::all() {
            let s = p.as_str();
            let parsed = ProviderName::parse(s).expect("parse must round-trip");
            assert_eq!(parsed, *p);
        }
    }

    #[test]
    fn provider_name_parse_rejects_unknown() {
        assert_eq!(ProviderName::parse("bogus"), None);
        assert_eq!(ProviderName::parse(""), None);
        assert_eq!(ProviderName::parse("Anthropic"), None); // case-sensitive
    }

    #[test]
    fn provider_name_from_adapter_kind_covers_built_ins() {
        assert_eq!(
            ProviderName::from_adapter_kind(AdapterKind::Anthropic),
            Some(ProviderName::Anthropic)
        );
        assert_eq!(
            ProviderName::from_adapter_kind(AdapterKind::OpenAI),
            Some(ProviderName::OpenAI)
        );
        // Responses API shares the same key as Chat Completions.
        assert_eq!(
            ProviderName::from_adapter_kind(AdapterKind::OpenAIResp),
            Some(ProviderName::OpenAI)
        );
        // Unmapped adapter → None; resolver falls through to the genai default.
        assert_eq!(ProviderName::from_adapter_kind(AdapterKind::Ollama), None);
    }

    #[test]
    fn debug_impl_does_not_leak_values() {
        let mut keys = ProviderKeys::empty();
        keys.set(ProviderName::Anthropic, "sk-secret-do-not-leak".into());
        keys.set(ProviderName::OpenAI, "sk-openai-also-secret".into());
        let dbg = format!("{:?}", keys);
        assert!(
            !dbg.contains("sk-secret-do-not-leak"),
            "anthropic value leaked into Debug output: {}",
            dbg
        );
        assert!(
            !dbg.contains("sk-openai-also-secret"),
            "openai value leaked into Debug output: {}",
            dbg
        );
        assert!(dbg.contains("anthropic"));
        assert!(dbg.contains("set"));
        assert!(dbg.contains("unset"));
    }

    #[test]
    fn status_summary_reflects_set_state() {
        let mut keys = ProviderKeys::empty();
        keys.set(ProviderName::Anthropic, "k".into());
        let summary = keys.status_summary();
        assert_eq!(summary.get("anthropic"), Some(&true));
        assert_eq!(summary.get("openai"), Some(&false));
        assert_eq!(summary.get("groq"), Some(&false));
        assert_eq!(summary.len(), ProviderName::all().len());
    }

    #[test]
    fn remove_clears_the_slot() {
        let mut keys = ProviderKeys::empty();
        keys.set(ProviderName::Groq, "k".into());
        assert!(keys.get(ProviderName::Groq).is_some());
        keys.remove(ProviderName::Groq);
        assert!(keys.get(ProviderName::Groq).is_none());
    }

    #[test]
    fn get_by_adapter_resolves_openai_resp_to_openai_slot() {
        let mut keys = ProviderKeys::empty();
        keys.set(ProviderName::OpenAI, "sk-oa".into());
        assert_eq!(keys.get_by_adapter(AdapterKind::OpenAIResp), Some("sk-oa"));
    }
}
