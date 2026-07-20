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
    /// Default reasoning effort (off/low/medium/high); dispatch fallback
    /// absent a per-agent override.
    pub reasoning_effort: String,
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
            &self.tiers.default_reasoning_effort,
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
}

/// Build a `ResolvedTiers` from per-tier aliases + a default-tier selector; shared
/// by `Config::resolve_tiers` (saturn.toml) and `db::get_tier_settings` (DB overlay).
pub fn build_resolved_tiers(
    config: &Config,
    cheap_alias: &str,
    normal_alias: &str,
    powerful_alias: &str,
    default_tier: &str,
    reasoning_effort: &str,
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

    Ok(ResolvedTiers {
        cheap,
        normal,
        powerful,
        default_model,
        cheap_alias: cheap_alias.to_string(),
        normal_alias: normal_alias.to_string(),
        powerful_alias: powerful_alias.to_string(),
        default_tier: default_tier.to_string(),
        reasoning_effort: reasoning_effort.to_string(),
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
/// `Config::is_valid_model_value`).
pub fn is_valid_reasoning_effort(value: &str) -> bool {
    matches!(value, "off" | "low" | "medium" | "high")
}

/// genai 0.6.5's Anthropic adapter routes reasoning through
/// `output_config.effort` + `thinking:{type:adaptive}` only for a hardcoded set
/// (opus-4.5/4.6, sonnet-4.6, opus>=4.7); Fable 5, Mythos 5, and Sonnet 5 fall
/// through to the legacy `thinking:{type:enabled,budget_tokens}` body, which
/// 400s on these always-on-thinking models. Detect them so the caller sends the
/// adaptive body itself. Remove once Saturn moves to genai 0.7.x.
pub fn anthropic_needs_adaptive_shim(model: &str) -> bool {
    use genai::adapter::AdapterKind;
    if !matches!(AdapterKind::from_model(model), Ok(AdapterKind::Anthropic)) {
        return false;
    }
    model.contains("fable") || model.contains("mythos") || model.contains("sonnet-5")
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
    fn reasoning_effort_off_is_explicit_not_unset() {
        assert!(reasoning_effort_is_off("off"));
        assert!(reasoning_effort_is_off(" OFF "));
        assert!(reasoning_effort_is_off("none"));
        assert!(!reasoning_effort_is_off(""));
        assert!(!reasoning_effort_is_off("   "));
        assert!(!reasoning_effort_is_off("medium"));
    }
}
