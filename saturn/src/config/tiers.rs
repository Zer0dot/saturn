//! Model tier resolution: per-tier aliases → fully resolved genai model
//! strings, plus reasoning-effort parsing/validation.

use super::Config;

/// Resolved tier model strings + user-facing aliases (`GET /settings/tier-models`).
/// Held in `Arc<RwLock<…>>` so settings-API updates apply on the very next turn.
#[derive(Debug, Clone)]
pub struct ResolvedTiers {
    /// Fully resolved genai model string per tier, e.g. `"claude-haiku-4-5"`.
    pub cheap: String,
    pub normal: String,
    pub powerful: String,
    /// Resolved model for the default tier (mirrors cheap/normal/powerful).
    pub default_model: String,
    /// User-facing alias strings as POSTed/configured; returned by GET.
    pub cheap_alias: String,
    pub normal_alias: String,
    pub powerful_alias: String,
    /// Which tier slot drives `default_model`: `cheap`/`normal`/`powerful`.
    pub default_tier: String,
    /// Default tier's effort (`""` = not adjustable); kept for the deprecated
    /// `/settings/reasoning-effort` alias and default-tier dispatch.
    pub reasoning_effort: String,
    /// Per-tier effort, normalized against the tier model's
    /// `model_reasoning_efforts`; `None` = model not adjustable.
    pub efforts: TierEfforts,
}

/// Per-tier reasoning effort; `None` = the tier's model is not adjustable.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct TierEfforts {
    pub cheap: Option<String>,
    pub normal: Option<String>,
    pub powerful: Option<String>,
}

impl TierEfforts {
    pub fn get(&self, tier: &str) -> Option<&Option<String>> {
        match tier {
            "cheap" => Some(&self.cheap),
            "normal" => Some(&self.normal),
            "powerful" => Some(&self.powerful),
            _ => None,
        }
    }
}

impl Config {
    /// Resolve the tier configuration into fully resolved model strings; used
    /// by startup (saturn.toml `[tiers]`) and the settings handler (DB overrides).
    pub fn resolve_tiers(&self) -> Result<ResolvedTiers, String> {
        build_resolved_tiers(
            self,
            &self.tiers.cheap,
            &self.tiers.normal,
            &self.tiers.powerful,
            &self.dispatcher.default_model,
            [None, None, None],
            &self.tiers.default_reasoning_effort,
            &[],
        )
    }
}

impl ResolvedTiers {
    /// Resolve a tier name to its model string. None = default.
    pub fn resolve(&self, tier: Option<&str>) -> Result<String, String> {
        match tier {
            None => Ok(self.default_model.clone()),
            Some("cheap") => Ok(self.cheap.clone()),
            Some("normal") => Ok(self.normal.clone()),
            Some("powerful") => Ok(self.powerful.clone()),
            Some(other) => Err(format!(
                "Invalid model tier '{}'. Must be one of: cheap, normal, powerful",
                other,
            )),
        }
    }

    /// Resolved model + effort per tier, default tier first so a model shared
    /// by several tiers takes the default tier's effort.
    fn tier_slots(&self) -> [(&str, &Option<String>); 4] {
        let default_effort = self.efforts.get(&self.default_tier).unwrap_or(&None);
        [
            (self.default_model.as_str(), default_effort),
            (self.cheap.as_str(), &self.efforts.cheap),
            (self.normal.as_str(), &self.efforts.normal),
            (self.powerful.as_str(), &self.efforts.powerful),
        ]
    }

    /// Effort for an agent with no effort of its own: no model -> default
    /// tier's; a model one of the tiers resolves to -> that tier's; any other
    /// model -> its middle level. `""` = unset.
    pub fn effort_for_model(
        &self,
        agent_model: Option<&str>,
        resolved_model: &str,
        discovered: &[crate::model_discovery::DiscoveredModel],
    ) -> String {
        if agent_model.is_none_or(str::is_empty) {
            return self.reasoning_effort.clone();
        }
        if let Some((_, effort)) = self
            .tier_slots()
            .into_iter()
            .find(|(m, _)| *m == resolved_model)
        {
            return effort.clone().unwrap_or_default();
        }
        middle_reasoning_effort(model_reasoning_efforts(resolved_model, discovered))
            .unwrap_or_default()
            .to_string()
    }
}

/// Canonical effort order; every capability list is an ordered subset.
pub const REASONING_EFFORTS: [&str; 6] = ["off", "low", "medium", "high", "xhigh", "max"];

const EFFORTS_ALL: &[&str] = &REASONING_EFFORTS;
const EFFORTS_NO_OFF: &[&str] = &["low", "medium", "high", "xhigh", "max"];
const EFFORTS_STANDARD: &[&str] = &["off", "low", "medium", "high"];
const EFFORTS_STANDARD_NO_OFF: &[&str] = &["low", "medium", "high"];

/// Effort levels a resolved model accepts, in canonical order; empty = not
/// adjustable. Discovery metadata wins where it says thinking is absent;
/// otherwise a per-provider table mirroring what dispatch actually sends
/// (`provider_chat_options`). Unknown/custom models get the standard set.
pub fn model_reasoning_efforts(
    model: &str,
    discovered: &[crate::model_discovery::DiscoveredModel],
) -> &'static [&'static str] {
    use crate::provider_keys::ProviderName;
    use genai::adapter::AdapterKind;

    let meta = crate::model_discovery::find_discovered_for_model(discovered, model);
    if meta.and_then(|m| m.supports_thinking) == Some(false) {
        return &[];
    }
    let bare = model.rsplit("::").next().unwrap_or(model);
    let builtin = super::BUILTIN_MODELS
        .iter()
        .find(|m| m.genai_name == model || m.id == model)
        .or_else(|| {
            super::BUILTIN_MODELS
                .iter()
                .find(|m| m.genai_name == bare || m.id == bare)
        });
    let provider = builtin
        .map(|m| m.provider)
        .or_else(|| meta.map(|m| m.provider));
    match provider {
        Some(ProviderName::Moonshot) => {
            if builtin.is_none_or(|m| m.supports_thinking_disable) {
                EFFORTS_STANDARD
            } else {
                EFFORTS_STANDARD_NO_OFF
            }
        }
        Some(ProviderName::OpenAI) if !model.starts_with("openai_resp::") => {
            if openai_chat_model_reasons(bare) {
                EFFORTS_STANDARD
            } else {
                &[]
            }
        }
        _ => match AdapterKind::from_model(model) {
            Ok(AdapterKind::Anthropic) => {
                if anthropic_needs_adaptive_shim(model) {
                    // "off" keeps adaptive thinking on these, so it isn't offered.
                    EFFORTS_NO_OFF
                } else if anthropic_legacy_thinking_budget(model, "high") > 0 {
                    // Budget models: xhigh/max yield the same budget as high.
                    EFFORTS_STANDARD
                } else {
                    EFFORTS_ALL
                }
            }
            Ok(AdapterKind::OpenAIResp) => EFFORTS_ALL,
            _ => EFFORTS_STANDARD,
        },
    }
}

/// OpenAI chat models that accept `reasoning_effort` (others 400 on it).
fn openai_chat_model_reasons(bare: &str) -> bool {
    bare.starts_with("gpt-5")
        || bare.starts_with("o1")
        || bare.starts_with("o3")
        || bare.starts_with("o4")
}

/// Middle rule: `medium` if offered, else the lower-middle of the levels
/// excluding `off`; `None` when nothing but `off` (or nothing) is offered.
pub fn middle_reasoning_effort(levels: &[&'static str]) -> Option<&'static str> {
    let on: Vec<&'static str> = levels.iter().copied().filter(|l| *l != "off").collect();
    if on.contains(&"medium") {
        return Some("medium");
    }
    on.get(on.len().checked_sub(1)? / 2).copied()
}

/// Normalize a stored/requested tier effort against the model's levels:
/// kept if supported, else the middle level; `None` for non-adjustable models.
pub fn normalize_tier_effort(levels: &[&'static str], stored: Option<&str>) -> Option<String> {
    match stored {
        Some(e) if levels.contains(&e) => Some(e.to_string()),
        _ => middle_reasoning_effort(levels).map(String::from),
    }
}

/// Build a `ResolvedTiers` from per-tier aliases + a default-tier selector; shared
/// by `Config::resolve_tiers` (saturn.toml) and `db::get_tier_settings` (DB overlay).
#[allow(clippy::too_many_arguments)]
pub fn build_resolved_tiers(
    config: &Config,
    cheap_alias: &str,
    normal_alias: &str,
    powerful_alias: &str,
    default_tier: &str,
    stored_efforts: [Option<&str>; 3],
    legacy_effort: &str,
    discovered: &[crate::model_discovery::DiscoveredModel],
) -> Result<ResolvedTiers, String> {
    let cheap = config.resolve_model(cheap_alias);
    let normal = config.resolve_model(normal_alias);
    let powerful = config.resolve_model(powerful_alias);

    let default_model = match default_tier {
        "cheap" => cheap.clone(),
        "normal" => normal.clone(),
        "powerful" => powerful.clone(),
        other => {
            return Err(format!(
                "Invalid default_tier '{}'. Must be one of: cheap, normal, powerful",
                other,
            ))
        }
    };

    // A tier with no stored effort inherits the legacy global default.
    let effort = |model: &str, stored: Option<&str>| {
        normalize_tier_effort(
            model_reasoning_efforts(model, discovered),
            Some(stored.unwrap_or(legacy_effort)),
        )
    };
    let efforts = TierEfforts {
        cheap: effort(&cheap, stored_efforts[0]),
        normal: effort(&normal, stored_efforts[1]),
        powerful: effort(&powerful, stored_efforts[2]),
    };
    let reasoning_effort = efforts
        .get(default_tier)
        .cloned()
        .flatten()
        .unwrap_or_default();

    Ok(ResolvedTiers {
        cheap,
        normal,
        powerful,
        default_model,
        cheap_alias: cheap_alias.to_string(),
        normal_alias: normal_alias.to_string(),
        powerful_alias: powerful_alias.to_string(),
        default_tier: default_tier.to_string(),
        reasoning_effort,
        efforts,
    })
}

/// Parse a stored reasoning-effort string into a genai effort; `""`/`"off"`/
/// `"none"` -> `None` (unset), other keywords reuse genai's own `FromStr`.
pub fn parse_reasoning_effort(value: &str) -> Option<genai::chat::ReasoningEffort> {
    match value.trim().to_ascii_lowercase().as_str() {
        "" | "off" | "none" => None,
        other => other.parse::<genai::chat::ReasoningEffort>().ok(),
    }
}

/// True if `value` is an accepted reasoning-effort setting (mirrors
/// `Config::is_valid_model_value`). xhigh/max are Anthropic-only tiers;
/// dispatch clamps them to high for other providers.
pub fn is_valid_reasoning_effort(value: &str) -> bool {
    matches!(value, "off" | "low" | "medium" | "high" | "xhigh" | "max")
}

/// Models that get an explicit adaptive-thinking extra_body instead of
/// genai's own model classification: genai's opus regex needs a
/// `claude-opus-<major>-<minor>` shape and misses the bare `claude-opus-5`
/// (legacy budget_tokens body → 400), and only the explicit body can carry
/// `display:summarized` — genai has no knob for thinking display.
pub fn anthropic_needs_adaptive_shim(model: &str) -> bool {
    use genai::adapter::AdapterKind;
    if !matches!(AdapterKind::from_model(model), Ok(AdapterKind::Anthropic)) {
        return false;
    }
    // "opus-5" cannot false-match "opus-4-5": the substring includes the dash.
    model.contains("fable")
        || model.contains("mythos")
        || model.contains("sonnet-5")
        || model.contains("opus-5")
}

/// Models whose safety classifiers can decline a request (HTTP 200 +
/// `stop_reason:"refusal"`, empty content). These opt into Anthropic's
/// server-side `fallbacks` param so a decline is transparently re-served by
/// the fallback model inside the same call. Subset of the adaptive-shim set.
pub fn anthropic_wants_refusal_fallback(model: &str) -> bool {
    use genai::adapter::AdapterKind;
    if !matches!(AdapterKind::from_model(model), Ok(AdapterKind::Anthropic)) {
        return false;
    }
    model.contains("fable") || model.contains("mythos") || model.contains("opus-5")
}

/// Beta header enabling the server-side `fallbacks` request param; sent
/// per-request, only alongside the param itself.
pub const ANTHROPIC_FALLBACK_BETA: &str = "server-side-fallback-2026-06-01";

/// `claude-opus-<major>-<minor>` at 4.7 or newer, matching genai's own
/// version parse so a future 4.9 isn't misread as a pre-effort model.
fn is_opus_4_7_or_higher(model: &str) -> bool {
    let Some(rest) = model.split("claude-opus-").nth(1) else {
        return false;
    };
    let mut parts = rest.split('-');
    let (Some(major), Some(minor)) = (parts.next(), parts.next()) else {
        return false;
    };
    match (major.parse::<u32>(), minor.parse::<u32>()) {
        (Ok(major), Ok(minor)) => (major, minor) >= (4, 7),
        _ => false,
    }
}

/// `thinking.budget_tokens` genai derives for this (model, effort) pair, or 0
/// when it emits none. Anthropic requires `max_tokens` to exceed the budget,
/// so a reservation at or under this value is rejected outright.
///
/// Mirrors genai's own gate: only models predating `output_config.effort` get
/// a legacy budget. Keep in sync when bumping genai or adding an Anthropic
/// model — a stale entry here silently drops the output reservation.
pub fn anthropic_legacy_thinking_budget(model: &str, effort: &str) -> u32 {
    use genai::adapter::AdapterKind;
    if !matches!(AdapterKind::from_model(model), Ok(AdapterKind::Anthropic)) {
        return 0;
    }
    const SUPPORTS_EFFORT: &[&str] = &["claude-opus-4-5", "claude-opus-4-6", "claude-sonnet-4-6"];
    let supports_effort = SUPPORTS_EFFORT.iter().any(|m| model.contains(m))
        || anthropic_needs_adaptive_shim(model)
        || is_opus_4_7_or_higher(model);
    if supports_effort {
        return 0;
    }
    match effort.trim().to_ascii_lowercase().as_str() {
        "minimal" | "low" => 1_024,
        "medium" => 8_000,
        "high" | "xhigh" | "max" => 24_000,
        _ => 0,
    }
}

/// True when the stored effort explicitly means no thinking (`off`/`none`) vs
/// `""` = never set. Matters for providers that think by default (Moonshot):
/// explicit off sends their disable dialect; unset is a no-op.
pub fn reasoning_effort_is_off(value: &str) -> bool {
    matches!(value.trim().to_ascii_lowercase().as_str(), "off" | "none")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reasoning_effort_accepts_all_anthropic_tiers() {
        for v in ["off", "low", "medium", "high", "xhigh", "max"] {
            assert!(is_valid_reasoning_effort(v), "{v} must be accepted");
        }
        for v in ["", "minimal", "none", "HIGH", "ultra"] {
            assert!(!is_valid_reasoning_effort(v), "{v} must be rejected");
        }
    }

    #[test]
    fn middle_rule_prefers_medium_then_lower_middle_without_off() {
        assert_eq!(middle_reasoning_effort(EFFORTS_ALL), Some("medium"));
        assert_eq!(
            middle_reasoning_effort(&["off", "low", "high"]),
            Some("low")
        );
        assert_eq!(
            middle_reasoning_effort(&["off", "low", "high", "xhigh", "max"]),
            Some("high")
        );
        assert_eq!(middle_reasoning_effort(&["high", "max"]), Some("high"));
        assert_eq!(middle_reasoning_effort(&["max"]), Some("max"));
        assert_eq!(middle_reasoning_effort(&["off"]), None);
        assert_eq!(middle_reasoning_effort(&[]), None);
    }

    #[test]
    fn model_effort_table_matches_dispatch_capabilities() {
        let none = Vec::new();
        assert_eq!(
            model_reasoning_efforts("claude-opus-4-8", &none),
            EFFORTS_ALL
        );
        assert_eq!(
            model_reasoning_efforts("claude-fable-5", &none),
            EFFORTS_NO_OFF
        );
        assert_eq!(
            model_reasoning_efforts("claude-haiku-4-5", &none),
            EFFORTS_STANDARD
        );
        assert_eq!(
            model_reasoning_efforts("kimi-k2.6", &none),
            EFFORTS_STANDARD
        );
        assert_eq!(
            model_reasoning_efforts("openai::kimi-k3", &none),
            EFFORTS_STANDARD_NO_OFF
        );
        assert_eq!(
            model_reasoning_efforts("openai_resp::gpt-5.5", &none),
            EFFORTS_ALL
        );
        // OpenAI chat models come from discovery; only reasoning families adjust.
        let openai = |id: &str| crate::model_discovery::DiscoveredModel {
            id: id.into(),
            display_name: id.into(),
            provider: crate::provider_keys::ProviderName::OpenAI,
            max_input_tokens: None,
            max_output_tokens: None,
            supports_thinking: None,
        };
        let oa = vec![openai("openai::gpt-4o"), openai("openai::gpt-5.1")];
        assert!(model_reasoning_efforts("openai::gpt-4o", &oa).is_empty());
        assert_eq!(
            model_reasoning_efforts("openai::gpt-5.1", &oa),
            EFFORTS_STANDARD
        );
        // Discovery saying "no thinking" wins over the table.
        let discovered = vec![crate::model_discovery::DiscoveredModel {
            id: "gemini::gemini-3.1-flash-lite".into(),
            display_name: "lite".into(),
            provider: crate::provider_keys::ProviderName::Gemini,
            max_input_tokens: None,
            max_output_tokens: None,
            supports_thinking: Some(false),
        }];
        assert!(model_reasoning_efforts("gemini::gemini-3.1-flash-lite", &discovered).is_empty());
    }

    #[test]
    fn normalize_keeps_supported_and_falls_back_to_middle() {
        assert_eq!(
            normalize_tier_effort(EFFORTS_STANDARD, Some("high")).as_deref(),
            Some("high")
        );
        assert_eq!(
            normalize_tier_effort(EFFORTS_STANDARD, Some("max")).as_deref(),
            Some("medium")
        );
        assert_eq!(
            normalize_tier_effort(EFFORTS_NO_OFF, Some("off")).as_deref(),
            Some("medium")
        );
        assert_eq!(normalize_tier_effort(&[], Some("high")), None);
    }

    #[test]
    fn adaptive_shim_covers_opus_5_but_not_opus_4x() {
        assert!(anthropic_needs_adaptive_shim("claude-opus-5"));
        assert!(anthropic_needs_adaptive_shim("claude-fable-5"));
        assert!(anthropic_needs_adaptive_shim("claude-sonnet-5"));
        // "opus-5" must not substring-match the 4.x family (incl. opus-4-5).
        assert!(!anthropic_needs_adaptive_shim("claude-opus-4-5"));
        assert!(!anthropic_needs_adaptive_shim("claude-opus-4-8"));
        // Non-Anthropic models never shim regardless of name.
        assert!(!anthropic_needs_adaptive_shim("kimi-k3"));
    }

    #[test]
    fn refusal_fallback_only_for_classifier_models() {
        assert!(anthropic_wants_refusal_fallback("claude-fable-5"));
        assert!(anthropic_wants_refusal_fallback("claude-mythos-5"));
        assert!(anthropic_wants_refusal_fallback("claude-opus-5"));
        // Sonnet 5 shims for adaptive but carries no refusal classifier.
        assert!(!anthropic_wants_refusal_fallback("claude-sonnet-5"));
        assert!(!anthropic_wants_refusal_fallback("claude-opus-4-8"));
        assert!(!anthropic_wants_refusal_fallback("claude-opus-4-5"));
        assert!(!anthropic_wants_refusal_fallback("kimi-k3"));
    }

    #[test]
    fn legacy_thinking_budget_tracks_genais_effort_support_set() {
        // Effort-capable models emit no legacy budget at any effort. Getting
        // this wrong drops the output reservation and restores the adapter's
        // 64K/128K default — the overflow this whole path exists to prevent.
        for m in [
            "claude-opus-4-5",
            "claude-opus-4-6",
            "claude-opus-4-7",
            "claude-opus-4-8",
            "claude-sonnet-4-6",
            "claude-sonnet-5",
            "claude-opus-5",
            "claude-fable-5",
        ] {
            assert_eq!(
                anthropic_legacy_thinking_budget(m, "high"),
                0,
                "{m} supports output_config.effort"
            );
        }

        // Version-parsed, so a model newer than this list still reads as
        // effort-capable rather than silently losing its reservation.
        assert_eq!(
            anthropic_legacy_thinking_budget("claude-opus-4-9", "high"),
            0
        );
        assert_eq!(
            anthropic_legacy_thinking_budget("claude-opus-5-2", "high"),
            0
        );
        // 4.6 and older predate effort.
        assert_eq!(
            anthropic_legacy_thinking_budget("claude-opus-4-1", "high"),
            24_000
        );

        // Pre-effort models scale their budget with the effort keyword.
        assert_eq!(
            anthropic_legacy_thinking_budget("claude-haiku-4-5", "high"),
            24_000
        );
        assert_eq!(
            anthropic_legacy_thinking_budget("claude-haiku-4-5", "medium"),
            8_000
        );
        assert_eq!(
            anthropic_legacy_thinking_budget("claude-haiku-4-5", "low"),
            1_024
        );
        // No effort means no thinking body at all.
        assert_eq!(
            anthropic_legacy_thinking_budget("claude-haiku-4-5", "off"),
            0
        );
        // Non-Anthropic never reaches this path.
        assert_eq!(anthropic_legacy_thinking_budget("kimi-k3", "high"), 0);
    }

    #[test]
    fn reasoning_effort_off_is_explicit_not_unset() {
        assert!(reasoning_effort_is_off("off"));
        assert!(reasoning_effort_is_off(" OFF "));
        assert!(reasoning_effort_is_off("none"));
        assert!(!reasoning_effort_is_off(""));
        assert!(!reasoning_effort_is_off("   "));
        assert!(!reasoning_effort_is_off("medium"));
    }
}
