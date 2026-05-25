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

    pub fn from_str(s: &str) -> Option<Self> {
        match s {
            "cheap" => Some(TierName::Cheap),
            "normal" => Some(TierName::Normal),
            "powerful" => Some(TierName::Powerful),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct DefaultTierResponse {
    pub tier: TierName,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct TierModelsState {
    pub tiers: TierModels,
    pub default_tier: TierName,
    pub loaded: bool,
}

impl TierModelsState {
    pub fn set_alias(&mut self, tier: TierName, alias: String) {
        match tier {
            TierName::Cheap => self.tiers.cheap = alias,
            TierName::Normal => self.tiers.normal = alias,
            TierName::Powerful => self.tiers.powerful = alias,
        }
    }
}
