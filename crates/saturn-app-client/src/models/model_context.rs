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

/// Effective blank-field defaults for one model's editor row. The max
/// placeholder is the blank-max default (the server's entry, else global).
/// Current Saturn computes the threshold and tail against the saved override,
/// so they are used as sent; otherwise the threshold mirrors the server —
/// the sent value without a saved max, else seeded off the saved max with
/// [`discovered_threshold`], clamped below the effective max — and the tail
/// is the global one, capped at 90% of that threshold like dispatch.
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

/// Search view for one provider's model rows: `None` hides the group (a
/// non-empty query matched nothing here); `Some((rows, force_open))` gives the
/// rows to show and whether the group must auto-expand. Empty query keeps every
/// row and leaves expansion to the group's own toggle. A hit on the provider
/// label keeps the whole group so "anthropic" surfaces the Anthropic models.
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

/// Whether a built-in BYOK provider's row should render. Rows show only for
/// configured providers: a saved key, or an ephemeral pending entry (a built-in
/// just added from the catalog, awaiting its first key save). Keyless built-ins
/// are hidden — reachable again via "+ Add provider".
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

    fn row() -> ModelContextRow {
        ModelContextRow {
            key: "openai::kimi-k2.6".into(),
            concrete_id: "kimi-k2.6".into(),
            label: "Kimi K2.6 (Moonshot)".into(),
        }
    }

    #[test]
    fn matches_query_hits_id_label_and_key() {
        assert!(row().matches_query("k2.6"));
        assert!(row().matches_query("MOONSHOT"));
        assert!(row().matches_query("openai::"));
        assert!(row().matches_query("kimi"));
        assert!(!row().matches_query("sonnet"));
    }

    #[test]
    fn matches_query_empty_matches_everything() {
        assert!(row().matches_query(""));
        assert!(row().matches_query("   "));
    }

    fn rows() -> Vec<ModelContextRow> {
        vec![
            row(),
            ModelContextRow {
                key: "claude-opus-4-8".into(),
                concrete_id: "claude-opus-4-8".into(),
                label: "Claude Opus 4.8".into(),
            },
        ]
    }

    #[test]
    fn provider_search_view_empty_query_keeps_all_collapsed() {
        let (shown, force) = provider_search_view(&rows(), "Anthropic", "  ").unwrap();
        assert_eq!(shown.len(), 2);
        assert!(!force);
    }

    #[test]
    fn provider_search_view_filters_and_force_expands() {
        let (shown, force) = provider_search_view(&rows(), "Anthropic", "opus").unwrap();
        assert_eq!(shown.len(), 1);
        assert_eq!(shown[0].key, "claude-opus-4-8");
        assert!(force);
    }

    #[test]
    fn provider_search_view_hides_group_on_no_match() {
        assert!(provider_search_view(&rows(), "Anthropic", "gemini").is_none());
    }

    #[test]
    fn provider_search_view_provider_label_hit_keeps_all_rows() {
        let (shown, force) = provider_search_view(&rows(), "Anthropic", "anthropic").unwrap();
        assert_eq!(shown.len(), 2);
        assert!(force);
    }

    #[test]
    fn provider_search_view_modelless_group_stays_visible_when_idle() {
        // A visible group with no dispatchable models yet (e.g. keyed built-in
        // awaiting its first model) still renders under an empty query.
        assert_eq!(
            provider_search_view(&[], "Anthropic", ""),
            Some((Vec::new(), false))
        );
    }

    #[test]
    fn builtin_row_visible_only_for_configured() {
        assert!(builtin_row_visible(true, false));
        assert!(builtin_row_visible(false, true));
        assert!(builtin_row_visible(true, true));
        assert!(!builtin_row_visible(false, false));
    }

    fn global_of(max_tokens: u64) -> GlobalContextConfig {
        GlobalContextConfig {
            max_tokens,
            compact_threshold: max_tokens / 5 * 4,
            ..GlobalContextConfig::default()
        }
    }

    #[test]
    fn parse_override_inputs_bounds_max_output_by_threshold_headroom() {
        let parse = |max, threshold, out| {
            parse_override_inputs("m", max, threshold, "", out, &global_of(200_000), None)
        };
        let ovr = parse("", "", "32000").unwrap();
        assert_eq!(ovr.max_output_tokens, Some(32_000));
        assert!(!ovr.is_unset());
        assert!(parse("", "", "0").is_err());
        assert!(parse("", "", "40000").is_ok());
        assert!(
            parse("", "", "40001").is_err(),
            "200K window, 160K threshold"
        );
        assert!(parse("", "100000", "100000").is_ok());
        assert!(parse("", "100000", "100001").is_err());
        assert!(parse("", "", "lots").is_err());
        let discovered = DiscoveredContextDefaults {
            max_tokens: 200_000,
            compact_threshold: 136_000,
            compact_tail_tokens: Some(30_000),
            max_output_tokens: Some(64_000),
        };
        let global = global_of(200_000);
        let opus = |out| {
            parse_override_inputs(
                "claude-opus-4-8",
                "",
                "",
                "",
                out,
                &global,
                Some(&discovered),
            )
        };
        assert!(opus("64000").is_ok());
        assert!(opus("100000").is_err());
        let typed = |max, out| {
            parse_override_inputs(
                "claude-opus-4-8",
                max,
                "",
                "",
                out,
                &global,
                Some(&discovered),
            )
        };
        assert!(typed("1000000", "600000").is_ok());
        assert!(
            typed("1000000", "600001").is_err(),
            "reseeded at Claude's 400K"
        );
        assert!(typed("150000", "64000").is_ok());
        assert!(typed("150000", "64001").is_err(), "reseeded at 86K");
        let thin = |out| parse_override_inputs("m", "10000", "9500", "", out, &global, None);
        assert!(thin("1024").is_ok(), "dispatch sends the floor");
        assert!(thin("1025").is_err());
    }

    #[test]
    fn deserializes_output_limit_fields() {
        let json = r#"{
            "overrides": { "gemini::g": { "max_output_tokens": 16000 } },
            "discovered": { "gemini::g": { "max_tokens": 1000000, "compact_threshold": 800000,
                "max_output_tokens": 65536 } }
        }"#;
        let resp: ModelContextResponse = serde_json::from_str(json).unwrap();
        assert_eq!(resp.overrides["gemini::g"].max_output_tokens, Some(16_000));
        assert_eq!(resp.discovered["gemini::g"].max_output_tokens, Some(65_536));
    }

    #[test]
    fn parse_override_inputs_empty_fields_are_unset() {
        let ovr = parse_override_inputs("m", "", "  ", "", "", &global_of(200_000), None).unwrap();
        assert!(ovr.max_tokens.is_none());
        assert!(ovr.compact_threshold.is_none());
        assert!(ovr.retain_percent.is_none());
    }

    #[test]
    fn parse_override_inputs_parses_and_validates() {
        let ovr =
            parse_override_inputs("m", "131072", "100000", "20", "", &global_of(200_000), None)
                .unwrap();
        assert_eq!(ovr.max_tokens, Some(131_072));
        assert_eq!(ovr.compact_threshold, Some(100_000));
        assert_eq!(ovr.retain_percent, Some(20));

        assert!(parse_override_inputs("m", "abc", "", "", "", &global_of(200_000), None).is_err());
        assert!(parse_override_inputs("m", "0", "", "", "", &global_of(200_000), None).is_err());
        assert!(parse_override_inputs("m", "", "0", "", "", &global_of(200_000), None).is_err());
        // Server floor is 1000; 1–999 must fail locally, not as a server 400.
        assert!(parse_override_inputs("m", "999", "", "", "", &global_of(200_000), None).is_err());
        assert!(parse_override_inputs("m", "", "999", "", "", &global_of(200_000), None).is_err());
        assert!(parse_override_inputs("m", "1000", "", "", "", &global_of(200_000), None).is_ok());
        assert!(
            parse_override_inputs("m", "2000", "1000", "", "", &global_of(200_000), None).is_ok()
        );
        assert!(parse_override_inputs("m", "", "", "0", "", &global_of(200_000), None).is_err());
        assert!(parse_override_inputs("m", "", "", "91", "", &global_of(200_000), None).is_err());
        assert!(parse_override_inputs("m", "", "", "300", "", &global_of(200_000), None).is_err());
        assert!(
            parse_override_inputs("m", "100000", "100000", "", "", &global_of(200_000), None)
                .is_err()
        );
        assert!(parse_override_inputs("m", "", "", "90", "", &global_of(200_000), None).is_ok());
    }

    #[test]
    fn parse_override_inputs_threshold_only_checks_fallback_max() {
        // Threshold-only replaces the override, so it pairs with the caller's
        // fallback max (discovered window, else global); an explicit max in
        // the same save wins over the fallback.
        assert!(
            parse_override_inputs("m", "", "250000", "", "", &global_of(200_000), None).is_err()
        );
        assert!(
            parse_override_inputs("m", "", "150000", "", "", &global_of(200_000), None).is_ok()
        );
        assert!(
            parse_override_inputs("m", "300000", "250000", "", "", &global_of(200_000), None)
                .is_ok()
        );
        // Discovered window as fallback admits thresholds past the global.
        assert!(
            parse_override_inputs("m", "", "250000", "", "", &global_of(400_000), None).is_ok()
        );
    }

    #[test]
    fn deserializes_model_context_response() {
        // No `discovered` key (older Saturn) — must default to empty.
        let json = r#"{
            "overrides": { "claude-sonnet-4-6": { "max_tokens": 300000, "retain_percent": 20 } },
            "global": { "max_tokens": 200000, "compact_threshold": 160000, "compact_tail_tokens": 30000 }
        }"#;
        let resp: ModelContextResponse = serde_json::from_str(json).unwrap();
        let ovr = &resp.overrides["claude-sonnet-4-6"];
        assert_eq!(ovr.max_tokens, Some(300_000));
        assert_eq!(ovr.compact_threshold, None);
        assert_eq!(ovr.retain_percent, Some(20));
        assert_eq!(resp.global.compact_tail_tokens, 30_000);
        assert!(resp.discovered.is_empty());
    }

    #[test]
    fn deserializes_discovered_defaults() {
        let json = r#"{
            "overrides": {},
            "global": { "max_tokens": 200000, "compact_threshold": 160000, "compact_tail_tokens": 30000 },
            "discovered": { "claude-nova-1": { "max_tokens": 500000, "compact_threshold": 400000 } }
        }"#;
        let resp: ModelContextResponse = serde_json::from_str(json).unwrap();
        let d = &resp.discovered["claude-nova-1"];
        assert_eq!(d.max_tokens, 500_000);
        assert_eq!(d.compact_threshold, 400_000);
    }

    #[test]
    fn placeholder_defaults_prefer_discovered_and_keep_global_tail() {
        let global = GlobalContextConfig::default();
        let d = DiscoveredContextDefaults {
            max_tokens: 500_000,
            compact_threshold: 400_000,
            compact_tail_tokens: None,
            max_output_tokens: None,
        };
        let seeded = placeholder_defaults_for(&global, Some(&d), None);
        assert_eq!(seeded.max_tokens, 500_000);
        assert_eq!(seeded.compact_threshold, 400_000);
        assert_eq!(seeded.compact_tail_tokens, global.compact_tail_tokens);
        // No discovered entry falls back to the global placeholders wholesale.
        assert_eq!(placeholder_defaults_for(&global, None, None), global);
    }

    #[test]
    fn placeholder_uses_the_servers_seeded_threshold_not_four_fifths() {
        // A seeded 200k window: dispatch widens to leave the 64k reservation.
        let global = GlobalContextConfig::default();
        let d = DiscoveredContextDefaults {
            max_tokens: 200_000,
            compact_threshold: 136_000,
            compact_tail_tokens: Some(30_000),
            max_output_tokens: None,
        };
        let shown = placeholder_defaults_for(&global, Some(&d), None);
        assert_eq!(shown.max_tokens, 200_000);
        assert_eq!(shown.compact_threshold, 136_000);
        assert_eq!(shown.compact_tail_tokens, 30_000);
        // Current Saturn already applied any saved max to the threshold and
        // any inherited retain to the tail.
        let d = DiscoveredContextDefaults {
            compact_threshold: 236_000,
            compact_tail_tokens: Some(47_200),
            ..d
        };
        let shown = placeholder_defaults_for(&global, Some(&d), Some(300_000));
        assert_eq!(shown.compact_threshold, 236_000);
        assert_eq!(shown.compact_tail_tokens, 47_200);
        // Older Saturn (no tail): the sent threshold applies only to a blank
        // max; a saved max reseeds it like dispatch.
        let old = DiscoveredContextDefaults {
            max_tokens: 200_000,
            compact_threshold: 136_000,
            compact_tail_tokens: None,
            max_output_tokens: None,
        };
        let shown = placeholder_defaults_for(&global, Some(&old), None);
        assert_eq!(shown.compact_threshold, 136_000);
        let shown = placeholder_defaults_for(&global, Some(&old), Some(300_000));
        assert_eq!(shown.compact_threshold, 236_000);
    }

    #[test]
    fn discovered_threshold_matches_the_server() {
        assert_eq!(discovered_threshold(200_000), 136_000);
        assert_eq!(discovered_threshold(128_000), 102_400);
        assert_eq!(discovered_threshold(1_000_000), 800_000);
        assert_eq!(discovered_threshold(300_000), 236_000);
    }

    #[test]
    fn placeholder_threshold_tracks_saved_max_override() {
        let global = GlobalContextConfig::default();
        let d = DiscoveredContextDefaults {
            max_tokens: 500_000,
            compact_threshold: 400_000,
            compact_tail_tokens: None,
            max_output_tokens: None,
        };
        // Older Saturn: seed the threshold off the *effective* max (the
        // override) the way the server does.
        let seeded = placeholder_defaults_for(&global, Some(&d), Some(300_000));
        assert_eq!(seeded.max_tokens, 500_000, "blank-max default unchanged");
        assert_eq!(seeded.compact_threshold, 236_000);

        // No discovery: an override max below the global threshold clamps the
        // effective threshold to 80% of it, matching the server.
        let seeded = placeholder_defaults_for(&global, None, Some(128_000));
        assert_eq!(seeded.compact_threshold, 102_400);
    }

    #[test]
    fn placeholder_clamp_floors_at_min_context_tokens() {
        // Mirrors the server clamp floor: 80% of a tiny effective max is
        // raised to MIN_CONTEXT_TOKENS (capped just below the max).
        let global = GlobalContextConfig::default();
        let seeded = placeholder_defaults_for(&global, None, Some(1000));
        assert_eq!(seeded.compact_threshold, 999);
        let seeded = placeholder_defaults_for(&global, None, Some(1200));
        assert_eq!(seeded.compact_threshold, 1000);
    }

    #[test]
    fn refetch_applies_only_when_no_local_write_pending() {
        let fresh = ModelContextResponse {
            overrides: HashMap::new(),
            global: GlobalContextConfig::default(),
            discovered: HashMap::from([(
                "claude-nova-1".to_string(),
                DiscoveredContextDefaults {
                    max_tokens: 500_000,
                    compact_threshold: 400_000,
                    compact_tail_tokens: None,
                    max_output_tokens: None,
                },
            )]),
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
