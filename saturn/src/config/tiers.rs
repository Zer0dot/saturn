//! Model tier resolution: per-tier aliases → fully resolved genai model
//! strings, plus reasoning-effort parsing/validation.

use super::Config;

/// Resolved tier mappings. Carries both the resolved genai model strings
/// (used at dispatch time) and the user-facing aliases (returned by
/// `GET /api/v1/settings/tier-models` and the default-tier selector).
/// Constructed at startup from DB-backed overrides + `saturn.toml` defaults
/// and held in `Arc<RwLock<…>>` so live updates from the settings API are
/// visible to the dispatcher/executor on the very next turn.
#[derive(Debug, Clone)]
pub struct ResolvedTiers {
    /// Fully resolved genai model string for each tier — what the LLM
    /// dispatch uses. e.g. `"claude-haiku-4-5"`, `"openai::kimi-k2.6"`.
    pub cheap: String,
    pub normal: String,
    pub powerful: String,
    /// Resolved model for the currently-selected default tier. Mirrors
    /// one of `cheap`/`normal`/`powerful` depending on `default_tier`.
    pub default_model: String,
    /// User-facing alias strings as POSTed / configured. Returned by GET
    /// for round-trip POSTability.
    pub cheap_alias: String,
    pub normal_alias: String,
    pub powerful_alias: String,
    /// Which tier slot drives `default_model` — one of `cheap`/`normal`/`powerful`.
    pub default_tier: String,
    /// Global default reasoning effort (`off`/`low`/`medium`/`high`). Read at
    /// dispatch as the fallback when an agent has no per-agent override.
    pub reasoning_effort: String,
}

impl Config {
    /// Resolve the tier configuration into fully resolved model strings.
    /// Used by both startup (via saturn.toml `[tiers]`) and the runtime
    /// settings handler (via DB overrides — see `build_resolved_tiers`).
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

/// Build a `ResolvedTiers` from per-tier aliases + a default-tier selector.
/// Shared by `Config::resolve_tiers` (startup, saturn.toml-only path) and
/// `db::get_tier_settings` (startup + runtime, DB-overlay path).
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

/// Parse a stored/configured reasoning-effort string into a genai effort.
/// `""`/`"off"`/`"none"` -> `None` (thinking left unset); other keywords
/// (`"low"`/`"medium"`/`"high"`/…) reuse genai's own `FromStr`.
pub fn parse_reasoning_effort(value: &str) -> Option<genai::chat::ReasoningEffort> {
    match value.trim().to_ascii_lowercase().as_str() {
        "" | "off" | "none" => None,
        other => other.parse::<genai::chat::ReasoningEffort>().ok(),
    }
}

/// True if `value` is an accepted reasoning-effort setting. Used by the API
/// surfaces that accept an effort string (global default + per-agent override),
/// mirroring `Config::is_valid_model_value`.
pub fn is_valid_reasoning_effort(value: &str) -> bool {
    matches!(value, "off" | "low" | "medium" | "high")
}

/// True when the stored effort EXPLICITLY asks for no thinking (`off`/`none`),
/// as opposed to `""` = never set. The distinction matters for providers whose
/// models think by default (Moonshot): explicit off must send their disable
/// dialect, while unset stays a no-op.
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
