//! Per-model context-limit overrides layered over the global `[context]`
//! config. Overrides are keyed by the resolved genai model string (an alias
//! and its concrete target share one entry) and stored in the settings table.

use super::sections::ContextConfig;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// Valid `retain_percent` range; the tail must stay well under the threshold.
pub const RETAIN_PERCENT_RANGE: std::ops::RangeInclusive<u8> = 1..=90;

/// Floor for override token fields; smaller values degenerate compaction
/// into a per-turn no-op loop.
pub const MIN_CONTEXT_TOKENS: usize = 1000;

/// Ceiling for a user-set `max_output_tokens`.
pub const MAX_OUTPUT_TOKENS_OVERRIDE: u32 = 1_000_000;

/// Sparse per-model override; unset fields fall back to the global config.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ModelContextOverride {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compact_threshold: Option<usize>,
    /// Percent of the effective threshold retained as recent working history;
    /// replaces the absolute global `compact_tail_tokens` when set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retain_percent: Option<u8>,
    /// Output-token limit sent with each turn; wins over the reported cap.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u32>,
}

impl ModelContextOverride {
    pub fn is_empty(&self) -> bool {
        self.max_tokens.is_none()
            && self.compact_threshold.is_none()
            && self.retain_percent.is_none()
            && self.max_output_tokens.is_none()
    }

    /// Per field: this override's value, else `fallback`'s.
    pub fn or(&self, fallback: &Self) -> Self {
        Self {
            max_tokens: self.max_tokens.or(fallback.max_tokens),
            compact_threshold: self.compact_threshold.or(fallback.compact_threshold),
            retain_percent: self.retain_percent.or(fallback.retain_percent),
            max_output_tokens: self.max_output_tokens.or(fallback.max_output_tokens),
        }
    }
}

/// Resolved genai model string → override; whole map lives under one settings key.
pub type ModelContextOverrides = HashMap<String, ModelContextOverride>;

/// The same model's other spelling: `adapter::id` ↔ bare `id`, only where
/// genai routes the bare id to that same adapter.
pub fn alternate_model_spelling(model: &str) -> Option<String> {
    let inferred = |bare: &str| {
        genai::adapter::AdapterKind::from_model(bare)
            .ok()
            .map(|adapter| adapter.as_lower_str())
    };
    match model.split_once("::") {
        Some((adapter, bare)) => (inferred(bare)? == adapter).then(|| bare.to_string()),
        None => Some(format!("{}::{model}", inferred(model)?)),
    }
}

/// `(exact, other spelling)` entries for a model.
pub fn both_spellings<'a, V>(
    map: &'a HashMap<String, V>,
    model: &str,
) -> (Option<&'a V>, Option<&'a V>) {
    let alternate = alternate_model_spelling(model).and_then(|key| map.get(&key));
    (map.get(model), alternate)
}

/// A model's effective override, per field: the exact key's value, else the
/// other spelling's (`claude-opus-5-5` ↔ `anthropic::claude-opus-5-5`).
pub fn context_override_for(
    overrides: &ModelContextOverrides,
    model: &str,
) -> Option<ModelContextOverride> {
    match both_spellings(overrides, model) {
        (Some(exact), Some(alternate)) => Some(exact.or(alternate)),
        (exact, alternate) => exact.or(alternate).cloned(),
    }
}

/// Default compact threshold seeded from a discovered context window: 80% of
/// the effective max, widened where that gap wouldn't fund a full-length
/// reply — the gap *is* the turn's output reservation. Shared with the
/// settings API's placeholder payload.
pub fn discovered_threshold(max_tokens: usize) -> usize {
    // u128 math: max may be operator-overridden near usize::MAX.
    let four_fifths = (max_tokens as u128 * 4 / 5) as usize;
    let widened = max_tokens.saturating_sub(crate::executor::TURN_MAX_OUTPUT_TOKENS as usize);
    // Only widen where the ceiling costs under half the window (so: above
    // 128K); a smaller window can't fund a full-length reply without gutting
    // the history it is supposed to hold.
    if widened > max_tokens / 2 {
        four_fifths.min(widened)
    } else {
        four_fifths
    }
}

/// Seeded Claude thresholds never exceed this many provider tokens (zer0dot:
/// "a compact thresh under 500k"), so a 1M window compacts at 400k.
const CLAUDE_SEEDED_THRESHOLD_CAP: usize = 400_000;

/// Whether `model` names a Claude model, in any `adapter::`, `vendor/` or
/// Bedrock `[region.]anthropic.` spelling.
pub fn is_claude_model(model: &str) -> bool {
    let bare = model.rsplit("::").next().unwrap_or(model);
    let name = bare.rsplit('/').next().unwrap_or(bare);
    name.starts_with("claude-") || name.contains(".claude-")
}

/// Default compact threshold for `model` on a seeded (not user-set) window:
/// [`discovered_threshold`], capped at 400k provider tokens for Claude (only
/// windows above 500k reach the cap, e.g. the 1M window).
pub fn seeded_threshold(model: &str, max_tokens: usize) -> usize {
    let threshold = discovered_threshold(max_tokens);
    if is_claude_model(model) {
        threshold.min(CLAUDE_SEEDED_THRESHOLD_CAP)
    } else {
        threshold
    }
}

/// Per-field overlay onto the global config: user override > discovered
/// provider metadata > global. Enforces the `compact_threshold < max_tokens`
/// invariant by clamping the effective threshold to the model's seeded
/// default when the mix contradicts it.
pub fn effective_context_config(
    model: &str,
    global: &ContextConfig,
    ovr: Option<&ModelContextOverride>,
    discovered_max: Option<usize>,
) -> ContextConfig {
    if ovr.is_none() && discovered_max.is_none() {
        return global.clone();
    }
    let empty = ModelContextOverride::default();
    let ovr = ovr.unwrap_or(&empty);
    let max_tokens = ovr
        .max_tokens
        .or(discovered_max)
        .unwrap_or(global.max_tokens);
    let mut compact_threshold = ovr
        .compact_threshold
        // Discovered metadata seeds the threshold off the *effective* max, so
        // an overridden max keeps the seeded headroom rather than the global value.
        .or_else(|| discovered_max.map(|_| seeded_threshold(model, max_tokens)))
        .unwrap_or(global.compact_threshold);
    if compact_threshold >= max_tokens {
        // Floor the clamp at MIN_CONTEXT_TOKENS (staying below max) so a small
        // max can't push the effective threshold into per-turn compaction.
        compact_threshold = seeded_threshold(model, max_tokens)
            .max(MIN_CONTEXT_TOKENS.min(max_tokens.saturating_sub(1)));
    }
    // u128 math: threshold is operator-controlled and may sit near usize::MAX.
    let compact_tail_tokens = match ovr.retain_percent {
        Some(p) => (compact_threshold as u128 * u128::from(p) / 100) as usize,
        None => global.compact_tail_tokens,
    };
    // Tail >= threshold would force lossy WholeReplace on every compaction;
    // cap at 90% of the effective threshold (the retain_percent ceiling).
    let compact_tail_tokens =
        compact_tail_tokens.min((compact_threshold as u128 * 9 / 10) as usize);
    ContextConfig {
        max_tokens,
        compact_threshold,
        compact_tail_tokens,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn global() -> ContextConfig {
        ContextConfig {
            max_tokens: 200_000,
            compact_threshold: 160_000,
            compact_tail_tokens: 30_000,
        }
    }

    #[test]
    fn claude_seeded_thresholds_cap_at_400k() {
        for model in [
            "claude-opus-5-5",
            "anthropic::claude-opus-5-5",
            "openrouter::anthropic/claude-opus-5-5",
            "open_router::anthropic/claude-opus-5-5",
            "openai::anthropic/claude-opus-5.5",
            "vertex::claude-opus-5-5",
            "bedrock_api::us.anthropic.claude-opus-5-5-v1:0",
        ] {
            assert!(is_claude_model(model), "{model}");
            assert_eq!(seeded_threshold(model, 1_000_000), 400_000, "{model}");
            assert_eq!(seeded_threshold(model, 2_000_000), 400_000, "{model}");
            // Smaller windows keep the standard seeding.
            assert_eq!(seeded_threshold(model, 500_000), 400_000, "{model}");
            assert_eq!(seeded_threshold(model, 300_000), 236_000, "{model}");
            assert_eq!(seeded_threshold(model, 200_000), 136_000, "{model}");
        }
        for model in ["gpt-test", "gemini::gemini-3.7-pro", "kimi-claude-k2"] {
            assert!(!is_claude_model(model), "{model}");
            assert_eq!(seeded_threshold(model, 1_000_000), 800_000, "{model}");
        }
    }

    #[test]
    fn claude_seeding_never_changes_an_explicit_threshold() {
        let model = "anthropic::claude-opus-5-5";
        let seeded = effective_context_config(model, &global(), None, Some(1_000_000));
        assert_eq!(seeded.max_tokens, 1_000_000);
        assert_eq!(seeded.compact_threshold, 400_000);
        let explicit = ModelContextOverride {
            max_tokens: Some(1_000_000),
            compact_threshold: Some(600_000),
            ..Default::default()
        };
        let eff = effective_context_config(model, &global(), Some(&explicit), Some(1_000_000));
        assert_eq!(eff.compact_threshold, 600_000);
        // A max-only override still seeds the threshold off its own window.
        let max_only = ModelContextOverride {
            max_tokens: Some(1_000_000),
            ..Default::default()
        };
        let eff = effective_context_config(model, &global(), Some(&max_only), Some(200_000));
        assert_eq!(eff.compact_threshold, 400_000);
    }

    #[test]
    fn no_override_returns_global_unchanged() {
        assert_eq!(
            effective_context_config("gpt-test", &global(), None, None),
            global()
        );
    }

    #[test]
    fn discovered_max_seeds_window_and_80_percent_threshold() {
        let eff = effective_context_config("gpt-test", &global(), None, Some(1_000_000));
        assert_eq!(eff.max_tokens, 1_000_000);
        assert_eq!(eff.compact_threshold, 800_000);
        assert_eq!(eff.compact_tail_tokens, 30_000);
    }

    #[test]
    fn override_beats_discovered_beats_global_per_field() {
        // max: override wins over discovered; threshold: no override, so the
        // discovered seed (80% of the *effective* max) beats the global value.
        let ovr = ModelContextOverride {
            max_tokens: Some(500_000),
            ..Default::default()
        };
        let eff = effective_context_config("gpt-test", &global(), Some(&ovr), Some(1_000_000));
        assert_eq!(eff.max_tokens, 500_000);
        assert_eq!(eff.compact_threshold, 400_000);

        // threshold override wins over the discovered seed.
        let ovr = ModelContextOverride {
            compact_threshold: Some(120_000),
            ..Default::default()
        };
        let eff = effective_context_config("gpt-test", &global(), Some(&ovr), Some(1_000_000));
        assert_eq!(eff.max_tokens, 1_000_000);
        assert_eq!(eff.compact_threshold, 120_000);
    }

    #[test]
    fn discovered_seed_keeps_retain_percent_and_global_tail_rules() {
        // retain_percent applies to the discovered-seeded threshold.
        let ovr = ModelContextOverride {
            retain_percent: Some(10),
            ..Default::default()
        };
        let eff = effective_context_config("gpt-test", &global(), Some(&ovr), Some(400_000));
        assert_eq!(eff.compact_threshold, 320_000);
        assert_eq!(eff.compact_tail_tokens, 32_000);

        // Global absolute tail still clamps under a small discovered window.
        let eff = effective_context_config("gpt-test", &global(), None, Some(32_000));
        assert_eq!(eff.compact_threshold, 25_600);
        assert_eq!(eff.compact_tail_tokens, 25_600 * 9 / 10);
        assert!(eff.compact_tail_tokens < eff.compact_threshold);
    }

    #[test]
    fn each_field_falls_back_to_global_independently() {
        let ovr = ModelContextOverride {
            max_tokens: Some(1_000_000),
            ..Default::default()
        };
        let eff = effective_context_config("gpt-test", &global(), Some(&ovr), None);
        assert_eq!(eff.max_tokens, 1_000_000);
        assert_eq!(eff.compact_threshold, 160_000);
        assert_eq!(eff.compact_tail_tokens, 30_000);

        let ovr = ModelContextOverride {
            compact_threshold: Some(100_000),
            ..Default::default()
        };
        let eff = effective_context_config("gpt-test", &global(), Some(&ovr), None);
        assert_eq!(eff.max_tokens, 200_000);
        assert_eq!(eff.compact_threshold, 100_000);
        assert_eq!(eff.compact_tail_tokens, 30_000);
    }

    #[test]
    fn retain_percent_derives_tail_from_effective_threshold() {
        let ovr = ModelContextOverride {
            compact_threshold: Some(100_000),
            retain_percent: Some(20),
            ..Default::default()
        };
        let eff = effective_context_config("gpt-test", &global(), Some(&ovr), None);
        assert_eq!(eff.compact_tail_tokens, 20_000);
    }

    #[test]
    fn retain_percent_applies_to_clamped_threshold() {
        // Override max below the global threshold: threshold clamps to 80% of
        // max, and the tail percentage tracks the clamped value.
        let ovr = ModelContextOverride {
            max_tokens: Some(128_000),
            retain_percent: Some(10),
            ..Default::default()
        };
        let eff = effective_context_config("gpt-test", &global(), Some(&ovr), None);
        assert_eq!(eff.max_tokens, 128_000);
        assert_eq!(eff.compact_threshold, 102_400);
        assert_eq!(eff.compact_tail_tokens, 10_240);
    }

    #[test]
    fn threshold_clamps_when_override_max_undercuts_global_threshold() {
        let ovr = ModelContextOverride {
            max_tokens: Some(128_000),
            ..Default::default()
        };
        let eff = effective_context_config("gpt-test", &global(), Some(&ovr), None);
        assert_eq!(eff.compact_threshold, 102_400);
        assert!(eff.compact_threshold < eff.max_tokens);
    }

    #[test]
    fn global_absolute_tail_clamps_under_small_effective_threshold() {
        // max_tokens-only override for a small model: the global 30k tail must
        // not swallow the clamped 25.6k threshold (would WholeReplace forever).
        let ovr = ModelContextOverride {
            max_tokens: Some(32_000),
            ..Default::default()
        };
        let eff = effective_context_config("gpt-test", &global(), Some(&ovr), None);
        assert_eq!(eff.compact_threshold, 25_600);
        assert_eq!(eff.compact_tail_tokens, 25_600 * 9 / 10);
        assert!(eff.compact_tail_tokens < eff.compact_threshold);
    }

    #[test]
    fn clamped_threshold_is_floored_at_min_context_tokens() {
        // max_tokens at the allowed minimum with a huge global threshold: the
        // 80% clamp (800) must be floored near MIN_CONTEXT_TOKENS, not land in
        // the degenerate sub-1000 regime the POST floor exists to prevent.
        let ovr = ModelContextOverride {
            max_tokens: Some(MIN_CONTEXT_TOKENS),
            ..Default::default()
        };
        let eff = effective_context_config("gpt-test", &global(), Some(&ovr), None);
        assert_eq!(eff.compact_threshold, MIN_CONTEXT_TOKENS - 1);
        assert!(eff.compact_threshold < eff.max_tokens);
        assert!(eff.compact_tail_tokens < eff.compact_threshold);
    }

    #[test]
    fn huge_max_and_threshold_clamp_does_not_overflow() {
        // Both fields huge (hand-edited blob; the API rejects this pair): the
        // clamp multiply must go through u128, not overflow usize in debug.
        let ovr = ModelContextOverride {
            max_tokens: Some(usize::MAX),
            compact_threshold: Some(usize::MAX),
            ..Default::default()
        };
        let eff = effective_context_config("gpt-test", &global(), Some(&ovr), None);
        assert_eq!(eff.compact_threshold, (usize::MAX as u128 * 4 / 5) as usize);
        assert!(eff.compact_threshold < eff.max_tokens);
    }

    #[test]
    fn huge_threshold_with_retain_percent_does_not_overflow() {
        let ovr = ModelContextOverride {
            max_tokens: Some(usize::MAX),
            compact_threshold: Some(usize::MAX - 1),
            retain_percent: Some(90),
            max_output_tokens: None,
        };
        let eff = effective_context_config("gpt-test", &global(), Some(&ovr), None);
        assert_eq!(
            eff.compact_tail_tokens,
            ((usize::MAX - 1) as u128 * 90 / 100) as usize
        );
        assert!(eff.compact_tail_tokens < eff.compact_threshold);
    }

    #[test]
    fn consistent_override_pair_passes_through_unclamped() {
        let ovr = ModelContextOverride {
            max_tokens: Some(1_000_000),
            compact_threshold: Some(800_000),
            retain_percent: Some(25),
            max_output_tokens: None,
        };
        let eff = effective_context_config("gpt-test", &global(), Some(&ovr), None);
        assert_eq!(eff.max_tokens, 1_000_000);
        assert_eq!(eff.compact_threshold, 800_000);
        assert_eq!(eff.compact_tail_tokens, 200_000);
    }
}
