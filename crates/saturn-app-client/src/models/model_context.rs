use std::collections::HashMap;

use serde::Deserialize;

/// Sparse per-model override from `GET /settings/model-context`; unset
/// fields fall back to the global `[context]` values server-side.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct ModelContextOverride {
    #[serde(default)]
    pub max_tokens: Option<u64>,
    #[serde(default)]
    pub compact_threshold: Option<u64>,
    #[serde(default)]
    pub retain_percent: Option<u8>,
    #[serde(default)]
    pub max_output_tokens: Option<u64>,
}

impl ModelContextOverride {
    pub fn is_unset(&self) -> bool {
        self.max_tokens.is_none()
            && self.compact_threshold.is_none()
            && self.retain_percent.is_none()
            && self.max_output_tokens.is_none()
    }
}

/// Global `[context]` values riding along on the GET — UI placeholders.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct GlobalContextConfig {
    pub max_tokens: u64,
    pub compact_threshold: u64,
    pub compact_tail_tokens: u64,
}

impl Default for GlobalContextConfig {
    fn default() -> Self {
        // Server compile defaults; overwritten by the bootstrap fetch.
        Self {
            max_tokens: 200_000,
            compact_threshold: 160_000,
            compact_tail_tokens: 30_000,
        }
    }
}

/// Per-model blank-field defaults (seeded window, other-spelling override) —
/// what the server applies to a field left blank; shown as placeholders.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct DiscoveredContextDefaults {
    pub max_tokens: u64,
    pub compact_threshold: u64,
    /// Present when the server computed every field against the key's saved
    /// override; absent on older Saturn, whose threshold ignores a saved max.
    #[serde(default)]
    pub compact_tail_tokens: Option<u64>,
    /// The model's reported output limit; `None` = provider default.
    #[serde(default)]
    pub max_output_tokens: Option<u64>,
}

/// Wire shape of `GET /settings/model-context`.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct ModelContextResponse {
    #[serde(default)]
    pub overrides: HashMap<String, ModelContextOverride>,
    #[serde(default)]
    pub global: GlobalContextConfig,
    /// Absent on older Saturn — degrades to global placeholders.
    #[serde(default)]
    pub discovered: HashMap<String, DiscoveredContextDefaults>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ModelContextState {
    /// Keyed by resolved genai model string (the canonical override key).
    pub overrides: HashMap<String, ModelContextOverride>,
    pub global: GlobalContextConfig,
    /// Discovery-seeded per-model defaults, keyed like `overrides`.
    pub discovered: HashMap<String, DiscoveredContextDefaults>,
    pub loaded: bool,
    /// In-flight POST/DELETE counter; the SSE refetch skips while non-zero.
    pub pending: u32,
}

/// Effective blank-field defaults for one model's editor row; mirrors the
/// server's threshold seeding and clamp when it sent no computed tail.
pub fn placeholder_defaults_for(
    global: &GlobalContextConfig,
    discovered: Option<&DiscoveredContextDefaults>,
    override_max: Option<u64>,
) -> GlobalContextConfig {
    if let Some(d) = discovered {
        if let Some(compact_tail_tokens) = d.compact_tail_tokens {
            return GlobalContextConfig {
                max_tokens: d.max_tokens,
                compact_threshold: d.compact_threshold,
                compact_tail_tokens,
            };
        }
    }
    let blank_max = discovered
        .map(|d| d.max_tokens)
        .unwrap_or(global.max_tokens);
    let effective_max = override_max.unwrap_or(blank_max);
    let mut compact_threshold = match (discovered, override_max) {
        (Some(d), None) => d.compact_threshold,
        (Some(_), Some(max)) => discovered_threshold(max),
        (None, _) => global.compact_threshold,
    };
    if compact_threshold >= effective_max {
        compact_threshold = discovered_threshold(effective_max)
            .max(MIN_CONTEXT_TOKENS.min(effective_max.saturating_sub(1)));
    }
    GlobalContextConfig {
        max_tokens: blank_max,
        compact_threshold,
        compact_tail_tokens: global
            .compact_tail_tokens
            .min((compact_threshold as u128 * 9 / 10) as u64),
    }
}

/// Server's per-turn output reservation (`TURN_MAX_OUTPUT_TOKENS`).
const TURN_MAX_OUTPUT_TOKENS: u64 = 64_000;

/// Mirrors the server's `discovered_threshold`: 80% of the max, widened to
/// leave exactly the output reservation once that costs under half the window.
pub fn discovered_threshold(max_tokens: u64) -> u64 {
    let four_fifths = (max_tokens as u128 * 4 / 5) as u64;
    let widened = max_tokens.saturating_sub(TURN_MAX_OUTPUT_TOKENS);
    if widened > max_tokens / 2 {
        four_fifths.min(widened)
    } else {
        four_fifths
    }
}

/// Floor of any output limit dispatch sends; mirrors the server.
const MIN_OUTPUT_TOKENS: u64 = 1_024;

/// Seeded Claude thresholds never exceed this; mirrors the server.
const CLAUDE_SEEDED_THRESHOLD_CAP: u64 = 400_000;

/// Mirrors the server's `seeded_threshold`.
fn seeded_threshold(model: &str, max_tokens: u64) -> u64 {
    let bare = model.rsplit("::").next().unwrap_or(model);
    let name = bare.rsplit('/').next().unwrap_or(bare);
    let threshold = discovered_threshold(max_tokens);
    if name.starts_with("claude-") || name.contains(".claude-") {
        threshold.min(CLAUDE_SEEDED_THRESHOLD_CAP)
    } else {
        threshold
    }
}

/// Effective threshold dispatch uses for a typed max and blank threshold:
/// reseeded from that max when the model has a window, else the global one.
fn typed_max_threshold(
    model: &str,
    global: &GlobalContextConfig,
    seeded: bool,
    max_tokens: u64,
) -> u64 {
    let threshold = if seeded {
        seeded_threshold(model, max_tokens)
    } else {
        global.compact_threshold
    };
    if threshold < max_tokens {
        return threshold;
    }
    seeded_threshold(model, max_tokens).max(MIN_CONTEXT_TOKENS.min(max_tokens.saturating_sub(1)))
}

/// Apply a refetched `GET /settings/model-context` payload; skipped while a
/// local POST/DELETE is in flight (its own refetch supersedes this one).
pub fn apply_model_context_refetch(
    st: &mut ModelContextState,
    fresh: ModelContextResponse,
) -> bool {
    if st.pending > 0 {
        return false;
    }
    st.overrides = fresh.overrides;
    st.global = fresh.global;
    st.discovered = fresh.discovered;
    st.loaded = true;
    true
}

/// One settings row: a concrete dispatchable model. `key` is the canonical
/// override key.
#[derive(Debug, Clone, PartialEq)]
pub struct ModelContextRow {
    pub key: String,
    pub concrete_id: String,
    pub label: String,
}

impl ModelContextRow {
    /// Case-insensitive match on id, label, or canonical key.
    pub fn matches_query(&self, query: &str) -> bool {
        let q = query.trim().to_lowercase();
        if q.is_empty() {
            return true;
        }
        self.concrete_id.to_lowercase().contains(&q)
            || self.label.to_lowercase().contains(&q)
            || self.key.to_lowercase().contains(&q)
    }
}

/// Rows to show and whether to force-expand; `None` hides the group. A hit on
/// the provider label keeps the whole group.
pub fn provider_search_view(
    rows: &[ModelContextRow],
    provider_label: &str,
    query: &str,
) -> Option<(Vec<ModelContextRow>, bool)> {
    let q = query.trim().to_lowercase();
    if q.is_empty() {
        return Some((rows.to_vec(), false));
    }
    if provider_label.to_lowercase().contains(&q) {
        return Some((rows.to_vec(), true));
    }
    let matched: Vec<ModelContextRow> = rows
        .iter()
        .filter(|r| r.matches_query(query))
        .cloned()
        .collect();
    if matched.is_empty() {
        None
    } else {
        Some((matched, true))
    }
}

/// Built-in provider rows show only with a saved key or a pending catalog add.
pub fn builtin_row_visible(has_key: bool, pending: bool) -> bool {
    has_key || pending
}

/// Server floor for override token fields (mirrors the POST 400 validation).
const MIN_CONTEXT_TOKENS: u64 = 1000;

/// Server ceiling for a user-set output limit.
const MAX_OUTPUT_TOKENS: u64 = 1_000_000;

/// Parse the four override inputs (empty = unset) and apply the same
/// validation the server enforces, so bad values fail before the POST.
pub fn parse_override_inputs(
    model: &str,
    max_tokens: &str,
    compact_threshold: &str,
    retain_percent: &str,
    max_output_tokens: &str,
    global: &GlobalContextConfig,
    discovered: Option<&DiscoveredContextDefaults>,
) -> Result<ModelContextOverride, String> {
    let fallback_max = discovered.map_or(global.max_tokens, |d| d.max_tokens);
    let max_tokens = parse_field(max_tokens, "Context limit")?;
    let compact_threshold = parse_field(compact_threshold, "Compact threshold")?;
    let retain = parse_field(retain_percent, "Retained history %")?;
    let max_output_tokens = parse_field(max_output_tokens, "Max output")?;
    if matches!(max_tokens, Some(v) if v < MIN_CONTEXT_TOKENS) {
        return Err("Context limit must be at least 1000".into());
    }
    if matches!(compact_threshold, Some(v) if v < MIN_CONTEXT_TOKENS) {
        return Err("Compact threshold must be at least 1000".into());
    }
    let retain_percent = match retain {
        Some(p) if !(1..=90).contains(&p) => {
            return Err("Retained history % must be between 1 and 90".into())
        }
        Some(p) => Some(p as u8),
        None => None,
    };
    // Mirrors the server: POST replaces the whole override, so a
    // threshold-only value pairs with the caller's fallback max (the model's
    // discovered window, else the global default).
    if let Some(t) = compact_threshold {
        let effective_max = max_tokens.unwrap_or(fallback_max);
        if t >= effective_max {
            return Err("Compact threshold must be below the context limit".into());
        }
    }
    // Mirrors the server: output must fit the window above the threshold.
    if let Some(out) = max_output_tokens {
        let effective_max = max_tokens.unwrap_or(fallback_max);
        let threshold = compact_threshold.unwrap_or_else(|| match max_tokens {
            Some(max) => typed_max_threshold(model, global, discovered.is_some(), max),
            None => placeholder_defaults_for(global, discovered, None).compact_threshold,
        });
        if !(1..=MAX_OUTPUT_TOKENS).contains(&out)
            || out
                > effective_max
                    .saturating_sub(threshold)
                    .max(MIN_OUTPUT_TOKENS)
        {
            return Err(
                "Max output must be between 1 and the context limit minus the compact threshold"
                    .into(),
            );
        }
    }
    Ok(ModelContextOverride {
        max_tokens,
        compact_threshold,
        retain_percent,
        max_output_tokens,
    })
}

fn parse_field(s: &str, name: &str) -> Result<Option<u64>, String> {
    let t = s.trim();
    if t.is_empty() {
        return Ok(None);
    }
    t.parse::<u64>()
        .map(Some)
        .map_err(|_| format!("{name} must be a whole number"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows() -> Vec<ModelContextRow> {
        vec![
            ModelContextRow {
                key: "openai::kimi-k2.6".into(),
                concrete_id: "kimi-k2.6".into(),
                label: "Kimi K2.6 (Moonshot)".into(),
            },
            ModelContextRow {
                key: "claude-opus-4-8".into(),
                concrete_id: "claude-opus-4-8".into(),
                label: "Claude Opus 4.8".into(),
            },
        ]
    }

    fn discovered(max: u64, threshold: u64, tail: Option<u64>) -> DiscoveredContextDefaults {
        DiscoveredContextDefaults {
            max_tokens: max,
            compact_threshold: threshold,
            compact_tail_tokens: tail,
            max_output_tokens: None,
        }
    }

    fn global_of(max_tokens: u64) -> GlobalContextConfig {
        GlobalContextConfig {
            max_tokens,
            compact_threshold: max_tokens / 5 * 4,
            ..GlobalContextConfig::default()
        }
    }

    #[test]
    fn row_search_matches_id_label_key_and_provider_label() {
        let kimi = &rows()[0];
        for (query, hit) in [
            ("k2.6", true),
            ("MOONSHOT", true),
            ("openai::", true),
            ("kimi", true),
            ("", true),
            ("   ", true),
            ("sonnet", false),
        ] {
            assert_eq!(kimi.matches_query(query), hit, "{query:?}");
        }
        // (query, shown keys, force-expand); `None` hides the group.
        type View<'a> = Option<(&'a [&'a str], bool)>;
        let cases: [(&str, View); 4] = [
            (
                "  ",
                Some((&["openai::kimi-k2.6", "claude-opus-4-8"], false)),
            ),
            ("opus", Some((&["claude-opus-4-8"], true))),
            ("gemini", None),
            (
                "anthropic",
                Some((&["openai::kimi-k2.6", "claude-opus-4-8"], true)),
            ),
        ];
        for (query, want) in cases {
            let got: Option<(Vec<String>, bool)> =
                provider_search_view(&rows(), "Anthropic", query)
                    .map(|(shown, force)| (shown.into_iter().map(|r| r.key).collect(), force));
            let want =
                want.map(|(keys, force)| (keys.iter().map(|k| k.to_string()).collect(), force));
            assert_eq!(got, want, "{query:?}");
        }
        // A keyed provider without dispatchable models still renders idle.
        assert_eq!(
            provider_search_view(&[], "Anthropic", ""),
            Some((Vec::new(), false))
        );
    }

    #[test]
    fn builtin_row_visible_needs_key_or_pending_add() {
        for (has_key, pending, want) in [
            (true, false, true),
            (false, true, true),
            (true, true, true),
            (false, false, false),
        ] {
            assert_eq!(builtin_row_visible(has_key, pending), want);
        }
    }

    #[test]
    fn parse_override_inputs_values_and_blank_fields() {
        let global = global_of(200_000);
        let ovr = parse_override_inputs("m", "131072", "100000", "20", "30000", &global, None);
        let ovr = ovr.unwrap();
        assert_eq!(ovr.max_tokens, Some(131_072));
        assert_eq!(ovr.compact_threshold, Some(100_000));
        assert_eq!(ovr.retain_percent, Some(20));
        assert_eq!(ovr.max_output_tokens, Some(30_000));
        assert!(!ovr.is_unset());
        let blank = parse_override_inputs("m", "", "  ", "", "", &global, None).unwrap();
        assert!(blank.is_unset());
    }

    #[test]
    fn parse_override_inputs_mirrors_server_validation() {
        let opus = DiscoveredContextDefaults {
            max_output_tokens: Some(64_000),
            ..discovered(200_000, 136_000, Some(30_000))
        };
        let claude = "claude-opus-4-8";
        // (model, [max, threshold, retain %, max output], global max, discovered, ok)
        type Case<'a> = (
            &'a str,
            [&'a str; 4],
            u64,
            Option<&'a DiscoveredContextDefaults>,
            bool,
        );
        let cases: &[Case] = &[
            ("m", ["abc", "", "", ""], 200_000, None, false),
            ("m", ["0", "", "", ""], 200_000, None, false),
            ("m", ["", "0", "", ""], 200_000, None, false),
            // Server floor is 1000: 1–999 must fail locally, not as a 400.
            ("m", ["999", "", "", ""], 200_000, None, false),
            ("m", ["", "999", "", ""], 200_000, None, false),
            ("m", ["1000", "", "", ""], 200_000, None, true),
            ("m", ["2000", "1000", "", ""], 200_000, None, true),
            ("m", ["", "", "0", ""], 200_000, None, false),
            ("m", ["", "", "91", ""], 200_000, None, false),
            ("m", ["", "", "300", ""], 200_000, None, false),
            ("m", ["", "", "90", ""], 200_000, None, true),
            ("m", ["100000", "100000", "", ""], 200_000, None, false),
            // Threshold-only pairs with the fallback max; a typed max wins.
            ("m", ["", "250000", "", ""], 200_000, None, false),
            ("m", ["", "150000", "", ""], 200_000, None, true),
            ("m", ["300000", "250000", "", ""], 200_000, None, true),
            ("m", ["", "250000", "", ""], 400_000, None, true),
            // Output must fit the window above the threshold (200K, 160K).
            ("m", ["", "", "", "0"], 200_000, None, false),
            ("m", ["", "", "", "lots"], 200_000, None, false),
            ("m", ["", "", "", "40000"], 200_000, None, true),
            ("m", ["", "", "", "40001"], 200_000, None, false),
            ("m", ["", "100000", "", "100000"], 200_000, None, true),
            ("m", ["", "100000", "", "100001"], 200_000, None, false),
            (claude, ["", "", "", "64000"], 200_000, Some(&opus), true),
            (claude, ["", "", "", "100000"], 200_000, Some(&opus), false),
            // A typed max reseeds the threshold: Claude caps at 400K.
            (
                claude,
                ["1000000", "", "", "600000"],
                200_000,
                Some(&opus),
                true,
            ),
            (
                claude,
                ["1000000", "", "", "600001"],
                200_000,
                Some(&opus),
                false,
            ),
            (
                claude,
                ["150000", "", "", "64000"],
                200_000,
                Some(&opus),
                true,
            ),
            (
                claude,
                ["150000", "", "", "64001"],
                200_000,
                Some(&opus),
                false,
            ),
            // Dispatch always sends the output floor.
            ("m", ["10000", "9500", "", "1024"], 200_000, None, true),
            ("m", ["10000", "9500", "", "1025"], 200_000, None, false),
        ];
        for &(model, [max, threshold, retain, out], global_max, d, ok) in cases {
            let got = parse_override_inputs(
                model,
                max,
                threshold,
                retain,
                out,
                &global_of(global_max),
                d,
            );
            assert_eq!(
                got.is_ok(),
                ok,
                "{model} {max:?} {threshold:?} {retain:?} {out:?}"
            );
        }
    }

    #[test]
    fn deserializes_model_context_response() {
        let json = r#"{
            "overrides": {
                "claude-sonnet-4-6": { "max_tokens": 300000, "retain_percent": 20 },
                "gemini::g": { "max_output_tokens": 16000 }
            },
            "global": { "max_tokens": 200000, "compact_threshold": 160000, "compact_tail_tokens": 30000 },
            "discovered": { "gemini::g": { "max_tokens": 1000000, "compact_threshold": 800000,
                "max_output_tokens": 65536 } }
        }"#;
        let resp: ModelContextResponse = serde_json::from_str(json).unwrap();
        let ovr = &resp.overrides["claude-sonnet-4-6"];
        assert_eq!(ovr.max_tokens, Some(300_000));
        assert_eq!(ovr.compact_threshold, None);
        assert_eq!(ovr.retain_percent, Some(20));
        assert_eq!(resp.overrides["gemini::g"].max_output_tokens, Some(16_000));
        assert_eq!(resp.global.compact_tail_tokens, 30_000);
        let d = &resp.discovered["gemini::g"];
        assert_eq!((d.max_tokens, d.compact_threshold), (1_000_000, 800_000));
        assert_eq!(d.max_output_tokens, Some(65_536));
        // An older Saturn sends no `discovered` key.
        let old: ModelContextResponse = serde_json::from_str(r#"{ "overrides": {} }"#).unwrap();
        assert!(old.discovered.is_empty());
    }

    #[test]
    fn placeholder_defaults_mirror_the_server() {
        let global = GlobalContextConfig::default();
        // (discovered, saved max, expected [max, threshold, tail])
        let cases = [
            // A server-computed tail means every field is used as sent.
            (
                Some(discovered(200_000, 136_000, Some(30_000))),
                None,
                [200_000, 136_000, 30_000],
            ),
            (
                Some(discovered(200_000, 236_000, Some(47_200))),
                Some(300_000),
                [200_000, 236_000, 47_200],
            ),
            // Older Saturn: the sent threshold applies only to a blank max.
            (
                Some(discovered(500_000, 400_000, None)),
                None,
                [500_000, 400_000, 30_000],
            ),
            (
                Some(discovered(200_000, 136_000, None)),
                None,
                [200_000, 136_000, 30_000],
            ),
            (
                Some(discovered(200_000, 136_000, None)),
                Some(300_000),
                [200_000, 236_000, 30_000],
            ),
            (
                Some(discovered(500_000, 400_000, None)),
                Some(300_000),
                [500_000, 236_000, 30_000],
            ),
            (None, None, [200_000, 160_000, 30_000]),
            // A saved max below the global threshold clamps to 80% of it,
            // floored at MIN_CONTEXT_TOKENS just below the max.
            (None, Some(128_000), [200_000, 102_400, 30_000]),
            (None, Some(1200), [200_000, 1000, 900]),
            (None, Some(1000), [200_000, 999, 899]),
        ];
        for (d, saved_max, [max, threshold, tail]) in cases {
            let want = GlobalContextConfig {
                max_tokens: max,
                compact_threshold: threshold,
                compact_tail_tokens: tail,
            };
            assert_eq!(
                placeholder_defaults_for(&global, d.as_ref(), saved_max),
                want,
                "{d:?} {saved_max:?}"
            );
        }
        for (max, threshold) in [
            (200_000, 136_000),
            (128_000, 102_400),
            (1_000_000, 800_000),
            (300_000, 236_000),
        ] {
            assert_eq!(discovered_threshold(max), threshold);
        }
    }

    #[test]
    fn refetch_applies_only_when_no_local_write_pending() {
        let fresh = ModelContextResponse {
            discovered: HashMap::from([(
                "claude-nova-1".to_string(),
                discovered(500_000, 400_000, None),
            )]),
            ..Default::default()
        };
        let mut st = ModelContextState {
            pending: 1,
            ..Default::default()
        };
        assert!(!apply_model_context_refetch(&mut st, fresh.clone()));
        assert!(st.discovered.is_empty());
        assert!(!st.loaded);
        st.pending = 0;
        assert!(apply_model_context_refetch(&mut st, fresh));
        assert_eq!(st.discovered["claude-nova-1"].max_tokens, 500_000);
        assert!(st.loaded);
    }
}
