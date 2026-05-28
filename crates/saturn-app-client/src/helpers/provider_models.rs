//! Provider display table for the BYOK settings UI.
//!
//! Saturn's `GET /provider-keys` returns booleans only; the visualizer pairs
//! those booleans with `PROVIDERS` (id → display label) to render the dropdown
//! and per-row pills. Dispatchable model aliases now come from Saturn's
//! `GET /models` registry (see `models::ModelsState`); the previous hardcoded
//! per-provider alias table was retired once Saturn shipped the endpoint.

use crate::models::ProviderKeysSummary;

/// One of the 8 Saturn `ProviderName` enum values that `POST /provider-keys`
/// accepts.
pub struct ProviderDef {
    pub id: &'static str,
    pub label: &'static str,
}

/// 8 providers in display order. Moonshot featured first because
/// onboarding routes through it (cheapest + the documented Baymax-flow target).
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
];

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
        _ => "Unknown",
    }
}

/// "Tier prefill" heuristic from the user's onboarding spec:
/// - Moonshot key set → all three tiers default to `kimi`.
/// - Anthropic key set → cheap=haiku, normal=sonnet, powerful=opus.
/// - Both → Anthropic wins (more granularity).
/// - Neither (other providers only, no aliases) → `None` for all three.
///
/// Returned tuple is `(cheap, normal, powerful)`. Each entry is the alias
/// string to POST to `/settings/tier-models`, or `None` if no prefill makes
/// sense for this summary.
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
        // No built-in aliases for openai/groq/gemini/cohere/xai/deepseek in v0.
        let s = summary_with(|s| {
            s.openai = true;
            s.groq = true;
            s.gemini = true;
            s.cohere = true;
            s.xai = true;
            s.deepseek = true;
        });
        assert_eq!(prefill_tiers(&s), (None, None, None));
    }

    #[test]
    fn prefill_empty_summary() {
        assert_eq!(
            prefill_tiers(&ProviderKeysSummary::default()),
            (None, None, None),
        );
    }

    #[test]
    fn providers_list_exactly_eight() {
        // Drift-guard: contract says exactly 8 providers. If someone adds/
        // removes one without updating the contract, this test catches it.
        assert_eq!(PROVIDERS.len(), 8);
    }

    #[test]
    fn moonshot_is_featured_first() {
        // Onboarding flow expects Moonshot to be the default dropdown entry
        // (Kimi). Lock this against accidental reorders.
        assert_eq!(PROVIDERS[0].id, "moonshot");
    }

    #[test]
    fn label_for_known_and_unknown() {
        assert_eq!(label_for("moonshot"), "Moonshot (Kimi)");
        assert_eq!(label_for("anthropic"), "Anthropic");
        // Unknown id falls through to the static fallback (covers wire-shape
        // additions Saturn might ship before visualizer is updated).
        assert_eq!(label_for("nonexistent"), "Unknown");
    }
}
