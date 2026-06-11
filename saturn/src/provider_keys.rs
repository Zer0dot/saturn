//! BYOK provider API keys — in-memory store loaded at startup from the
//! `credentials` table (sentinel `system` user owns the rows) and updated
//! through `POST/DELETE /api/v1/provider-keys`. Read on every LLM dispatch
//! by `build_service_target_resolver` to substitute `AuthData::from_single`
//! for the captured value.
//!
//! Why a typed enum (instead of a free-form `HashMap<String, String>`):
//! the resolver matches on `AdapterKind` and the API rejects unknown
//! provider names at the boundary — rustc's exhaustive match catches any
//! variant added here that misses a corresponding case downstream.

use genai::adapter::AdapterKind;
use serde::Deserialize;
use std::collections::HashMap;

/// The set of LLM providers the BYOK UI manages.
///
/// Most variants map 1:1 to a genai `AdapterKind` and are routed by
/// `from_adapter_kind` at dispatch time. `Moonshot` is the exception — it
/// runs through `AdapterKind::OpenAI` with a Moonshot endpoint (the `kimi`
/// model alias), so the disambiguation between "real OpenAI" and
/// "Moonshot-via-OpenAI" happens at the model-alias layer via
/// `ModelConfig.byok_provider`, not via `from_adapter_kind`. Returning
/// `Some(Moonshot)` from `from_adapter_kind` would route every real OpenAI
/// dispatch through the Moonshot BYOK slot.
///
/// Adding a variant requires:
/// 1. New `Option<String>` field on `ProviderKeys` (and the matching
///    `get`/`set`/`remove` match arms — rustc enforces).
/// 2. New row in `all()` so the API summary surface lists it.
/// 3. Decide: native genai adapter → arm in `from_adapter_kind`; or alias-
///    routed (like Moonshot) → built-in alias with `byok_provider` set instead.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize)]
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
}

impl ProviderName {
    /// Stable, lowercase canonical name. Used as the `credentials.name`
    /// column value for sentinel-owned rows and as the wire-shape on the
    /// API surface (`POST /api/v1/provider-keys` `provider` field,
    /// `GET /api/v1/provider-keys` summary keys).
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
        }
    }

    /// Parse from the wire-shape lowercase name. `None` for any unknown
    /// string — handlers return 400; loader skips with a warn.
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
            _ => None,
        }
    }

    /// Map a genai `AdapterKind` to the matching `ProviderName`, if one
    /// exists. `None` for adapters we don't BYOK-support yet (Ollama —
    /// no key required; Together/Fireworks/etc. — possible follow-on).
    ///
    /// Moonshot deliberately does NOT have an arm here. It runs through
    /// `AdapterKind::OpenAI` with a Moonshot endpoint; if it appeared here
    /// every real-OpenAI dispatch (gpt-4o, etc.) would steal the Moonshot key
    /// instead of the user's actual OpenAI key. Moonshot routing is done at the
    /// model-alias layer via `ModelConfig.byok_provider`, picked up by
    /// `resolve_byok_auth` before this adapter mapping fires.
    pub fn from_adapter_kind(kind: AdapterKind) -> Option<Self> {
        match kind {
            AdapterKind::Anthropic => Some(ProviderName::Anthropic),
            // Both OpenAI Chat Completions and OpenAI Responses share the
            // same API key, so the same captured value covers both.
            AdapterKind::OpenAI | AdapterKind::OpenAIResp => Some(ProviderName::OpenAI),
            AdapterKind::Groq => Some(ProviderName::Groq),
            AdapterKind::Gemini => Some(ProviderName::Gemini),
            AdapterKind::Cohere => Some(ProviderName::Cohere),
            AdapterKind::Xai => Some(ProviderName::Xai),
            AdapterKind::DeepSeek => Some(ProviderName::DeepSeek),
            _ => None,
        }
    }

    /// Iterate every variant. Used by `status_summary` so adding a
    /// variant automatically extends the API response shape.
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
        ]
    }
}

/// In-memory store of captured BYOK provider key values. Always wrapped in
/// `Arc<RwLock<…>>` at the application layer — read on every LLM dispatch,
/// written rarely on operator POST/DELETE.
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
        }
    }

    /// Convenience: look up by adapter kind in one call. Returns `None`
    /// when the adapter isn't BYOK-mapped (e.g. Ollama).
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
        }
    }

    /// Wire-shape summary: `{provider_name: is_set, ...}`. Never includes
    /// the captured values — this is what `GET /api/v1/provider-keys`
    /// returns.
    pub fn status_summary(&self) -> HashMap<&'static str, bool> {
        ProviderName::all()
            .iter()
            .map(|p| (p.as_str(), self.get(*p).is_some()))
            .collect()
    }
}

/// Manual `Debug` impl — prints `set` / `unset` per field, never the
/// captured bytes. Mirrors `CredentialKey`'s `[REDACTED]` convention.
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
        // OpenAI Responses API uses the same key as OpenAI Chat Completions.
        assert_eq!(
            ProviderName::from_adapter_kind(AdapterKind::OpenAIResp),
            Some(ProviderName::OpenAI)
        );
        // Unmapped adapter → None; resolver falls through to genai default
        // (which after env-scrub is also empty, but tests don't run the scrub).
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
        // Sanity: the Debug impl reports the set/unset state.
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
