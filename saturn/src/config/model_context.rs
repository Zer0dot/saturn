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

/// Sparse per-model override; unset fields fall back to the global config.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ModelContextOverride {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compact_threshold: Option<usize>,
    /// Percent of the effective threshold kept verbatim across compaction;
    /// replaces the absolute global `compact_tail_tokens` when set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retain_percent: Option<u8>,
}

impl ModelContextOverride {
    pub fn is_empty(&self) -> bool {
        self.max_tokens.is_none()
            && self.compact_threshold.is_none()
            && self.retain_percent.is_none()
    }
}

/// Resolved genai model string → override; whole map lives under one settings key.
pub type ModelContextOverrides = HashMap<String, ModelContextOverride>;

/// Per-field overlay of an override onto the global config. Enforces the
/// `compact_threshold < max_tokens` invariant by clamping the effective
/// threshold to 80% of the effective max when the mix contradicts it.
pub fn effective_context_config(
    global: &ContextConfig,
    ovr: Option<&ModelContextOverride>,
) -> ContextConfig {
    let Some(ovr) = ovr else {
        return global.clone();
    };
    let max_tokens = ovr.max_tokens.unwrap_or(global.max_tokens);
    let mut compact_threshold = ovr.compact_threshold.unwrap_or(global.compact_threshold);
    if compact_threshold >= max_tokens {
        // u128 math: values are operator-controlled and may sit near usize::MAX.
        // Floor the clamp at MIN_CONTEXT_TOKENS (staying below max) so a small
        // max can't push the effective threshold into per-turn compaction.
        compact_threshold = ((max_tokens as u128 * 4 / 5) as usize)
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
    fn no_override_returns_global_unchanged() {
        assert_eq!(effective_context_config(&global(), None), global());
    }

    #[test]
    fn each_field_falls_back_to_global_independently() {
        let ovr = ModelContextOverride {
            max_tokens: Some(1_000_000),
            ..Default::default()
        };
        let eff = effective_context_config(&global(), Some(&ovr));
        assert_eq!(eff.max_tokens, 1_000_000);
        assert_eq!(eff.compact_threshold, 160_000);
        assert_eq!(eff.compact_tail_tokens, 30_000);

        let ovr = ModelContextOverride {
            compact_threshold: Some(100_000),
            ..Default::default()
        };
        let eff = effective_context_config(&global(), Some(&ovr));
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
        let eff = effective_context_config(&global(), Some(&ovr));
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
        let eff = effective_context_config(&global(), Some(&ovr));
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
        let eff = effective_context_config(&global(), Some(&ovr));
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
        let eff = effective_context_config(&global(), Some(&ovr));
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
        let eff = effective_context_config(&global(), Some(&ovr));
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
        let eff = effective_context_config(&global(), Some(&ovr));
        assert_eq!(eff.compact_threshold, (usize::MAX as u128 * 4 / 5) as usize);
        assert!(eff.compact_threshold < eff.max_tokens);
    }

    #[test]
    fn huge_threshold_with_retain_percent_does_not_overflow() {
        let ovr = ModelContextOverride {
            max_tokens: Some(usize::MAX),
            compact_threshold: Some(usize::MAX - 1),
            retain_percent: Some(90),
        };
        let eff = effective_context_config(&global(), Some(&ovr));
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
        };
        let eff = effective_context_config(&global(), Some(&ovr));
        assert_eq!(eff.max_tokens, 1_000_000);
        assert_eq!(eff.compact_threshold, 800_000);
        assert_eq!(eff.compact_tail_tokens, 200_000);
    }
}
