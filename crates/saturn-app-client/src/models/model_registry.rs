use serde::Deserialize;

/// One entry in Saturn's `GET /models` response. Server-driven model catalog —
/// supersedes the hardcoded alias table in `helpers/provider_models.rs` for
/// dropdown population. Operator `[models.*]` aliases are NOT enumerated in
/// v0; this is built-in CLI aliases only (`haiku/sonnet/opus/kimi`).
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct ModelEntry {
    /// The CLI alias the user types (`haiku`, `kimi`, ...). What `POST /agents`
    /// accepts in the `model` field, and what `POST /settings/tier-models`
    /// accepts as a tier alias.
    pub id: String,
    /// Fully-resolved genai model string. Visualizer doesn't dispatch on this
    /// directly today (server resolves alias → genai string at dispatch time),
    /// but keeping it lets us label the dropdown unambiguously when two
    /// providers ship aliases with similar display labels.
    #[allow(dead_code)]
    pub genai_name: String,
    /// BYOK slot that backs this entry. Same string set as `/provider-keys`.
    pub provider: String,
    /// Human-readable display label.
    pub label: String,
    /// Display grouping for the picker — the provider family for built-ins
    /// (`Anthropic`, `Moonshot (Kimi)`) or the provider's display name for
    /// custom-provider models (`OpenCode Go`). Drives the `<optgroup>` buckets
    /// so custom models read as their own provider instead of flat alongside
    /// built-ins. `#[serde(default)]` tolerates a Saturn build that predates
    /// the field (empty → a generic bucket).
    #[serde(default)]
    pub group: String,
    /// Server-computed snapshot: `true` iff `provider`'s BYOK slot is set.
    pub dispatchable: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ModelsResponse {
    pub models: Vec<ModelEntry>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ModelsState {
    pub models: Vec<ModelEntry>,
    pub loaded: bool,
}

impl ModelsState {
    /// Aliases (`id` field) for entries that are currently dispatchable —
    /// i.e. the provider's BYOK slot is populated server-side. Used by the
    /// tier dropdown to filter to "models the user can actually use right
    /// now."
    pub fn dispatchable_ids(&self) -> Vec<String> {
        self.models
            .iter()
            .filter(|m| m.dispatchable)
            .map(|m| m.id.clone())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(id: &str, provider: &str, dispatchable: bool) -> ModelEntry {
        ModelEntry {
            id: id.into(),
            genai_name: format!("{provider}::{id}"),
            provider: provider.into(),
            label: id.into(),
            dispatchable,
        }
    }

    #[test]
    fn dispatchable_ids_filters_by_flag() {
        let state = ModelsState {
            models: vec![
                entry("haiku", "anthropic", true),
                entry("sonnet", "anthropic", true),
                entry("kimi", "moonshot", false),
                entry("opus", "anthropic", true),
            ],
            loaded: true,
        };
        assert_eq!(state.dispatchable_ids(), vec!["haiku", "sonnet", "opus"]);
    }

    #[test]
    fn dispatchable_ids_empty_when_no_keys() {
        let state = ModelsState {
            models: vec![
                entry("haiku", "anthropic", false),
                entry("kimi", "moonshot", false),
            ],
            loaded: true,
        };
        assert!(state.dispatchable_ids().is_empty());
    }

    #[test]
    fn deserializes_models_response() {
        let json = r#"{
            "models": [
                {
                    "id": "haiku",
                    "genai_name": "claude-haiku-4-5",
                    "provider": "anthropic",
                    "label": "Claude Haiku 4.5",
                    "dispatchable": true
                },
                {
                    "id": "kimi",
                    "genai_name": "openai::kimi-k2.6",
                    "provider": "moonshot",
                    "label": "Kimi K2.6 (Moonshot)",
                    "dispatchable": false
                }
            ]
        }"#;
        let resp: ModelsResponse = serde_json::from_str(json).unwrap();
        assert_eq!(resp.models.len(), 2);
        assert_eq!(resp.models[0].id, "haiku");
        assert!(resp.models[0].dispatchable);
        assert_eq!(resp.models[1].provider, "moonshot");
        assert!(!resp.models[1].dispatchable);
    }
}
