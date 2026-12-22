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

/// Threshold seeded from a discovered window: 80% of max, widened where that
/// gap (the turn's output reservation) wouldn't fund a full-length reply.
pub fn discovered_threshold(max_tokens: usize) -> usize {
    // u128 math: max may be operator-overridden near usize::MAX.
    let four_fifths = (max_tokens as u128 * 4 / 5) as usize;
    let widened = max_tokens.saturating_sub(crate::executor::TURN_MAX_OUTPUT_TOKENS as usize);
    // Widen only where the ceiling costs under half the window (above 128K).
    if widened > max_tokens / 2 {
        four_fifths.min(widened)
    } else {
        four_fifths
    }
}

const CLAUDE_SEEDED_THRESHOLD_CAP: usize = 400_000;

/// Whether `model` names a Claude model, in any `adapter::`, `vendor/` or
/// Bedrock `[region.]anthropic.` spelling.
pub fn is_claude_model(model: &str) -> bool {
    let bare = model.rsplit("::").next().unwrap_or(model);
    let name = bare.rsplit('/').next().unwrap_or(bare);
    name.starts_with("claude-") || name.contains(".claude-")
}

/// [`discovered_threshold`] for a seeded window, capped at 400k for Claude.
fn seeded_threshold(model: &str, max_tokens: usize) -> usize {
    let threshold = discovered_threshold(max_tokens);
    if is_claude_model(model) {
        threshold.min(CLAUDE_SEEDED_THRESHOLD_CAP)
    } else {
        threshold
    }
}

/// Per field: user override > discovered metadata > global, clamping the
/// threshold to the seeded default when it is not below `max_tokens`.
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
        .or_else(|| discovered_max.map(|_| seeded_threshold(model, max_tokens)))
        .unwrap_or(global.compact_threshold);
    if compact_threshold >= max_tokens {
        // Floored so a small max can't force per-turn compaction.
        compact_threshold = seeded_threshold(model, max_tokens)
            .max(MIN_CONTEXT_TOKENS.min(max_tokens.saturating_sub(1)));
    }
    // u128 math: threshold is operator-controlled and may sit near usize::MAX.
    let compact_tail_tokens = match ovr.retain_percent {
        Some(p) => (compact_threshold as u128 * u128::from(p) / 100) as usize,
        None => global.compact_tail_tokens,
    };
    // Tail >= threshold would force a lossy WholeReplace on every compaction.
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

    fn ovr(
        max_tokens: Option<usize>,
        compact_threshold: Option<usize>,
        retain_percent: Option<u8>,
    ) -> Option<ModelContextOverride> {
        let ovr = ModelContextOverride {
            max_tokens,
            compact_threshold,
            retain_percent,
            max_output_tokens: None,
        };
        (!ovr.is_empty()).then_some(ovr)
    }

    /// Per field: override > discovered seed (off the effective max) > global;
    /// the threshold clamps below max (floored near `MIN_CONTEXT_TOKENS`), the
    /// tail clamps to 90% of the threshold, and huge values use u128 math.
    #[test]
    fn effective_config_layers_and_clamps_each_field() {
        let huge = usize::MAX;
        let huge_seed = (huge as u128 * 4 / 5) as usize;
        let huge_tail = ((huge - 1) as u128 * 90 / 100) as usize;
        let min = MIN_CONTEXT_TOKENS;
        for (ovr, discovered, want) in [
            (ovr(None, None, None), None, (200_000, 160_000, 30_000)),
            (
                ovr(None, None, None),
                Some(1_000_000),
                (1_000_000, 800_000, 30_000),
            ),
            (
                ovr(Some(500_000), None, None),
                Some(1_000_000),
                (500_000, 400_000, 30_000),
            ),
            (
                ovr(None, Some(120_000), None),
                Some(1_000_000),
                (1_000_000, 120_000, 30_000),
            ),
            (
                ovr(None, None, Some(10)),
                Some(400_000),
                (400_000, 320_000, 32_000),
            ),
            (
                ovr(None, None, None),
                Some(32_000),
                (32_000, 25_600, 23_040),
            ),
            (
                ovr(Some(1_000_000), None, None),
                None,
                (1_000_000, 160_000, 30_000),
            ),
            (
                ovr(None, Some(100_000), None),
                None,
                (200_000, 100_000, 30_000),
            ),
            (
                ovr(None, Some(100_000), Some(20)),
                None,
                (200_000, 100_000, 20_000),
            ),
            (
                ovr(Some(128_000), None, Some(10)),
                None,
                (128_000, 102_400, 10_240),
            ),
            (
                ovr(Some(128_000), None, None),
                None,
                (128_000, 102_400, 30_000),
            ),
            (
                ovr(Some(32_000), None, None),
                None,
                (32_000, 25_600, 23_040),
            ),
            (ovr(Some(min), None, None), None, (min, min - 1, 899)),
            (
                ovr(Some(huge), Some(huge), None),
                None,
                (huge, huge_seed, 30_000),
            ),
            (
                ovr(Some(huge), Some(huge - 1), Some(90)),
                None,
                (huge, huge - 1, huge_tail),
            ),
            (
                ovr(Some(1_000_000), Some(800_000), Some(25)),
                None,
                (1_000_000, 800_000, 200_000),
            ),
        ] {
            let why = format!("{ovr:?} discovered={discovered:?}");
            let eff = effective_context_config("gpt-test", &global(), ovr.as_ref(), discovered);
            let got = (
                eff.max_tokens,
                eff.compact_threshold,
                eff.compact_tail_tokens,
            );
            assert_eq!(got, want, "{why}");
            assert!(eff.compact_threshold < eff.max_tokens, "{why}");
            assert!(eff.compact_tail_tokens < eff.compact_threshold, "{why}");
        }
    }
}
