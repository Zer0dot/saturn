use serde::{Deserialize, Serialize};

/// `GET /settings/tier-models`; the server always fills every alias.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct TierModels {
    #[serde(default)]
    pub cheap: String,
    #[serde(default)]
    pub normal: String,
    #[serde(default)]
    pub powerful: String,
    /// Per-tier reasoning effort. Absent on older Saturn.
    #[serde(default)]
    pub efforts: Option<TierEfforts>,
}

impl TierModels {
    pub fn model(&self, tier: TierName) -> &str {
        match tier {
            TierName::Cheap => &self.cheap,
            TierName::Normal => &self.normal,
            TierName::Powerful => &self.powerful,
        }
    }

    /// `None` when the tier's model is not adjustable or `efforts` is absent.
    pub fn effort(&self, tier: TierName) -> Option<&str> {
        let efforts = self.efforts.as_ref()?;
        match tier {
            TierName::Cheap => efforts.cheap.as_deref(),
            TierName::Normal => efforts.normal.as_deref(),
            TierName::Powerful => efforts.powerful.as_deref(),
        }
    }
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
    pub const ALL: [Self; 3] = [Self::Cheap, Self::Normal, Self::Powerful];

    pub fn as_str(&self) -> &'static str {
        match self {
            TierName::Cheap => "cheap",
            TierName::Normal => "normal",
            TierName::Powerful => "powerful",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            TierName::Cheap => "Cheap",
            TierName::Normal => "Normal",
            TierName::Powerful => "Powerful",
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
    /// Empty until the bootstrap fetch resolves.
    pub default_reasoning_effort: String,
    pub loaded: bool,
    /// In-flight POSTs; the SSE refetch skips while non-zero or it may revert
    /// to a stale read. One counter per setting.
    pub tier_models_pending: u32,
    pub default_tier_pending: u32,
    pub default_reasoning_effort_pending: u32,
}

impl TierModelsState {
    /// Model id an agent dispatches with: its own override, else the default
    /// tier's alias. Empty while the tier fetch is still in flight.
    pub fn effective_model(&self, agent_model: Option<&str>) -> String {
        match agent_model {
            Some(m) if !m.is_empty() => m.to_string(),
            _ => self.tiers.model(self.default_tier).to_string(),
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
    fn tiers_and_efforts_read_by_name_and_absent_efforts_read_none() {
        let mut tiers = state().tiers;
        assert_eq!(
            TierName::ALL.map(|tier| tiers.model(tier)),
            ["deepseek-v4-flash", "claude-sonnet-4-6", "claude-opus-4-8"]
        );
        assert_eq!(TierName::ALL.map(|tier| tiers.effort(tier)), [None; 3]);
        tiers.efforts = Some(TierEfforts {
            cheap: None,
            normal: Some("high".into()),
            powerful: Some("max".into()),
        });
        assert_eq!(
            TierName::ALL.map(|tier| tiers.effort(tier)),
            [None, Some("high"), Some("max")]
        );
    }

    #[test]
    fn effective_model_prefers_the_override_then_the_default_tier_alias() {
        assert_eq!(
            state().effective_model(Some("claude-opus-4-8")),
            "claude-opus-4-8"
        );
        assert_eq!(state().effective_model(None), "deepseek-v4-flash");
        // An empty override is the same "inherit" signal the picker writes.
        assert_eq!(state().effective_model(Some("")), "deepseek-v4-flash");
    }
}
