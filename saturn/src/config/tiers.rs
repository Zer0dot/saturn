//! Model tier resolution: per-tier aliases → fully resolved genai model
//! strings, plus reasoning-effort parsing/validation.

use super::Config;

/// Resolved tier model strings + user-facing aliases (`GET /settings/tier-models`).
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
    /// Default tier's effort (`""` = not adjustable).
    pub reasoning_effort: String,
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
    /// Tiers from saturn.toml `[tiers]` alone, without DB overrides.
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
const EFFORTS_TO_XHIGH: &[&str] = &["off", "low", "medium", "high", "xhigh"];

/// Whether genai dispatches `model` to OpenAI's Responses endpoint.
pub(crate) fn uses_openai_responses(model: &str) -> bool {
    use genai::adapter::AdapterKind;
    matches!(AdapterKind::from_model(model), Ok(AdapterKind::OpenAIResp))
}

/// `id` without the `-YYYY-MM-DD` of a dated snapshot.
fn without_snapshot_date(id: &str) -> &str {
    let split = id.len().checked_sub("-YYYY-MM-DD".len());
    let Some((base, date)) = split.and_then(|at| id.split_at_checked(at)) else {
        return id;
    };
    let dated = date.bytes().enumerate().all(|(i, byte)| match i {
        0 | 5 | 8 => byte == b'-',
        _ => byte.is_ascii_digit(),
    });
    if dated {
        base
    } else {
        id
    }
}

/// Effort levels OpenAI documents for a bare id dispatched to Responses, or
/// `None` for any other name. Hand-kept: the Models API reports no efforts.
/// `off` is listed where `none` is accepted; unknown models get a safe subset.
pub(crate) fn openai_responses_efforts(model: &str) -> Option<&'static [&'static str]> {
    if model.contains("::") || !uses_openai_responses(model) {
        return None;
    }
    let id = without_snapshot_date(model);
    Some(match id {
        "gpt-5.1" => EFFORTS_STANDARD,
        "gpt-5.2" | "gpt-5.4" | "gpt-5.4-mini" | "gpt-5.4-nano" | "gpt-5.5" => EFFORTS_TO_XHIGH,
        "gpt-5.6" | "gpt-5.6-sol" | "gpt-5.6-terra" | "gpt-5.6-luna" | "gpt-6-sol"
        | "gpt-6-luna" | "gpt-6.1-terra" => EFFORTS_ALL,
        "gpt-6-astra" | "gpt-6.1-sol" | "gpt-6.3-astra" => EFFORTS_NO_OFF,
        "gpt-5.3-codex" => &["low", "medium", "high", "xhigh"],
        "gpt-5-pro" => &["high"],
        _ if id.ends_with("-pro") => &["medium", "high", "xhigh"],
        _ => EFFORTS_STANDARD_NO_OFF,
    })
}

/// The highest of `levels` (never empty) at or below `effort`, else the lowest.
pub(crate) fn closest_effort(levels: &[&'static str], effort: &str) -> &'static str {
    let rank = |level: &str| REASONING_EFFORTS.iter().position(|l| *l == level);
    let within = levels.iter().rfind(|level| rank(level) <= rank(effort));
    within.unwrap_or(&levels[0])
}

/// Effort levels a resolved model accepts, in canonical order; empty = not
/// adjustable. Discovery saying "no thinking" wins; otherwise a per-provider
/// table mirroring what dispatch sends. Unknown models get the standard set.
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
    if let Some(levels) = openai_responses_efforts(model) {
        return levels;
    }
    let adapter = AdapterKind::from_model(model);
    let builtin = super::models::builtin_row(model);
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
        Some(ProviderName::OpenAI) if matches!(adapter, Ok(AdapterKind::OpenAI)) => {
            let bare = model.rsplit("::").next().unwrap_or(model);
            if openai_chat_model_reasons(bare) {
                EFFORTS_STANDARD
            } else {
                &[]
            }
        }
        _ => match adapter {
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
    ["gpt-5", "o1", "o3", "o4"]
        .iter()
        .any(|p| bare.starts_with(p))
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

/// `ResolvedTiers` from per-tier aliases and a default-tier selector.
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

/// Dispatch clamps xhigh/max to high for providers that lack them.
pub fn is_valid_reasoning_effort(value: &str) -> bool {
    REASONING_EFFORTS.contains(&value)
}

/// Models that get an explicit adaptive-thinking extra_body: genai's opus
/// regex misses bare `claude-opus-5` (legacy budget body 400s), and only the
/// explicit body can carry `display:summarized`.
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
        || model.contains("haiku-5")
}

/// Models whose classifiers can decline (200 + `stop_reason:"refusal"`); they
/// send Anthropic's server-side `fallbacks` param. Subset of the shim set.
pub fn anthropic_wants_refusal_fallback(model: &str) -> bool {
    use genai::adapter::AdapterKind;
    if !matches!(AdapterKind::from_model(model), Ok(AdapterKind::Anthropic)) {
        return false;
    }
    model.contains("fable") || model.contains("mythos") || model.contains("opus-5")
}

/// Beta header sent only alongside the `fallbacks` param.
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

/// `thinking.budget_tokens` genai derives for (model, effort), or 0. Anthropic
/// rejects `max_tokens` at or under it. Mirrors genai's gate (only models
/// predating `output_config.effort`); keep in sync when bumping genai.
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
    use crate::model_discovery::DiscoveredModel;
    use crate::provider_keys::ProviderName;

    #[test]
    fn reasoning_effort_validation_and_explicit_off() {
        for v in ["off", "low", "medium", "high", "xhigh", "max"] {
            assert!(is_valid_reasoning_effort(v), "{v} must be accepted");
        }
        for v in ["", "minimal", "none", "HIGH", "ultra"] {
            assert!(!is_valid_reasoning_effort(v), "{v} must be rejected");
        }
        for (v, off) in [
            ("off", true),
            (" OFF ", true),
            ("none", true),
            ("", false),
            ("   ", false),
            ("medium", false),
        ] {
            assert_eq!(reasoning_effort_is_off(v), off, "{v:?}");
        }
    }

    #[test]
    fn middle_rule_prefers_medium_then_lower_middle_without_off() {
        for (levels, want) in [
            (EFFORTS_ALL, Some("medium")),
            (&["off", "low", "high"][..], Some("low")),
            (&["off", "low", "high", "xhigh", "max"], Some("high")),
            (&["high", "max"], Some("high")),
            (&["max"], Some("max")),
            (&["off"], None),
            (&[], None),
        ] {
            assert_eq!(middle_reasoning_effort(levels), want, "{levels:?}");
        }
        for (levels, stored, want) in [
            (EFFORTS_STANDARD, "high", Some("high")),
            (EFFORTS_STANDARD, "max", Some("medium")),
            (EFFORTS_NO_OFF, "off", Some("medium")),
            (&[], "high", None),
        ] {
            let got = normalize_tier_effort(levels, Some(stored));
            assert_eq!(got.as_deref(), want, "{levels:?} {stored}");
        }
    }

    #[test]
    fn model_effort_table_matches_dispatch_capabilities() {
        let found = |id: &str, provider, supports_thinking| DiscoveredModel {
            id: id.into(),
            display_name: id.into(),
            provider,
            max_input_tokens: None,
            max_output_tokens: None,
            supports_thinking,
        };
        let discovered = vec![
            found("openai::gpt-4o", ProviderName::OpenAI, None),
            found("openai::gpt-5.1", ProviderName::OpenAI, None),
            found("gpt-6-astra", ProviderName::OpenAI, None),
            found(
                "gemini::gemini-3.1-flash-lite",
                ProviderName::Gemini,
                Some(false),
            ),
        ];
        for (model, want) in [
            ("claude-opus-4-8", EFFORTS_ALL),
            ("claude-fable-5", EFFORTS_NO_OFF),
            ("claude-haiku-4-5", EFFORTS_STANDARD),
            ("claude-haiku-5-5", EFFORTS_NO_OFF),
            ("kimi-k2.6", EFFORTS_STANDARD),
            ("openai::kimi-k3", EFFORTS_STANDARD_NO_OFF),
            ("openai_resp::gpt-5.5", EFFORTS_ALL),
            ("openai::gpt-4o", &[]),
            ("openai::gpt-5.1", EFFORTS_STANDARD),
            ("openai::gpt-6-astra", &[]),
            ("openai_resp::gpt-6-astra", EFFORTS_ALL),
            ("gpt-5.1-2025-11-13", EFFORTS_STANDARD),
            ("gpt-5.2", EFFORTS_TO_XHIGH),
            ("gpt-5.4", EFFORTS_TO_XHIGH),
            ("gpt-5.4-mini", EFFORTS_TO_XHIGH),
            ("gpt-5.4-nano", EFFORTS_TO_XHIGH),
            ("gpt-5.5-2026-04-23", EFFORTS_TO_XHIGH),
            ("gpt-5.6", EFFORTS_ALL),
            ("gpt-5.6-sol", EFFORTS_ALL),
            ("gpt-5.6-terra", EFFORTS_ALL),
            ("gpt-5.6-luna", EFFORTS_ALL),
            ("gpt-6-sol", EFFORTS_ALL),
            ("gpt-6-luna", EFFORTS_ALL),
            ("gpt-6.1-terra", EFFORTS_ALL),
            ("gpt-6-astra", EFFORTS_NO_OFF),
            ("gpt-6.1-sol", EFFORTS_NO_OFF),
            ("gpt-6.3-astra", EFFORTS_NO_OFF),
            ("gpt-5.3-codex", &["low", "medium", "high", "xhigh"]),
            ("gpt-5-pro-2025-10-06", &["high"]),
            ("gpt-5.4-pro", &["medium", "high", "xhigh"]),
            ("gpt-6.2-sol", EFFORTS_STANDARD_NO_OFF),
            ("gpt-7-nova", EFFORTS_STANDARD_NO_OFF),
            ("gemini::gemini-3.1-flash-lite", &[]),
        ] {
            assert_eq!(model_reasoning_efforts(model, &discovered), want, "{model}");
        }
    }

    #[test]
    fn anthropic_shim_and_refusal_fallback_sets() {
        for (model, shim, fallback) in [
            ("claude-opus-5", true, true),
            ("claude-fable-5", true, true),
            ("claude-mythos-5", true, true),
            ("claude-sonnet-5", true, false),
            ("claude-haiku-5-5", true, false),
            ("claude-haiku-4-5", false, false),
            ("claude-opus-4-5", false, false),
            ("claude-opus-4-8", false, false),
            ("kimi-k3", false, false),
        ] {
            assert_eq!(anthropic_needs_adaptive_shim(model), shim, "{model}");
            assert_eq!(anthropic_wants_refusal_fallback(model), fallback, "{model}");
        }
    }

    /// A wrong 0 drops the output reservation and restores the adapter's
    /// 64K/128K default; effort support is version-parsed for newer models.
    #[test]
    fn legacy_thinking_budget_tracks_genais_effort_support_set() {
        for (model, effort, budget) in [
            ("claude-opus-4-5", "high", 0),
            ("claude-opus-4-6", "high", 0),
            ("claude-opus-4-7", "high", 0),
            ("claude-opus-4-8", "high", 0),
            ("claude-sonnet-4-6", "high", 0),
            ("claude-sonnet-5", "high", 0),
            ("claude-opus-5", "high", 0),
            ("claude-fable-5", "high", 0),
            ("claude-opus-4-9", "high", 0),
            ("claude-opus-5-2", "high", 0),
            ("claude-opus-4-1", "high", 24_000),
            ("claude-haiku-5-5", "high", 0),
            ("claude-haiku-4-5", "high", 24_000),
            ("claude-haiku-4-5", "medium", 8_000),
            ("claude-haiku-4-5", "low", 1_024),
            ("claude-haiku-4-5", "off", 0),
            ("kimi-k3", "high", 0),
        ] {
            let got = anthropic_legacy_thinking_budget(model, effort);
            assert_eq!(got, budget, "{model} {effort}");
        }
    }
}
