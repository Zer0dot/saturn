use serde::Deserialize;

/// One entry in `GET /models` — server-driven catalog of built-in aliases,
/// pinned versions, and custom-provider models. Operator `[models.*]`
/// aliases from `saturn.toml` are NOT enumerated.
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct ModelEntry {
    /// Selectable value — alias, pinned version, or custom-provider genai
    /// name; what `POST /agents` / `POST /settings/tier-models` accept.
    pub id: String,
    /// Fully-resolved genai model string (server resolves at dispatch time).
    #[allow(dead_code)]
    pub genai_name: String,
    /// BYOK slot that backs this entry; same string set as `/provider-keys`.
    pub provider: String,
    /// Human-readable display label.
    pub label: String,
    /// Picker `<optgroup>` bucket — provider family for built-ins, provider
    /// display name for custom models. Empty (older Saturn) → generic bucket.
    #[serde(default)]
    pub group: String,
    /// Server-computed snapshot: `true` iff `provider`'s BYOK slot is set.
    pub dispatchable: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ModelsResponse {
    pub models: Vec<ModelEntry>,
}

/// `(group heading, [(model id, display label)])` buckets for a grouped
/// `<select>`; aliased to keep clippy's `type_complexity` quiet.
pub type GroupedModels = Vec<(String, Vec<(String, String)>)>;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ModelsState {
    pub models: Vec<ModelEntry>,
    pub loaded: bool,
}

impl ModelsState {
    /// True once any entry (built-in or custom-provider) can dispatch.
    pub fn any_dispatchable(&self) -> bool {
        self.models.iter().any(|m| m.dispatchable)
    }

    /// Ids of currently-dispatchable entries (provider's BYOK slot is set).
    pub fn dispatchable_ids(&self) -> Vec<String> {
        self.models
            .iter()
            .filter(|m| m.dispatchable)
            .map(|m| m.id.clone())
            .collect()
    }

    /// Dispatchable entries bucketed by `group` in first-seen order (keeps
    /// built-ins above custom groups); empty `group` → "Models" bucket.
    pub fn dispatchable_grouped(&self) -> GroupedModels {
        let mut groups: GroupedModels = Vec::new();
        for m in self.models.iter().filter(|m| m.dispatchable) {
            let group = if m.group.is_empty() {
                "Models".to_string()
            } else {
                m.group.clone()
            };
            let entry = (m.id.clone(), m.label.clone());
            match groups.iter_mut().find(|(g, _)| g == &group) {
                Some((_, v)) => v.push(entry),
                None => groups.push((group, vec![entry])),
            }
        }
        groups
    }

    /// Display label for `id` across the full registry (dispatchable or not),
    /// so a tier pointing at a now-keyless model still shows its name.
    pub fn label_for(&self, id: &str) -> Option<String> {
        self.models
            .iter()
            .find(|m| m.id == id)
            .map(|m| m.label.clone())
    }
}

/// Spawn-gate signal: a BYOK key is set or any model (incl. custom-provider)
/// is dispatchable. Fails open while either bootstrap fetch is in flight.
pub fn can_spawn_agents(pk: &super::ProviderKeysState, models: &ModelsState) -> bool {
    !pk.loaded || !models.loaded || pk.summary.any_set() || models.any_dispatchable()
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
            // Tests reuse `provider` as the display group.
            group: provider.into(),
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
    fn dispatchable_grouped_buckets_by_group_and_skips_keyless() {
        let state = ModelsState {
            models: vec![
                entry("haiku", "Anthropic", true),
                entry("sonnet", "Anthropic", true),
                entry("glm-5.1", "OpenCode Go", true),
                entry("kimi", "Moonshot", false), // no key → excluded
            ],
            loaded: true,
        };
        let groups = state.dispatchable_grouped();
        // First-seen order: Anthropic before the custom group; kimi dropped.
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].0, "Anthropic");
        assert_eq!(
            groups[0].1,
            vec![
                ("haiku".to_string(), "haiku".to_string()),
                ("sonnet".to_string(), "sonnet".to_string()),
            ]
        );
        assert_eq!(groups[1].0, "OpenCode Go");
        assert_eq!(
            groups[1].1,
            vec![("glm-5.1".to_string(), "glm-5.1".to_string())]
        );
    }

    #[test]
    fn label_for_resolves_even_when_not_dispatchable() {
        let state = ModelsState {
            models: vec![entry("kimi", "Moonshot", false)],
            loaded: true,
        };
        assert_eq!(state.label_for("kimi"), Some("kimi".to_string()));
        assert_eq!(state.label_for("nope"), None);
    }

    #[test]
    fn can_spawn_with_custom_provider_model_but_no_builtin_key() {
        // Regression: a custom-provider-only setup must pass the spawn gate.
        let pk = crate::models::ProviderKeysState {
            summary: Default::default(),
            loaded: true,
        };
        let models = ModelsState {
            models: vec![
                entry("haiku", "anthropic", false),
                entry("openai::glm-5.1", "custom", true),
            ],
            loaded: true,
        };
        assert!(can_spawn_agents(&pk, &models));
    }

    #[test]
    fn cannot_spawn_when_nothing_dispatchable() {
        let pk = crate::models::ProviderKeysState {
            summary: Default::default(),
            loaded: true,
        };
        let models = ModelsState {
            models: vec![entry("haiku", "anthropic", false)],
            loaded: true,
        };
        assert!(!can_spawn_agents(&pk, &models));
    }

    #[test]
    fn can_spawn_fails_open_while_loading() {
        let pk_unloaded = crate::models::ProviderKeysState::default();
        let models_unloaded = ModelsState::default();
        let pk_loaded = crate::models::ProviderKeysState {
            summary: Default::default(),
            loaded: true,
        };
        let models_loaded = ModelsState {
            models: vec![],
            loaded: true,
        };
        assert!(can_spawn_agents(&pk_unloaded, &models_loaded));
        assert!(can_spawn_agents(&pk_loaded, &models_unloaded));
        assert!(!can_spawn_agents(&pk_loaded, &models_loaded));
    }

    #[test]
    fn can_spawn_with_builtin_key_even_before_models_refetch() {
        // A just-saved key flips the summary before /models refetches.
        let mut pk = crate::models::ProviderKeysState {
            summary: Default::default(),
            loaded: true,
        };
        pk.summary.set("openai", true);
        let models = ModelsState {
            models: vec![],
            loaded: true,
        };
        assert!(can_spawn_agents(&pk, &models));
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
