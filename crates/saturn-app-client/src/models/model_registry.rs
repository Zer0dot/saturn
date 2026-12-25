use std::collections::{HashMap, HashSet};

use serde::Deserialize;

/// One `GET /models` entry: a built-in or custom-provider model. Operator
/// `[models.*]` aliases are not listed.
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct ModelEntry {
    /// Built-in id or custom genai name; what agent and tier saves accept.
    pub id: String,
    pub genai_name: String,
    /// BYOK slot backing this entry, as named by `/provider-keys`.
    pub provider: String,
    pub label: String,
    /// Picker `<optgroup>`; empty falls into a generic bucket.
    #[serde(default)]
    pub group: String,
    /// Stable custom-provider id; keeps same-named providers apart.
    #[serde(default)]
    pub provider_id: Option<String>,
    /// The provider's BYOK slot is set.
    pub dispatchable: bool,
    /// Absent means capable; Saturn degrades unsupported parts to a path.
    #[serde(default = "default_true")]
    pub supports_images: bool,
    #[serde(default)]
    pub max_input_tokens: Option<u64>,
    #[serde(default)]
    pub max_output_tokens: Option<u64>,
    /// Canonical order; `[]` = not adjustable, absent = low/medium/high.
    #[serde(default)]
    pub reasoning_efforts: Option<Vec<String>>,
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

    /// The wire named by `genai_name`. A bare OpenAI id is only ever listed
    /// when it dispatches to Responses.
    fn wire(&self) -> Option<&str> {
        match self.genai_name.split_once("::") {
            Some((wire, _)) => Some(wire),
            None => (self.provider == "openai").then_some("openai_resp"),
        }
    }

    /// Whether the OpenAI API key serves this entry through Responses.
    pub fn uses_openai_responses(&self) -> bool {
        self.provider == "openai" && self.wire() == Some("openai_resp")
    }

    /// Picker label including an OpenAI model's effective relative endpoint.
    pub fn picker_label(&self) -> String {
        match self.wire().and_then(wire_transport_label) {
            Some(transport) => format!("{} — {transport}", self.label),
            None => self.label.clone(),
        }
    }

    /// A dispatchable, image-capable entry whose names all derive from `id`.
    #[cfg(test)]
    pub fn test_entry(id: &str, provider: &str) -> Self {
        Self {
            id: id.into(),
            genai_name: id.into(),
            provider: provider.into(),
            label: id.into(),
            group: provider.into(),
            provider_id: None,
            dispatchable: true,
            supports_images: true,
            max_input_tokens: None,
            max_output_tokens: None,
            reasoning_efforts: None,
            input_modalities: None,
        }
    }
}

/// Human-facing transport and relative endpoint for OpenAI adapter prefixes.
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

/// `(group heading, [(model id, display label)])` buckets for a `<select>`.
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
        let mut seen = HashSet::new();
        self.models
            .iter()
            .filter(|m| m.dispatchable && seen.insert(m.genai_name.as_str()))
            .map(|m| super::ModelContextRow {
                key: m.genai_name.clone(),
                concrete_id: m.id.clone(),
                label: m.label.clone(),
            })
            .collect()
    }

    /// Dispatchable context rows grouped by BYOK provider id; groups and rows
    /// keep registry first-seen order. `key`-shared entries carry one provider.
    pub fn model_context_rows_by_provider(&self) -> Vec<(String, Vec<super::ModelContextRow>)> {
        let mut backing: HashMap<&str, &ModelEntry> = HashMap::new();
        for m in &self.models {
            backing.entry(m.genai_name.as_str()).or_insert(m);
        }
        let mut groups: Vec<(String, Vec<super::ModelContextRow>)> = Vec::new();
        for row in self.model_context_rows() {
            let m = backing[row.key.as_str()];
            // Custom-provider models all report provider "custom"; split them by
            // provider id, falling back to display group for id-less payloads.
            let group_key = if m.provider != "custom" {
                m.provider.clone()
            } else {
                m.provider_id
                    .clone()
                    .filter(|id| !id.is_empty())
                    .unwrap_or_else(|| m.group.clone())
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
    use crate::models::{ModelContextRow, ProviderKeysState};

    fn entry(id: &str, genai_name: &str, provider: &str, dispatchable: bool) -> ModelEntry {
        ModelEntry {
            genai_name: genai_name.into(),
            label: format!("{id} label"),
            dispatchable,
            ..ModelEntry::test_entry(id, provider)
        }
    }

    fn custom(id: &str, group: &str, provider_id: Option<&str>) -> ModelEntry {
        ModelEntry {
            group: group.into(),
            provider_id: provider_id.map(Into::into),
            ..entry(id, &format!("openai::{id}"), "custom", true)
        }
    }

    fn state(models: Vec<ModelEntry>) -> ModelsState {
        ModelsState {
            models,
            loaded: true,
        }
    }

    #[test]
    fn dispatchable_views_skip_keyless_and_keep_first_seen_order() {
        let s = state(vec![
            entry("haiku", "haiku", "Anthropic", true),
            entry("sonnet", "sonnet", "Anthropic", true),
            entry("glm-5.1", "glm-5.1", "OpenCode Go", true),
            entry("kimi", "kimi", "Moonshot", false),
        ]);
        assert_eq!(s.dispatchable_ids(), ["haiku", "sonnet", "glm-5.1"]);
        let pair = |id: &str| (id.to_string(), format!("{id} label"));
        assert_eq!(
            s.dispatchable_grouped(),
            vec![
                ("Anthropic".to_string(), vec![pair("haiku"), pair("sonnet")]),
                ("OpenCode Go".to_string(), vec![pair("glm-5.1")]),
            ]
        );
        assert!(state(vec![entry("kimi", "kimi", "moonshot", false)])
            .dispatchable_ids()
            .is_empty());
    }

    #[test]
    fn model_context_rows_dedupe_genai_names_and_skip_keyless() {
        // A bare builtin and a colliding custom share one row; first wins.
        let s = state(vec![
            entry("sonnet", "claude-sonnet-4-6", "anthropic", true),
            entry("kimi-k2.6", "openai::kimi-k2.6", "anthropic", true),
            entry("openai::kimi-k2.6", "openai::kimi-k2.6", "anthropic", true),
            entry("llama", "groq::llama", "groq", false),
        ]);
        let row = |key: &str, id: &str| ModelContextRow {
            key: key.into(),
            concrete_id: id.into(),
            label: format!("{id} label"),
        };
        assert_eq!(
            s.model_context_rows(),
            [
                row("claude-sonnet-4-6", "sonnet"),
                row("openai::kimi-k2.6", "kimi-k2.6"),
            ]
        );
    }

    #[test]
    fn rows_by_provider_group_by_provider_then_custom_id_then_group() {
        type Groups<'a> = Vec<(&'a str, Vec<&'a str>)>;
        let cases: Vec<(&str, Vec<ModelEntry>, Groups)> = vec![
            (
                "builtins by provider in registry order, keyless skipped",
                vec![
                    entry("sonnet", "claude-sonnet-4-6", "anthropic", true),
                    entry("gpt-5.2", "gpt-5.2", "openai", true),
                    entry("llama", "groq::llama", "groq", false),
                ],
                vec![
                    ("anthropic", vec!["claude-sonnet-4-6"]),
                    ("openai", vec!["gpt-5.2"]),
                ],
            ),
            (
                "id-less customs fall back to the display group",
                vec![
                    custom("glm-5.1", "OpenCode Go", None),
                    custom("qwen", "Fireworks", None),
                ],
                vec![
                    ("OpenCode Go", vec!["openai::glm-5.1"]),
                    ("Fireworks", vec!["openai::qwen"]),
                ],
            ),
            (
                "same-named customs stay apart by id",
                vec![
                    custom("glm-5.1", "Gateway", Some("prov-a")),
                    custom("qwen", "Gateway", Some("prov-b")),
                ],
                vec![
                    ("prov-a", vec!["openai::glm-5.1"]),
                    ("prov-b", vec!["openai::qwen"]),
                ],
            ),
            (
                "the id survives a display-name rename",
                vec![custom("glm-5.1", "Renamed Provider", Some("prov-a"))],
                vec![("prov-a", vec!["openai::glm-5.1"])],
            ),
        ];
        for (case, models, want) in cases {
            let got: Vec<(String, Vec<String>)> = state(models)
                .model_context_rows_by_provider()
                .into_iter()
                .map(|(group, rows)| (group, rows.into_iter().map(|r| r.key).collect()))
                .collect();
            let want: Vec<(String, Vec<String>)> = want
                .into_iter()
                .map(|(g, keys)| (g.into(), keys.into_iter().map(Into::into).collect()))
                .collect();
            assert_eq!(got, want, "{case}");
        }
    }

    #[test]
    fn labels_resolve_any_entry_and_expose_openai_endpoints() {
        let s = state(vec![
            entry("kimi", "kimi", "Moonshot", false),
            entry(
                "openai_resp::gpt-5.2",
                "openai_resp::gpt-5.2",
                "openai",
                true,
            ),
            entry("openai::gpt-5.2", "openai::gpt-5.2", "openai", true),
            entry("gpt-5.5", "gpt-5.5", "openai", true),
            entry("kimi-k3", "openai::kimi-k3", "moonshot", true),
        ]);
        assert_eq!(s.label_for("kimi").as_deref(), Some("kimi label"));
        assert_eq!(s.label_for("nope"), None);
        let picker = |id| s.picker_label_for(id).unwrap();
        assert_eq!(
            picker("openai_resp::gpt-5.2"),
            "openai_resp::gpt-5.2 label — Responses (responses)"
        );
        assert_eq!(
            picker("openai::gpt-5.2"),
            "openai::gpt-5.2 label — Chat Completions (chat/completions)"
        );
        assert_eq!(picker("gpt-5.5"), "gpt-5.5 label — Responses (responses)");
        assert_eq!(
            picker("kimi-k3"),
            "kimi-k3 label — Chat Completions (chat/completions)"
        );
        assert_eq!(picker("kimi"), "kimi label");
        assert_eq!(wire_transport_label("anthropic"), None);
    }

    #[test]
    fn spawn_gate_fails_open_while_loading_and_accepts_any_key_or_model() {
        // (keys loaded, builtin key set, models loaded, any dispatchable, can spawn)
        let cases = [
            (false, false, true, false, true),
            (true, false, false, false, true),
            (true, false, true, false, false),
            (true, true, true, false, true),
            (true, false, true, true, true),
        ];
        for (keys_loaded, key_set, models_loaded, dispatchable, want) in cases {
            let mut pk = ProviderKeysState {
                loaded: keys_loaded,
                ..Default::default()
            };
            pk.summary.set("openai", key_set);
            let models = ModelsState {
                models: vec![
                    entry("haiku", "haiku", "anthropic", false),
                    entry("openai::glm-5.1", "openai::glm-5.1", "custom", dispatchable),
                ],
                loaded: models_loaded,
            };
            assert_eq!(
                can_spawn_agents(&pk, &models),
                want,
                "{keys_loaded} {key_set} {models_loaded} {dispatchable}"
            );
        }
    }

    #[test]
    fn deserializes_models_response_with_optional_fields() {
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
                    "id": "claude-nova-1",
                    "genai_name": "claude-nova-1",
                    "provider": "custom",
                    "label": "Claude Nova 1",
                    "group": "Gateway",
                    "source": "discovered",
                    "dispatchable": false,
                    "max_input_tokens": 500000,
                    "max_output_tokens": 64000
                }
            ]
        }"#;
        let resp: ModelsResponse = serde_json::from_str(json).unwrap();
        let (old, new) = (&resp.models[0], &resp.models[1]);
        assert!(old.dispatchable && !new.dispatchable);
        assert_eq!((old.provider_id.as_deref(), old.group.as_str()), (None, ""));
        assert_eq!((old.max_input_tokens, old.max_output_tokens), (None, None));
        assert!(old.supports_images, "absent flag must not read image-blind");
        assert_eq!(new.provider, "custom");
        assert_eq!(
            (new.max_input_tokens, new.max_output_tokens),
            (Some(500_000), Some(64_000))
        );
    }

    #[test]
    fn supports_images_matches_id_or_genai_name_and_defaults_capable() {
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
                }
            ]
        }"#;
        let s = state(serde_json::from_str::<ModelsResponse>(json).unwrap().models);
        // Agent-spawned agents store the tier's resolved genai name.
        for (id, images, label) in [
            ("deepseek-flash", true, "DeepSeek V4.1 Flash"),
            ("deepseek::deepseek-flash", true, "DeepSeek V4.1 Flash"),
            ("deepseek-v4-flash", false, "DeepSeek V4 Flash"),
            ("deepseek::deepseek-v4-flash", false, "DeepSeek V4 Flash"),
        ] {
            assert_eq!(s.supports_images(id), images, "{id}");
            assert_eq!(s.label_for(id).as_deref(), Some(label), "{id}");
        }
        assert!(
            s.supports_images("claude-opus-4-8"),
            "unknown id is capable"
        );
    }
}
