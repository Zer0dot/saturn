//! Provider display table for the BYOK settings UI. `GET /provider-keys`
//! returns booleans only; `PROVIDERS` maps id → display label. Model aliases
//! come from `GET /models` (`models::ModelsState`).

use crate::models::ProviderKeysSummary;

/// One of the `ProviderName` values accepted by `POST /provider-keys`.
pub struct ProviderDef {
    pub id: &'static str,
    pub label: &'static str,
}

/// Providers in display order; Moonshot first — onboarding routes through it.
/// `jev` is last: it scores tool approvals and serves no models.
pub const PROVIDERS: &[ProviderDef] = &[
    ProviderDef {
        id: "moonshot",
        label: "Moonshot (Kimi)",
    },
    ProviderDef {
        id: "anthropic",
        label: "Anthropic",
    },
    ProviderDef {
        id: "openai",
        label: "OpenAI",
    },
    ProviderDef {
        id: "groq",
        label: "Groq",
    },
    ProviderDef {
        id: "gemini",
        label: "Gemini",
    },
    ProviderDef {
        id: "cohere",
        label: "Cohere",
    },
    ProviderDef {
        id: "xai",
        label: "xAI",
    },
    ProviderDef {
        id: "deepseek",
        label: "DeepSeek",
    },
    ProviderDef {
        id: "jev",
        label: "Jev (TypeSafe)",
    },
];

/// Providers the runtime can rerun model discovery for
/// (`POST /provider-keys/{provider}/discover`).
const DISCOVERY_PROVIDERS: &[&str] = &["anthropic", "gemini", "openai", "deepseek"];

pub fn supports_discovery(provider_id: &str) -> bool {
    DISCOVERY_PROVIDERS.contains(&provider_id)
}

/// Providers that take a key but serve no models.
const KEY_ONLY_PROVIDERS: &[&str] = &["jev"];

pub fn key_only(provider_id: &str) -> bool {
    KEY_ONLY_PROVIDERS.contains(&provider_id)
}

#[cfg_attr(not(feature = "ui-production"), allow(dead_code))]
pub fn is_builtin(provider_id: &str) -> bool {
    PROVIDERS.iter().any(|p| p.id == provider_id)
}

pub fn label_for(provider_id: &str) -> &'static str {
    PROVIDERS
        .iter()
        .find(|p| p.id == provider_id)
        .map(|p| p.label)
        .unwrap_or(provider_id_static_fallback(provider_id))
}

fn provider_id_static_fallback(id: &str) -> &'static str {
    match id {
        "moonshot" => "Moonshot",
        "anthropic" => "Anthropic",
        "openai" => "OpenAI",
        "groq" => "Groq",
        "gemini" => "Gemini",
        "cohere" => "Cohere",
        "xai" => "xAI",
        "deepseek" => "DeepSeek",
        "jev" => "Jev",
        _ => "Unknown",
    }
}

/// Tier-prefill for `/settings/tier-models`: Anthropic → haiku/sonnet/opus
/// (wins over the rest); Gemini → flash-lite/flash/flash; Moonshot → kimi×3;
/// otherwise all `None`.
pub fn prefill_tiers(
    summary: &ProviderKeysSummary,
) -> (
    Option<&'static str>,
    Option<&'static str>,
    Option<&'static str>,
) {
    if summary.anthropic {
        return (Some("haiku"), Some("sonnet"), Some("opus"));
    }
    if summary.gemini {
        return (
            Some("gemini-3.5-flash-lite"),
            Some("gemini-3.6-flash"),
            Some("gemini-3.7-flash"),
        );
    }
    if summary.moonshot {
        return (Some("kimi"), Some("kimi"), Some("kimi"));
    }
    (None, None, None)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn summary_with(setter: impl FnOnce(&mut ProviderKeysSummary)) -> ProviderKeysSummary {
        let mut s = ProviderKeysSummary::default();
        setter(&mut s);
        s
    }

    #[test]
    fn prefill_anthropic_only() {
        let s = summary_with(|s| s.anthropic = true);
        assert_eq!(
            prefill_tiers(&s),
            (Some("haiku"), Some("sonnet"), Some("opus"))
        );
    }

    #[test]
    fn prefill_moonshot_only() {
        let s = summary_with(|s| s.moonshot = true);
        assert_eq!(
            prefill_tiers(&s),
            (Some("kimi"), Some("kimi"), Some("kimi"))
        );
    }

    #[test]
    fn prefill_anthropic_wins_over_moonshot() {
        let s = summary_with(|s| {
            s.anthropic = true;
            s.moonshot = true;
        });
        assert_eq!(
            prefill_tiers(&s),
            (Some("haiku"), Some("sonnet"), Some("opus"))
        );
    }

    #[test]
    fn prefill_other_providers_only_yields_no_aliases() {
        // No built-in aliases for the remaining five providers.
        let s = summary_with(|s| {
            s.openai = true;
            s.groq = true;
            s.cohere = true;
            s.xai = true;
            s.deepseek = true;
        });
        assert_eq!(prefill_tiers(&s), (None, None, None));
    }

    #[test]
    fn prefill_gemini_only() {
        let s = summary_with(|s| s.gemini = true);
        assert_eq!(
            prefill_tiers(&s),
            (
                Some("gemini-3.5-flash-lite"),
                Some("gemini-3.6-flash"),
                Some("gemini-3.7-flash")
            )
        );
    }

    #[test]
    fn prefill_anthropic_wins_over_gemini() {
        let s = summary_with(|s| {
            s.anthropic = true;
            s.gemini = true;
        });
        assert_eq!(
            prefill_tiers(&s),
            (Some("haiku"), Some("sonnet"), Some("opus"))
        );
    }

    #[test]
    fn prefill_empty_summary() {
        assert_eq!(
            prefill_tiers(&ProviderKeysSummary::default()),
            (None, None, None),
        );
    }

    #[test]
    fn providers_list_the_eight_llms_and_jev() {
        assert_eq!(PROVIDERS.len(), 9);
        assert_eq!(PROVIDERS.last().unwrap().id, "jev");
    }

    #[test]
    fn jev_is_the_only_key_only_builtin() {
        let key_only: Vec<_> = PROVIDERS.iter().filter(|p| key_only(p.id)).collect();
        assert_eq!(key_only.len(), 1);
        assert_eq!(key_only[0].id, "jev");
        assert!(is_builtin("jev") && !supports_discovery("jev"));
        assert!(!is_builtin("custom"));
    }

    #[test]
    fn moonshot_is_featured_first() {
        // Onboarding expects Moonshot as the default dropdown entry.
        assert_eq!(PROVIDERS[0].id, "moonshot");
    }

    #[test]
    fn label_for_known_and_unknown() {
        assert_eq!(label_for("moonshot"), "Moonshot (Kimi)");
        assert_eq!(label_for("anthropic"), "Anthropic");
        assert_eq!(label_for("nonexistent"), "Unknown");
    }

    #[test]
    fn discovery_support_matches_the_runtime_set() {
        // Client-only entries 400; missing runtime entries hide discovery.
        for id in ["anthropic", "gemini", "openai", "deepseek"] {
            assert!(supports_discovery(id), "{id} must offer discovery");
            assert!(
                PROVIDERS.iter().any(|p| p.id == id),
                "{id} must be a known provider"
            );
        }
        for id in ["moonshot", "groq", "cohere", "xai", "custom"] {
            assert!(!supports_discovery(id), "{id} must not offer discovery");
        }
    }
}
