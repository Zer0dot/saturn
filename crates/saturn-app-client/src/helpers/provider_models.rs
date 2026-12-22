//! Provider display table for the BYOK settings UI. `GET /provider-keys`
//! returns booleans only; `PROVIDERS` maps id → display label. Model aliases
//! come from `GET /models` (`models::ModelsState`).

use crate::models::ProviderKeysSummary;

/// One of the `ProviderName` values accepted by `POST /provider-keys`.
pub struct ProviderDef {
    pub id: &'static str,
    pub label: &'static str,
}

const fn def(id: &'static str, label: &'static str) -> ProviderDef {
    ProviderDef { id, label }
}

/// Providers in display order; Moonshot first — onboarding routes through it.
/// `jev` is last: it scores tool approvals and serves no models.
pub const PROVIDERS: &[ProviderDef] = &[
    def("moonshot", "Moonshot (Kimi)"),
    def("anthropic", "Anthropic"),
    def("openai", "OpenAI"),
    def("groq", "Groq"),
    def("gemini", "Gemini"),
    def("cohere", "Cohere"),
    def("xai", "xAI"),
    def("deepseek", "DeepSeek"),
    def("jev", "Jev (TypeSafe)"),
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
        .map_or("Unknown", |p| p.label)
}

/// Tier-prefill for `/settings/tier-models`, in `TierName::ALL` order:
/// Anthropic wins over Gemini, which wins over Moonshot.
pub fn prefill_tiers(summary: &ProviderKeysSummary) -> Option<[&'static str; 3]> {
    if summary.anthropic {
        return Some(["haiku", "sonnet", "opus"]);
    }
    if summary.gemini {
        return Some([
            "gemini-3.5-flash-lite",
            "gemini-3.6-flash",
            "gemini-3.7-flash",
        ]);
    }
    summary.moonshot.then_some(["kimi"; 3])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefill_follows_provider_precedence() {
        let haiku = Some(["haiku", "sonnet", "opus"]);
        let gemini = Some([
            "gemini-3.5-flash-lite",
            "gemini-3.6-flash",
            "gemini-3.7-flash",
        ]);
        let kimi = Some(["kimi", "kimi", "kimi"]);
        let none = ProviderKeysSummary::default();
        let cases = [
            (
                ProviderKeysSummary {
                    anthropic: true,
                    ..none.clone()
                },
                haiku,
            ),
            (
                ProviderKeysSummary {
                    moonshot: true,
                    ..none.clone()
                },
                kimi,
            ),
            (
                ProviderKeysSummary {
                    gemini: true,
                    ..none.clone()
                },
                gemini,
            ),
            (
                ProviderKeysSummary {
                    anthropic: true,
                    moonshot: true,
                    ..none.clone()
                },
                haiku,
            ),
            (
                ProviderKeysSummary {
                    anthropic: true,
                    gemini: true,
                    ..none.clone()
                },
                haiku,
            ),
            // No built-in aliases for the remaining five providers.
            (
                ProviderKeysSummary {
                    openai: true,
                    groq: true,
                    cohere: true,
                    xai: true,
                    deepseek: true,
                    ..none.clone()
                },
                None,
            ),
            (none, None),
        ];
        for (summary, expected) in cases {
            assert_eq!(prefill_tiers(&summary), expected, "{summary:?}");
        }
    }

    #[test]
    fn provider_table_shape() {
        assert_eq!(PROVIDERS.len(), 9);
        // Onboarding expects Moonshot as the default dropdown entry.
        assert_eq!(PROVIDERS[0].id, "moonshot");
        assert_eq!(PROVIDERS.last().unwrap().id, "jev");
        let key_only: Vec<_> = PROVIDERS.iter().filter(|p| key_only(p.id)).collect();
        assert_eq!(key_only.len(), 1);
        assert_eq!(key_only[0].id, "jev");
        assert!(is_builtin("jev") && !supports_discovery("jev"));
        assert!(!is_builtin("custom"));
        assert_eq!(label_for("moonshot"), "Moonshot (Kimi)");
        assert_eq!(label_for("anthropic"), "Anthropic");
        assert_eq!(label_for("nonexistent"), "Unknown");
    }

    #[test]
    fn discovery_support_matches_the_runtime_set() {
        // Client-only entries 400; missing runtime entries hide discovery.
        for id in ["anthropic", "gemini", "openai", "deepseek"] {
            assert!(supports_discovery(id), "{id} must offer discovery");
            assert!(is_builtin(id), "{id} must be a known provider");
        }
        for id in ["moonshot", "groq", "cohere", "xai", "custom"] {
            assert!(!supports_discovery(id), "{id} must not offer discovery");
        }
    }
}
