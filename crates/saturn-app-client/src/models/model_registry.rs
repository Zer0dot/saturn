use serde::Deserialize;

/// One entry in Saturn's `GET /models` response. Server-driven model catalog —
/// supersedes the hardcoded alias table in `helpers/provider_models.rs` for
/// dropdown population. Built-ins cover floating tier aliases
/// (`haiku`/`sonnet`/`opus`/`kimi`) and pinned concrete versions
/// (`claude-opus-4-8`); custom-provider models are enumerated too. Operator
/// `[models.*]` aliases from `saturn.toml` are NOT enumerated.
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct ModelEntry {
    /// The value the user selects — a floating alias (`haiku`, `kimi`), a pinned
    /// version (`claude-opus-4-8`), or a custom-provider genai name. What
    /// `POST /agents` accepts in the `model` field, and what
    /// `POST /settings/tier-models` accepts for a tier.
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

/// `(group heading, [(model id, display label)])` buckets for a grouped model
/// `<select>`. Factored out to keep clippy's `type_complexity` lint quiet.
pub type GroupedModels = Vec<(String, Vec<(String, String)>)>;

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

    /// Dispatchable entries bucketed by `group` (provider family for built-ins,
    /// provider display name for custom providers) for the picker's
    /// `<optgroup>`s. First-seen order is preserved, which keeps built-ins
    /// (returned first by `/models`) above the custom groups. An empty `group`
    /// (older Saturn) falls back to a generic "Models" bucket.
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

    /// Display label for a model `id` across the full registry (dispatchable or
    /// not), so a tier pointing at a now-keyless model still shows its name
    /// rather than the raw genai id.
    pub fn label_for(&self, id: &str) -> Option<String> {
        self.models
            .iter()
            .find(|m| m.id == id)
            .map(|m| m.label.clone())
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
            // Tests treat the `provider` arg as the display group too — it's
            // the axis `dispatchable_grouped` buckets on.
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
