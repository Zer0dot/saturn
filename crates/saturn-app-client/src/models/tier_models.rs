use serde::{Deserialize, Serialize};

/// Three-tier model alias config. Matches `GET /settings/tier-models` —
/// strings only (server falls back to compile defaults on miss, so callers
/// always see populated aliases).
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct TierModels {
    #[serde(default)]
    pub cheap: String,
    #[serde(default)]
    pub normal: String,
    #[serde(default)]
    pub powerful: String,
    /// Per-tier reasoning effort (#463). Absent on older Saturn.
    #[serde(default)]
    pub efforts: Option<TierEfforts>,
}

/// `efforts` in `GET /settings/tier-models`; `None` = tier model is not
/// effort-adjustable.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct TierEfforts {
    #[serde(default)]
    pub cheap: Option<String>,
    #[serde(default)]
    pub normal: Option<String>,
    #[serde(default)]
    pub powerful: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum TierName {
    Cheap,
    #[default]
    Normal,
    Powerful,
}

impl TierName {
    pub fn as_str(&self) -> &'static str {
        match self {
            TierName::Cheap => "cheap",
            TierName::Normal => "normal",
            TierName::Powerful => "powerful",
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct DefaultTierResponse {
    pub tier: TierName,
}

/// Matches `GET /settings/reasoning-effort` — `{ "value": "off|low|medium|high" }`.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct ReasoningEffortResponse {
    pub value: String,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct TierModelsState {
    pub tiers: TierModels,
    pub default_tier: TierName,
    /// Global default reasoning effort (`off`/`low`/`medium`/`high`). Empty
    /// until the bootstrap fetch resolves.
    pub default_reasoning_effort: String,
    pub loaded: bool,
    /// In-flight POST counter; SSE `tier_models_updated` refetch skips while
    /// non-zero, else it may overtake the POST and revert to a stale read.
    pub tier_models_pending: u32,
    /// Same as `tier_models_pending`, for `set_default_tier`.
    pub default_tier_pending: u32,
    /// Same gate, for `set_default_reasoning_effort`.
    pub default_reasoning_effort_pending: u32,
}

impl TierModelsState {
    /// Model id an agent dispatches with: its own override, else the default
    /// tier's alias. Empty while the tier fetch is still in flight.
    pub fn effective_model(&self, agent_model: Option<&str>) -> String {
        match agent_model {
            Some(m) if !m.is_empty() => m.to_string(),
            _ => match self.default_tier {
                TierName::Cheap => self.tiers.cheap.clone(),
                TierName::Normal => self.tiers.normal.clone(),
                TierName::Powerful => self.tiers.powerful.clone(),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state() -> TierModelsState {
        TierModelsState {
            tiers: TierModels {
                cheap: "deepseek-v4-flash".into(),
                normal: "claude-sonnet-4-6".into(),
                powerful: "claude-opus-4-8".into(),
                ..Default::default()
            },
            default_tier: TierName::Cheap,
            ..Default::default()
        }
    }

    #[test]
    fn effective_model_prefers_the_agent_override() {
        assert_eq!(
            state().effective_model(Some("claude-opus-4-8")),
            "claude-opus-4-8"
        );
    }

    #[test]
    fn effective_model_falls_back_to_the_default_tier_alias() {
        assert_eq!(state().effective_model(None), "deepseek-v4-flash");
        // An empty override is the same "inherit" signal the picker writes.
        assert_eq!(state().effective_model(Some("")), "deepseek-v4-flash");
    }
}
