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
    /// In-flight POST counter for `set_tier_models` / `delete_tier_model`.
    /// The SSE `tier_models_updated` handler skips its refetch while this is
    /// non-zero so the POST-success refetch is canonical. Without this gate
    /// the SSE refetch can overtake the POST refetch and write a stale
    /// read-path response, silently reverting the user's selection.
    pub tier_models_pending: u32,
    /// Same as `tier_models_pending`, for `set_default_tier`.
    pub default_tier_pending: u32,
    /// Same gate, for `set_default_reasoning_effort`.
    pub default_reasoning_effort_pending: u32,
}
