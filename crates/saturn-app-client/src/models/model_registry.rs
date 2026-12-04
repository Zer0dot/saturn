use serde::Deserialize;

/// One entry in `GET /models` — server-driven catalog of built-in models
/// and custom-provider models. Operator `[models.*]` aliases from
/// `saturn.toml` are NOT enumerated.
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct ModelEntry {
    /// Selectable value — built-in id or custom-provider genai name; what
    /// `POST /agents` / `POST /settings/tier-models` accept.
    pub id: String,
    /// Fully-resolved genai model string (server resolves at dispatch time).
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
    /// `false` when the model rejects image/audio parts (Saturn degrades them
    /// to a path reference). Older Saturn omits it — absent means capable.
    #[serde(default = "default_true")]
    pub supports_images: bool,
    /// Context window from provider discovery; absent on older Saturn or
    /// models without discovered metadata.
    #[serde(default)]
    pub max_input_tokens: Option<u64>,
    /// Max output tokens from provider discovery; same absence semantics.
    #[serde(default)]
    pub max_output_tokens: Option<u64>,
    /// Supported reasoning-effort levels in canonical order; `[]` = not
    /// adjustable. Older Saturn omits it (see [`ModelEntry::effort_levels`]).
    #[serde(default)]
    pub reasoning_efforts: Option<Vec<String>>,
    /// Effective native input per modality; absent on older Saturn.
    #[serde(default)]
    pub input_modalities: Option<InputModalities>,
}

/// `GET /models` `input_modalities`: image, PDF and audio states.
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
pub struct InputModalities {
    pub image: ModalityState,
    pub pdf: ModalityState,
    pub audio: ModalityState,
}

impl InputModalities {
    #[cfg_attr(not(feature = "ui-production"), allow(dead_code))]
    pub fn states(&self) -> [&ModalityState; 3] {
        [&self.image, &self.pdf, &self.audio]
    }
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
pub struct ModalityState {
    pub enabled: bool,
    /// `override` | `discovered` | `builtin` | `unsupported`.
    pub source: String,
}

impl ModelEntry {
    /// Effort levels the model accepts; older servers (field absent) imply
    /// `low, medium, high`.
    #[cfg_attr(not(feature = "ui-production"), allow(dead_code))]
    pub fn effort_levels(&self) -> Vec<String> {
        self.reasoning_efforts
            .clone()
            .unwrap_or_else(|| ["low", "medium", "high"].map(String::from).to_vec())
    }
    /// Picker label including an OpenAI model's effective relative endpoint.
    pub fn picker_label(&self) -> String {
        match model_transport_label(&self.genai_name) {
            Some(transport) => format!("{} — {transport}", self.label),
            None => self.label.clone(),
        }
    }
}

/// Human-facing transport and relative endpoint for OpenAI adapter prefixes.
pub fn model_transport_label(genai_name: &str) -> Option<&'static str> {
    wire_transport_label(genai_name.split_once("::")?.0)
}

pub fn wire_transport_label(wire: &str) -> Option<&'static str> {
    match wire {
        "openai_resp" => Some("Responses (responses)"),
        "openai" => Some("Chat Completions (chat/completions)"),
        _ => None,
    }
}

fn default_true() -> bool {
    true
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
            let entry = (m.id.clone(), m.picker_label());
            match groups.iter_mut().find(|(g, _)| g == &group) {
                Some((_, v)) => v.push(entry),
                None => groups.push((group, vec![entry])),
            }
        }
        groups
    }

    /// One row per concrete dispatchable model, keyed by `genai_name`;
    /// entries sharing a genai name (bare vs namespaced) share one row.
    pub fn model_context_rows(&self) -> Vec<super::ModelContextRow> {
        let mut rows: Vec<super::ModelContextRow> = Vec::new();
        for m in self.models.iter().filter(|m| m.dispatchable) {
            if rows.iter().any(|r| r.key == m.genai_name) {
                continue;
            }
            rows.push(super::ModelContextRow {
                key: m.genai_name.clone(),
                concrete_id: m.id.clone(),
                label: m.label.clone(),
            });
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

    /// Registry row for a stored model value. Matches `genai_name` too: an
    /// agent spawned by another agent stores the tier's resolved genai name,
    /// not the picker id.
    fn entry_for(&self, id: &str) -> Option<&ModelEntry> {
        self.models
            .iter()
            .find(|m| m.id == id || m.genai_name == id)
    }

    /// Whether Saturn routes images natively for this model. Unknown ids
    /// stay silent while the registry is loading — never warn on a guess.
    pub fn supports_images(&self, id: &str) -> bool {
        self.entry_for(id)
            .map(|m| m.supports_images)
            .unwrap_or(true)
    }

    /// Display label for `id` across the full registry (dispatchable or not),
    /// so a tier pointing at a now-keyless model still shows its name.
    pub fn label_for(&self, id: &str) -> Option<String> {
        self.entry_for(id).map(|m| m.label.clone())
    }

    pub fn picker_label_for(&self, id: &str) -> Option<String> {
        self.entry_for(id).map(ModelEntry::picker_label)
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
            supports_images: true,
            max_input_tokens: None,
            max_output_tokens: None,
            reasoning_efforts: None,
            input_modalities: None,
        }
    }

    fn registry_entry(id: &str, genai_name: &str, label: &str, dispatchable: bool) -> ModelEntry {
        ModelEntry {
            id: id.into(),
            genai_name: genai_name.into(),
            provider: "anthropic".into(),
            label: label.into(),
            group: "Anthropic".into(),
            provider_id: None,
            dispatchable,
            supports_images: true,
            max_input_tokens: None,
            max_output_tokens: None,
            reasoning_efforts: None,
            input_modalities: None,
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
    fn model_context_rows_one_row_per_genai_name() {
        let state = ModelsState {
            models: vec![
                registry_entry(
                    "claude-sonnet-4-6",
                    "claude-sonnet-4-6",
                    "Claude Sonnet 4.6",
                    true,
                ),
                registry_entry(
                    "claude-opus-4-7",
                    "claude-opus-4-7",
                    "Claude Opus 4.7",
                    true,
                ),
                registry_entry(
                    "claude-opus-4-8",
                    "claude-opus-4-8",
                    "Claude Opus 4.8",
                    true,
                ),
            ],
            loaded: true,
        };
        let rows = state.model_context_rows();
        assert_eq!(rows.len(), 3);
        let sonnet = rows.iter().find(|r| r.key == "claude-sonnet-4-6").unwrap();
        assert_eq!(sonnet.concrete_id, "claude-sonnet-4-6");
        assert_eq!(sonnet.label, "Claude Sonnet 4.6");
    }

    #[test]
    fn model_context_rows_dedupe_shared_genai_name() {
        // Two entries sharing a genai name (bare builtin + colliding custom)
        // collapse to one row; the first (registry order) wins.
        let state = ModelsState {
            models: vec![
                registry_entry("kimi-k2.6", "openai::kimi-k2.6", "Kimi K2.6", true),
                registry_entry(
                    "openai::kimi-k2.6",
                    "openai::kimi-k2.6",
                    "Kimi Mirror",
                    true,
                ),
            ],
            loaded: true,
        };
        let rows = state.model_context_rows();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].key, "openai::kimi-k2.6");
        assert_eq!(rows[0].concrete_id, "kimi-k2.6");
        assert_eq!(rows[0].label, "Kimi K2.6");
    }

    #[test]
    fn model_context_rows_skip_non_dispatchable_models() {
        let state = ModelsState {
            models: vec![
                registry_entry("kimi-k2.6", "openai::kimi-k2.6", "Kimi K2.6", false),
                registry_entry(
                    "claude-opus-4-8",
                    "claude-opus-4-8",
                    "Claude Opus 4.8",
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
                registry_entry("claude-sonnet-4-6", "claude-sonnet-4-6", "Sonnet 4.6", true),
                ModelEntry {
                    provider: "openai".into(),
                    ..registry_entry("gpt-5.2", "gpt-5.2", "GPT-5.2", true)
                },
            ],
            loaded: true,
        };
        let groups = state.model_context_rows_by_provider();
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].0, "anthropic");
        assert_eq!(groups[0].1.len(), 1);
        assert_eq!(groups[0].1[0].key, "claude-sonnet-4-6");
        assert_eq!(groups[1].0, "openai");
        assert_eq!(groups[1].1[0].key, "gpt-5.2");
    }

    #[test]
    fn rows_by_provider_splits_custom_by_display_group() {
        // Id-less payload (older Saturn): grouping falls back to display group.
        let state = ModelsState {
            models: vec![
                ModelEntry {
                    provider: "custom".into(),
                    group: "OpenCode Go".into(),
                    ..registry_entry("glm-5.1", "opencode::glm-5.1", "GLM 5.1", true)
                },
                ModelEntry {
                    provider: "custom".into(),
                    group: "Fireworks".into(),
                    ..registry_entry("qwen", "fireworks::qwen", "Qwen", true)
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
                    ..registry_entry("glm-5.1", "openai::glm-5.1", "GLM 5.1", true)
                },
                ModelEntry {
                    provider: "custom".into(),
                    group: "Gateway".into(),
                    provider_id: Some("prov-b".into()),
                    ..registry_entry("qwen", "openai::qwen", "Qwen", true)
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
                ..registry_entry("glm-5.1", "openai::glm-5.1", "GLM 5.1", true)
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
                registry_entry("claude-opus-4-8", "claude-opus-4-8", "Opus", true),
                ModelEntry {
                    provider: "groq".into(),
                    ..registry_entry("llama", "groq::llama", "Llama", false)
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
    fn picker_labels_expose_openai_relative_endpoints() {
        let responses = registry_entry(
            "openai_resp::gpt-5.2",
            "openai_resp::gpt-5.2",
            "gpt-5.2",
            true,
        );
        let chat = registry_entry("openai::gpt-5.2", "openai::gpt-5.2", "gpt-5.2", true);
        let moonshot = ModelEntry {
            provider: "moonshot".into(),
            ..registry_entry("kimi-k3", "openai::kimi-k3", "Kimi K3", true)
        };

        assert_eq!(responses.picker_label(), "gpt-5.2 — Responses (responses)");
        assert_eq!(
            chat.picker_label(),
            "gpt-5.2 — Chat Completions (chat/completions)"
        );
        assert_eq!(
            moonshot.picker_label(),
            "Kimi K3 — Chat Completions (chat/completions)"
        );
    }

    #[test]
    fn wire_labels_are_relative_to_the_configured_base_url() {
        assert_eq!(
            wire_transport_label("openai_resp"),
            Some("Responses (responses)")
        );
        assert_eq!(
            wire_transport_label("openai"),
            Some("Chat Completions (chat/completions)")
        );
        assert_eq!(wire_transport_label("anthropic"), None);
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
        // A Saturn too old to report the flag must not read as image-blind.
        assert!(resp.models[0].supports_images);
    }

    #[test]
    fn supports_images_reads_the_entry_and_defaults_capable() {
        let json = r#"{
            "models": [
                {
                    "id": "deepseek-flash",
                    "genai_name": "deepseek::deepseek-flash",
                    "provider": "deepseek",
                    "label": "DeepSeek V4.1 Flash",
                    "dispatchable": true,
                    "supports_images": true
                },
                {
                    "id": "deepseek-v4-flash",
                    "genai_name": "deepseek::deepseek-v4-flash",
                    "provider": "deepseek",
                    "label": "DeepSeek V4 Flash",
                    "dispatchable": true,
                    "supports_images": false
                },
                {
                    "id": "deepseek-v4-pro",
                    "genai_name": "deepseek::deepseek-v4-pro",
                    "provider": "deepseek",
                    "label": "DeepSeek V4 Pro",
                    "dispatchable": true,
                    "supports_images": false
                }
            ]
        }"#;
        let state = ModelsState {
            models: serde_json::from_str::<ModelsResponse>(json).unwrap().models,
            loaded: true,
        };
        assert!(state.supports_images("deepseek-flash"));
        // Agent-spawned agents store the tier's resolved genai name.
        assert!(state.supports_images("deepseek::deepseek-flash"));
        assert_eq!(
            state.label_for("deepseek::deepseek-flash").as_deref(),
            Some("DeepSeek V4.1 Flash")
        );
        assert!(!state.supports_images("deepseek-v4-flash"));
        assert!(!state.supports_images("deepseek::deepseek-v4-flash"));
        assert_eq!(
            state.label_for("deepseek::deepseek-v4-flash").as_deref(),
            Some("DeepSeek V4 Flash")
        );
        assert!(!state.supports_images("deepseek-v4-pro"));
        assert!(!state.supports_images("deepseek::deepseek-v4-pro"));
        // Unknown id (operator alias, or registry not loaded) assumes capable.
        assert!(state.supports_images("claude-opus-4-8"));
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
