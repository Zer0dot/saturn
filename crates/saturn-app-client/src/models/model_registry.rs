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
    /// Stable custom-provider id backing this entry; absent for built-ins and
    /// older payloads. Groups custom rows by id so same-named or renamed
    /// providers stay separate; grouping falls back to `group` when absent.
    #[serde(default)]
    pub provider_id: Option<String>,
    /// Server-computed snapshot: `true` iff `provider`'s BYOK slot is set.
    pub dispatchable: bool,
    /// Floating tier shortcut (always-latest) vs pinned version/custom model.
    #[serde(default)]
    pub is_alias: bool,
    /// Context window from provider discovery; absent on older Saturn or
    /// models without discovered metadata.
    #[serde(default)]
    pub max_input_tokens: Option<u64>,
    /// Max output tokens from provider discovery; same absence semantics.
    #[serde(default)]
    pub max_output_tokens: Option<u64>,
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

    /// One row per concrete dispatchable model, keyed by `genai_name`;
    /// floating aliases collapse into their target's row (registry order).
    pub fn model_context_rows(&self) -> Vec<super::ModelContextRow> {
        let mut rows: Vec<super::ModelContextRow> = Vec::new();
        for m in self.models.iter().filter(|m| m.dispatchable) {
            match rows.iter_mut().find(|r| r.key == m.genai_name) {
                Some(row) => {
                    if m.is_alias {
                        row.aliases.push(m.id.clone());
                    } else if row.concrete_id.is_empty() {
                        // Alias arrived first (registry order); backfill concrete.
                        row.concrete_id = m.id.clone();
                        row.label = m.label.clone();
                    }
                }
                None => {
                    let (concrete_id, label, aliases) = if m.is_alias {
                        (String::new(), m.label.clone(), vec![m.id.clone()])
                    } else {
                        (m.id.clone(), m.label.clone(), Vec::new())
                    };
                    rows.push(super::ModelContextRow {
                        key: m.genai_name.clone(),
                        concrete_id,
                        label,
                        aliases,
                    });
                }
            }
        }
        // Alias-only groups (target row not dispatchable) show the key itself.
        for row in &mut rows {
            if row.concrete_id.is_empty() {
                row.concrete_id = row.key.clone();
            }
        }
        rows
    }

    /// Dispatchable context rows grouped by BYOK provider id; groups and rows
    /// keep registry first-seen order. `key`-shared entries carry one provider.
    pub fn model_context_rows_by_provider(&self) -> Vec<(String, Vec<super::ModelContextRow>)> {
        let mut groups: Vec<(String, Vec<super::ModelContextRow>)> = Vec::new();
        for row in self.model_context_rows() {
            let backing = self.models.iter().find(|m| m.genai_name == row.key);
            // Custom-provider models all report provider "custom"; split them by
            // provider id so two same-named (or renamed) providers stay apart,
            // falling back to display group for older key-less payloads.
            let group_key = match backing {
                Some(m) if m.provider == "custom" => match &m.provider_id {
                    Some(id) if !id.is_empty() => id.clone(),
                    _ => m.group.clone(),
                },
                Some(m) => m.provider.clone(),
                None => String::new(),
            };
            match groups.iter_mut().find(|(p, _)| p == &group_key) {
                Some((_, v)) => v.push(row),
                None => groups.push((group_key, vec![row])),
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
            provider_id: None,
            dispatchable,
            is_alias: false,
            max_input_tokens: None,
            max_output_tokens: None,
        }
    }

    fn registry_entry(
        id: &str,
        genai_name: &str,
        label: &str,
        is_alias: bool,
        dispatchable: bool,
    ) -> ModelEntry {
        ModelEntry {
            id: id.into(),
            genai_name: genai_name.into(),
            provider: "anthropic".into(),
            label: label.into(),
            group: "Anthropic".into(),
            provider_id: None,
            dispatchable,
            is_alias,
            max_input_tokens: None,
            max_output_tokens: None,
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
    fn model_context_rows_collapse_alias_into_concrete_target() {
        // Registry order: floating aliases first, pinned versions after.
        let state = ModelsState {
            models: vec![
                registry_entry(
                    "sonnet",
                    "claude-sonnet-4-6",
                    "Claude Sonnet (latest)",
                    true,
                    true,
                ),
                registry_entry(
                    "opus",
                    "claude-opus-4-8",
                    "Claude Opus (latest)",
                    true,
                    true,
                ),
                registry_entry(
                    "claude-sonnet-4-6",
                    "claude-sonnet-4-6",
                    "Claude Sonnet 4.6",
                    false,
                    true,
                ),
                registry_entry(
                    "claude-opus-4-7",
                    "claude-opus-4-7",
                    "Claude Opus 4.7",
                    false,
                    true,
                ),
                registry_entry(
                    "claude-opus-4-8",
                    "claude-opus-4-8",
                    "Claude Opus 4.8",
                    false,
                    true,
                ),
            ],
            loaded: true,
        };
        let rows = state.model_context_rows();
        assert_eq!(rows.len(), 3, "alias rows must not add extra rows");

        let sonnet = rows.iter().find(|r| r.key == "claude-sonnet-4-6").unwrap();
        assert_eq!(sonnet.concrete_id, "claude-sonnet-4-6");
        assert_eq!(sonnet.label, "Claude Sonnet 4.6");
        assert_eq!(sonnet.aliases, vec!["sonnet".to_string()]);

        // Pinned version not targeted by any alias gets a bare row.
        let old_opus = rows.iter().find(|r| r.key == "claude-opus-4-7").unwrap();
        assert!(old_opus.aliases.is_empty());
    }

    #[test]
    fn model_context_rows_alias_only_group_falls_back_to_key() {
        // Dispatchable alias whose concrete target row is not dispatchable:
        // the row keeps the alias label and shows the key as its concrete id.
        let state = ModelsState {
            models: vec![
                registry_entry("kimi", "openai::kimi-k2.6", "Kimi (latest)", true, true),
                registry_entry("kimi-k2.6", "openai::kimi-k2.6", "Kimi K2.6", false, false),
            ],
            loaded: true,
        };
        let rows = state.model_context_rows();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].key, "openai::kimi-k2.6");
        assert_eq!(rows[0].concrete_id, "openai::kimi-k2.6");
        assert_eq!(rows[0].label, "Kimi (latest)");
        assert_eq!(rows[0].aliases, vec!["kimi".to_string()]);
    }

    #[test]
    fn model_context_rows_skip_non_dispatchable_models() {
        let state = ModelsState {
            models: vec![
                registry_entry("kimi", "openai::kimi-k2.6", "Kimi (latest)", true, false),
                registry_entry("kimi-k2.6", "openai::kimi-k2.6", "Kimi K2.6", false, false),
                registry_entry(
                    "claude-opus-4-8",
                    "claude-opus-4-8",
                    "Claude Opus 4.8",
                    false,
                    true,
                ),
            ],
            loaded: true,
        };
        let rows = state.model_context_rows();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].key, "claude-opus-4-8");
    }

    #[test]
    fn rows_by_provider_groups_in_registry_order() {
        let state = ModelsState {
            models: vec![
                registry_entry("sonnet", "claude-sonnet-4-6", "Sonnet", true, true),
                ModelEntry {
                    provider: "openai".into(),
                    ..registry_entry("gpt-5.2", "gpt-5.2", "GPT-5.2", false, true)
                },
                registry_entry(
                    "claude-sonnet-4-6",
                    "claude-sonnet-4-6",
                    "Sonnet 4.6",
                    false,
                    true,
                ),
            ],
            loaded: true,
        };
        let groups = state.model_context_rows_by_provider();
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].0, "anthropic");
        assert_eq!(groups[0].1.len(), 1);
        assert_eq!(groups[0].1[0].key, "claude-sonnet-4-6");
        assert_eq!(groups[0].1[0].aliases, vec!["sonnet".to_string()]);
        assert_eq!(groups[1].0, "openai");
        assert_eq!(groups[1].1[0].key, "gpt-5.2");
    }

    #[test]
    fn model_context_rows_concrete_before_alias_collapses() {
        // Symmetric to the alias-first case: the concrete row is created first,
        // then a later floating alias folds into it.
        let state = ModelsState {
            models: vec![
                registry_entry(
                    "claude-opus-4-8",
                    "claude-opus-4-8",
                    "Claude Opus 4.8",
                    false,
                    true,
                ),
                registry_entry(
                    "opus",
                    "claude-opus-4-8",
                    "Claude Opus (latest)",
                    true,
                    true,
                ),
            ],
            loaded: true,
        };
        let rows = state.model_context_rows();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].concrete_id, "claude-opus-4-8");
        assert_eq!(rows[0].label, "Claude Opus 4.8");
        assert_eq!(rows[0].aliases, vec!["opus".to_string()]);
    }

    #[test]
    fn rows_by_provider_splits_custom_by_display_group() {
        // Id-less payload (older Saturn): grouping falls back to display group.
        let state = ModelsState {
            models: vec![
                ModelEntry {
                    provider: "custom".into(),
                    group: "OpenCode Go".into(),
                    ..registry_entry("glm-5.1", "opencode::glm-5.1", "GLM 5.1", false, true)
                },
                ModelEntry {
                    provider: "custom".into(),
                    group: "Fireworks".into(),
                    ..registry_entry("qwen", "fireworks::qwen", "Qwen", false, true)
                },
            ],
            loaded: true,
        };
        let groups = state.model_context_rows_by_provider();
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].0, "OpenCode Go");
        assert_eq!(groups[0].1[0].key, "opencode::glm-5.1");
        assert_eq!(groups[1].0, "Fireworks");
    }

    #[test]
    fn rows_by_provider_splits_same_named_customs_by_id() {
        // Two custom providers share a display_name but have distinct ids —
        // id-based grouping must keep their rows in separate groups.
        let state = ModelsState {
            models: vec![
                ModelEntry {
                    provider: "custom".into(),
                    group: "Gateway".into(),
                    provider_id: Some("prov-a".into()),
                    ..registry_entry("glm-5.1", "openai::glm-5.1", "GLM 5.1", false, true)
                },
                ModelEntry {
                    provider: "custom".into(),
                    group: "Gateway".into(),
                    provider_id: Some("prov-b".into()),
                    ..registry_entry("qwen", "openai::qwen", "Qwen", false, true)
                },
            ],
            loaded: true,
        };
        let groups = state.model_context_rows_by_provider();
        assert_eq!(groups.len(), 2, "same-named customs must not merge");
        assert_eq!(groups[0].0, "prov-a");
        assert_eq!(groups[0].1[0].key, "openai::glm-5.1");
        assert_eq!(groups[1].0, "prov-b");
        assert_eq!(groups[1].1[0].key, "openai::qwen");
    }

    #[test]
    fn rows_by_provider_id_grouping_survives_display_name_rename() {
        // The group key is the stable id, not the editable display_name — a
        // rename can't desync a provider's rows from the registry group.
        let renamed = ModelsState {
            models: vec![ModelEntry {
                provider: "custom".into(),
                group: "Renamed Provider".into(),
                provider_id: Some("prov-a".into()),
                ..registry_entry("glm-5.1", "openai::glm-5.1", "GLM 5.1", false, true)
            }],
            loaded: true,
        };
        let groups = renamed.model_context_rows_by_provider();
        assert_eq!(groups.len(), 1);
        assert_eq!(
            groups[0].0, "prov-a",
            "group key follows the id, not the display name"
        );
    }

    #[test]
    fn deserializes_models_response_defaults_provider_id_none() {
        // Older payloads carry no provider_id; serde-default keeps it None so
        // grouping falls back to display group without a parse error.
        let json = r#"{
            "models": [
                {
                    "id": "openai::glm-5.1",
                    "genai_name": "openai::glm-5.1",
                    "provider": "custom",
                    "label": "GLM 5.1",
                    "group": "Gateway",
                    "dispatchable": true
                }
            ]
        }"#;
        let resp: ModelsResponse = serde_json::from_str(json).unwrap();
        assert_eq!(resp.models[0].provider_id, None);
    }

    #[test]
    fn rows_by_provider_skips_keyless_providers() {
        let state = ModelsState {
            models: vec![
                registry_entry("opus", "claude-opus-4-8", "Opus", true, true),
                ModelEntry {
                    provider: "groq".into(),
                    ..registry_entry("llama", "groq::llama", "Llama", false, false)
                },
            ],
            loaded: true,
        };
        let groups = state.model_context_rows_by_provider();
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].0, "anthropic");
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
        // Old-shape payloads (no discovery metadata) must keep deserializing.
        assert_eq!(resp.models[0].max_input_tokens, None);
        assert_eq!(resp.models[0].max_output_tokens, None);
    }

    #[test]
    fn deserializes_discovered_entry_with_context_metadata() {
        let json = r#"{
            "models": [
                {
                    "id": "claude-nova-1",
                    "genai_name": "claude-nova-1",
                    "provider": "anthropic",
                    "label": "Claude Nova 1",
                    "group": "Anthropic",
                    "source": "discovered",
                    "dispatchable": true,
                    "max_input_tokens": 500000,
                    "max_output_tokens": 64000
                }
            ]
        }"#;
        let resp: ModelsResponse = serde_json::from_str(json).unwrap();
        assert_eq!(resp.models[0].max_input_tokens, Some(500_000));
        assert_eq!(resp.models[0].max_output_tokens, Some(64_000));
    }
}
