//! Built-in model registry, model-id resolution, and the per-dispatch model
//! overrides map.

use super::{Config, ModelConfig};
use crate::provider_keys::ProviderName;
use std::collections::HashMap;

/// The name that pins `id` to the OpenAI API key: genai sends a bare Responses
/// id to OpenAI, but any other bare id could dispatch to Ollama.
pub(crate) fn openai_key_name(id: &str) -> String {
    match super::uses_openai_responses(id) {
        true => id.to_string(),
        false => format!("openai::{id}"),
    }
}

impl Config {
    /// Built-in entries overlaid with operator `[models.*]` entries; operator
    /// entries win on key collision.
    pub fn merged_models(&self) -> HashMap<String, ModelConfig> {
        let mut models = builtin_models();
        for (k, v) in &self.models {
            models.insert(k.clone(), v.clone());
        }
        models
    }

    /// Resolve a model id to a genai model string: operator `[models.*]`
    /// entries win, then built-in ids; anything else passes through verbatim.
    pub fn resolve_model(&self, alias: &str) -> String {
        if let Some(model_config) = self.models.get(alias) {
            return format!("{}::{}", model_config.adapter, model_config.model_name);
        }
        BUILTIN_MODELS
            .iter()
            .find(|m| m.id == alias)
            .map_or(alias, |m| m.genai_name)
            .to_string()
    }

    /// Whether `<adapter>::<model>` is already minted by a built-in or
    /// operator entry. A custom row minting the same name loses the override
    /// slot to it and then dispatches on that entry's key — the wrong account
    /// pays, and the user's own endpoint is never called.
    pub fn genai_name_is_reserved(&self, genai_name: &str) -> bool {
        BUILTIN_MODELS.iter().any(|m| m.genai_name == genai_name)
            || self
                .models
                .values()
                .any(|mc| format!("{}::{}", mc.adapter, mc.model_name) == genai_name)
    }

    /// Whether a pinned model id still dispatches to a registered entry: a
    /// namespaced name with no override, registry row or discovered listing
    /// would fall to the adapter's own endpoint, so it is not routable.
    pub fn pin_routable(
        &self,
        overrides: &ModelOverridesMap,
        discovered: &[crate::model_discovery::DiscoveredModel],
        id: &str,
    ) -> bool {
        let model = self.resolve_model(id);
        if let Some(entry) = overrides.get(&model) {
            return !entry.retired;
        }
        !model.contains("::")
            || self.genai_name_is_reserved(&model)
            || crate::model_discovery::find_discovered(discovered, &model).is_some()
    }

    /// True if `value` is a built-in id/genai_name, an operator `[models.*]`
    /// key, or a namespaced genai name — catches typos before dispatch.
    pub fn is_valid_model_value(&self, value: &str) -> bool {
        BUILTIN_MODELS
            .iter()
            .any(|m| m.id == value || m.genai_name == value)
            || self.models.contains_key(value)
            || value.contains("::")
    }
}

/// Registry row for a resolved model: the full name, then the bare id (the
/// discovery lookup's order).
pub(super) fn builtin_row(genai_name: &str) -> Option<&'static BuiltinModel> {
    let bare = genai_name.rsplit("::").next().unwrap_or(genai_name);
    let find = |name: &str| {
        BUILTIN_MODELS
            .iter()
            .find(|m| m.genai_name == name || m.id == name)
    };
    find(genai_name).or_else(|| find(bare))
}

/// Registry's max output tokens for a resolved model; `None` if unknown.
pub fn builtin_max_output_tokens(genai_name: &str) -> Option<u32> {
    builtin_row(genai_name).and_then(|m| m.max_output_tokens)
}

/// Context windows for model families, matched on the bare id (`adapter::`
/// stripped). Applies only when no provider reported a window.
const FAMILY_CONTEXT_WINDOWS: &[(&str, usize)] = &[("claude-opus-*", 1_000_000)];

/// Built-in family default window for a resolved model, `None` if unknown.
pub fn builtin_context_window(genai_name: &str) -> Option<usize> {
    let bare = genai_name.rsplit("::").next().unwrap_or(genai_name);
    FAMILY_CONTEXT_WINDOWS
        .iter()
        .find(|(pattern, _)| crate::media_capabilities::pattern_matches(pattern, bare))
        .map(|&(_, window)| window)
}

/// Whether a resolved model honors thinking-disable; `true` if unknown.
pub fn model_supports_thinking_disable(genai_name: &str) -> bool {
    BUILTIN_MODELS
        .iter()
        .find(|m| m.genai_name == genai_name)
        .map(|m| m.supports_thinking_disable)
        .unwrap_or(true)
}

/// Per-dispatch override row. `byok_provider` beats `api_key_env` (mutual
/// exclusion enforced by `validate_model_config`); `resolved_key` short-circuits auth.
#[derive(Clone, Default)]
pub struct ModelOverride {
    pub endpoint: Option<String>,
    pub api_key_env: Option<String>,
    pub byok_provider: Option<ProviderName>,
    /// Decrypted custom-provider key; in-memory only, beats every auth branch.
    pub resolved_key: Option<String>,
    /// Registered but unusable: never fall through to the native BYOK slot.
    pub deny: bool,
    /// Agent pins need explicit reselection, even with a native key; tiers heal.
    pub retired: bool,
    /// What the custom provider's model listing reported; unset = unreported.
    pub input_modalities: crate::media_capabilities::Modalities,
    /// ChatGPT account `resolved_key` belongs to, on Codex models only.
    pub account_id: Option<String>,
}

impl ModelOverride {
    /// `model` as native-media decisions see it under this override map.
    pub fn media_target<'a>(
        map: &ModelOverridesMap,
        model: &'a str,
    ) -> crate::media_capabilities::MediaTarget<'a> {
        MediaInputs::default().target(map, model)
    }
}

/// Built-in providers' reported modalities plus the user's per-model overrides.
#[derive(Clone, Debug, Default)]
pub struct MediaInputs {
    /// Discovered id → what its provider's listing reported.
    pub reports: std::collections::BTreeMap<String, crate::media_capabilities::Modalities>,
    pub user: crate::db::ModalityOverrides,
}

impl MediaInputs {
    /// One settings read; a provider's reports count only while its stored
    /// listing came from the URL discovery uses now.
    pub async fn load(pool: &sqlx::SqlitePool, config: &Config) -> Result<Self, sqlx::Error> {
        let (meta, user) = crate::db::get_media_settings(pool).await?;
        let reports = meta
            .into_iter()
            .filter(|(provider, meta)| {
                ProviderName::parse(provider)
                    .and_then(|p| crate::model_discovery::discovery_url(config, p))
                    .is_some_and(|url| meta.base_url.as_deref() == Some(url))
            })
            .flat_map(|(_, meta)| meta.input_modalities)
            .collect();
        Ok(Self { reports, user })
    }

    /// Per modality: a set entry value, else (unless a custom row owns the
    /// name) what built-in discovery reported; the user's override is apart.
    pub fn target<'a>(
        &self,
        map: &ModelOverridesMap,
        model: &'a str,
    ) -> crate::media_capabilities::MediaTarget<'a> {
        use crate::media_capabilities::{Modalities, Modality};
        let entry = map.get(model);
        let custom = entry.is_some_and(|e| e.resolved_key.is_some() || e.deny);
        let listed = entry.map(|e| e.input_modalities).unwrap_or_default();
        let discovered = match custom {
            true => Modalities::default(),
            false => self.reported_for(model).unwrap_or_default(),
        };
        let mut reported = Modalities::default();
        for modality in Modality::ALL {
            reported.set(modality, listed.get(modality).or(discovered.get(modality)));
        }
        crate::media_capabilities::MediaTarget {
            model,
            reported,
            user: self.user.get(model).copied().unwrap_or_default(),
        }
    }

    /// Exact id, else its newest dated snapshot, else the bare id.
    fn reported_for(&self, model: &str) -> Option<crate::media_capabilities::Modalities> {
        let lookup = |name: &str| {
            self.reports.get(name).copied().or_else(|| {
                self.reports
                    .iter()
                    .filter(|(id, _)| crate::model_discovery::id_matches_model(id, name))
                    .max_by_key(|(id, _)| *id)
                    .map(|(_, report)| *report)
            })
        };
        lookup(model).or_else(|| {
            let bare = model.rsplit("::").next().unwrap_or(model);
            (bare != model).then(|| lookup(bare)).flatten()
        })
    }
}

impl std::fmt::Debug for ModelOverride {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ModelOverride")
            .field("endpoint", &self.endpoint)
            .field("api_key_env", &self.api_key_env)
            .field("byok_provider", &self.byok_provider)
            .field("resolved_key", &self.resolved_key.as_ref().map(|_| "<set>"))
            .finish()
    }
}

/// Namespaced genai name → override: built-ins, operator entries, custom models.
pub type ModelOverridesMap = HashMap<String, ModelOverride>;

/// One row in the built-in registry. Every id is a provider-recognized model
/// name — no client-side floating aliases; Anthropic's undated ids float to
/// the newest snapshot provider-side.
pub struct BuiltinModel {
    pub id: &'static str,
    pub genai_name: &'static str,
    pub provider: ProviderName,
    pub label: &'static str,
    /// Custom endpoint for OpenAI-compatible providers; `None` for native genai adapters.
    pub endpoint: Option<&'static str>,
    /// Picker grouping hint; also tier-heal preference.
    pub tier_hint: Option<&'static str>,
    /// Featured in the picker's "Recommended" section.
    pub recommended: bool,
    /// Whether the provider accepts an explicit thinking-disable; only read on
    /// Moonshot's `reasoning_effort=off` path.
    pub supports_thinking_disable: bool,
    /// Caps the `max_tokens` reservation before discovery lands; `None` where
    /// no reservation is sent (non-Anthropic).
    pub max_output_tokens: Option<u32>,
}

/// Row templates: the provider's fields plus the common flag defaults.
const ANTHROPIC: BuiltinModel = BuiltinModel {
    id: "",
    genai_name: "",
    provider: ProviderName::Anthropic,
    label: "",
    endpoint: None,
    tier_hint: None,
    recommended: false,
    supports_thinking_disable: true,
    max_output_tokens: None,
};
const MOONSHOT: BuiltinModel = BuiltinModel {
    provider: ProviderName::Moonshot,
    // The international endpoint (`.cn` needs a Chinese phone).
    endpoint: Some("https://api.moonshot.ai/v1/"),
    ..ANTHROPIC
};
const DEEPSEEK: BuiltinModel = BuiltinModel {
    provider: ProviderName::DeepSeek,
    ..ANTHROPIC
};
const GEMINI: BuiltinModel = BuiltinModel {
    provider: ProviderName::Gemini,
    ..ANTHROPIC
};

/// Compiled-in registry; order is API-stable (`GET /models`) and doubles as
/// tier-heal preference — first row matching a tier hint wins the heal.
/// DeepSeek and Gemini rows are namespaced: a bare Google id other than
/// `gemini*` would route to Ollama, and genai's `deepseek-` prefix is unpinned.
pub const BUILTIN_MODELS: &[BuiltinModel] = &[
    BuiltinModel {
        id: "claude-haiku-4-5",
        genai_name: "claude-haiku-4-5",
        label: "Claude Haiku 4.5",
        tier_hint: Some("cheap"),
        max_output_tokens: Some(64_000),
        ..ANTHROPIC
    },
    BuiltinModel {
        id: "claude-sonnet-4-6",
        genai_name: "claude-sonnet-4-6",
        label: "Claude Sonnet 4.6",
        tier_hint: Some("normal"),
        max_output_tokens: Some(128_000),
        ..ANTHROPIC
    },
    // 4-8 before 4-7 so a powerful-tier heal lands on the newer opus.
    BuiltinModel {
        id: "claude-opus-4-8",
        genai_name: "claude-opus-4-8",
        label: "Claude Opus 4.8",
        tier_hint: Some("powerful"),
        recommended: true,
        max_output_tokens: Some(128_000),
        ..ANTHROPIC
    },
    BuiltinModel {
        id: "claude-opus-4-7",
        genai_name: "claude-opus-4-7",
        label: "Claude Opus 4.7",
        tier_hint: Some("powerful"),
        max_output_tokens: Some(128_000),
        ..ANTHROPIC
    },
    BuiltinModel {
        id: "kimi-k2.6",
        genai_name: "openai::kimi-k2.6",
        label: "Kimi K2.6 (Moonshot)",
        tier_hint: Some("normal"),
        ..MOONSHOT
    },
    BuiltinModel {
        id: "kimi-k3",
        genai_name: "openai::kimi-k3",
        label: "Kimi K3 (Moonshot)",
        tier_hint: Some("powerful"),
        recommended: true,
        supports_thinking_disable: false,
        ..MOONSHOT
    },
    BuiltinModel {
        id: "kimi-k2.7-code",
        genai_name: "openai::kimi-k2.7-code",
        label: "Kimi K2.7 Code (Moonshot)",
        tier_hint: Some("normal"),
        supports_thinking_disable: false,
        ..MOONSHOT
    },
    BuiltinModel {
        id: "deepseek-flash",
        genai_name: "deepseek::deepseek-flash",
        label: "DeepSeek V4.1 Flash",
        tier_hint: Some("cheap"),
        ..DEEPSEEK
    },
    BuiltinModel {
        id: "deepseek-v4-flash",
        genai_name: "deepseek::deepseek-v4-flash",
        label: "DeepSeek V4 Flash",
        tier_hint: Some("cheap"),
        ..DEEPSEEK
    },
    BuiltinModel {
        id: "deepseek-v4-pro",
        genai_name: "deepseek::deepseek-v4-pro",
        label: "DeepSeek V4 Pro",
        tier_hint: Some("powerful"),
        ..DEEPSEEK
    },
    BuiltinModel {
        id: "gemini-3.7-flash",
        genai_name: "gemini::gemini-3.7-flash",
        label: "Gemini 3.7 Flash",
        tier_hint: Some("powerful"),
        recommended: true,
        ..GEMINI
    },
    BuiltinModel {
        id: "gemini-3.6-flash",
        genai_name: "gemini::gemini-3.6-flash",
        label: "Gemini 3.6 Flash",
        tier_hint: Some("normal"),
        ..GEMINI
    },
    BuiltinModel {
        id: "gemini-3.5-flash",
        genai_name: "gemini::gemini-3.5-flash",
        label: "Gemini 3.5 Flash",
        tier_hint: Some("normal"),
        ..GEMINI
    },
    BuiltinModel {
        id: "gemini-3.5-flash-lite",
        genai_name: "gemini::gemini-3.5-flash-lite",
        label: "Gemini 3.5 Flash-Lite",
        tier_hint: Some("cheap"),
        ..GEMINI
    },
    BuiltinModel {
        id: "gemini-3.1-flash-lite",
        genai_name: "gemini::gemini-3.1-flash-lite",
        label: "Gemini 3.1 Flash-Lite",
        tier_hint: Some("cheap"),
        ..GEMINI
    },
];

/// Whether the endpoint 400s thinking mode unless `reasoning_content` is
/// replayed: the DeepSeek family on any route, except `distill` remixes whose
/// hosts (e.g. Cerebras) reject the field.
pub fn model_wants_deepseek_reasoning_echo(genai_name: &str) -> bool {
    if matches!(
        genai::adapter::AdapterKind::from_model(genai_name),
        Ok(genai::adapter::AdapterKind::DeepSeek)
    ) {
        return true;
    }
    let leaf = genai_name
        .rsplit("::")
        .next()
        .unwrap_or(genai_name)
        .rsplit('/')
        .next()
        .unwrap_or(genai_name)
        .to_ascii_lowercase();
    leaf.starts_with("deepseek") && !leaf.split(['-', '_', '.']).any(|seg| seg == "distill")
}

/// Namespaced built-in rows as `ModelConfig`; genai routes bare names itself.
fn builtin_models() -> HashMap<String, ModelConfig> {
    let mut m = HashMap::new();
    for entry in BUILTIN_MODELS {
        let Some((adapter, model_name)) = entry.genai_name.split_once("::") else {
            continue;
        };
        m.insert(
            entry.id.to_string(),
            ModelConfig {
                adapter: adapter.to_string(),
                model_name: model_name.to_string(),
                endpoint: entry.endpoint.map(str::to_string),
                api_key_env: None,
                byok_provider: Some(entry.provider),
            },
        );
    }
    m
}

/// Reject `ModelConfig`s that set both `api_key_env` and `byok_provider`.
pub fn validate_model_config(alias: &str, mc: &ModelConfig) -> Result<(), String> {
    if mc.api_key_env.is_some() && mc.byok_provider.is_some() {
        return Err(format!(
            "[models.{}]: api_key_env and byok_provider are mutually exclusive; \
             set only one — api_key_env reads from the process env, byok_provider \
             reads from the BYOK store",
            alias
        ));
    }
    Ok(())
}

/// Per-dispatch overrides map from merged models, keyed by namespaced genai name.
pub fn build_models_overrides(models: &HashMap<String, ModelConfig>) -> ModelOverridesMap {
    models
        .values()
        .map(|mc| {
            let genai_name = format!("{}::{}", mc.adapter, mc.model_name);
            (
                genai_name,
                ModelOverride {
                    endpoint: mc.endpoint.clone(),
                    api_key_env: mc.api_key_env.clone(),
                    byok_provider: mc.byok_provider,
                    ..Default::default()
                },
            )
        })
        .collect()
}

/// Overlay DB-backed custom-model overrides onto `base`. A built-in or
/// operator entry that names a key source wins on `genai_name` collision — a
/// custom provider can't shadow e.g. `kimi-k3`.
pub fn overlay_custom_models(base: &mut ModelOverridesMap, custom: Vec<(String, ModelOverride)>) {
    for (genai_name, ovr) in custom {
        if ovr.retired {
            base.insert(genai_name, ovr);
            continue;
        }
        match base.get(&genai_name) {
            // A keyless incumbent would bill the adapter's BYOK slot instead.
            Some(held)
                if held.resolved_key.is_none()
                    && held.api_key_env.is_none()
                    && held.byok_provider.is_none()
                    && !held.deny =>
            {
                tracing::warn!(model = %genai_name, "keyless model entry replaced by the custom provider that owns the credential");
                base.insert(genai_name, ovr);
            }
            Some(_) => {}
            None => {
                base.insert(genai_name, ovr);
            }
        }
    }
}

/// Shared detail fragment for "unknown model value" API errors.
pub const UNKNOWN_MODEL_VALUE_DETAIL: &str =
    "is not a built-in model, an operator-configured one, or a model of a \
     registered custom provider";

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider_keys::ProviderName;

    #[test]
    fn media_precedence_is_override_then_report_then_table_per_modality() {
        use crate::media_capabilities::{
            effective_modalities, Modalities, ModalitySource as S, ModalityState,
        };
        let map = build_models_overrides(&Config::default().merged_models());
        let flash = "deepseek::deepseek-flash";
        assert!(map.contains_key(flash), "namespaced built-ins own an entry");
        let state = |enabled, source| ModalityState { enabled, source };
        let mut inputs = MediaInputs::default();
        let table = effective_modalities(inputs.target(&map, flash));
        assert_eq!(table[0], state(true, S::Builtin));

        // A report that agrees with the table still names discovery.
        inputs.reports.insert(
            "deepseek::deepseek-flash".into(),
            Modalities {
                image: Some(true),
                pdf: Some(false),
                ..Default::default()
            },
        );
        let reported = effective_modalities(inputs.target(&map, flash));
        assert_eq!(reported[0], state(true, S::Discovered));
        assert_eq!(reported[1], state(false, S::Discovered));
        assert_eq!(reported[2], state(false, S::Builtin));

        // An override equal to the report still names the override.
        inputs.user.insert(
            flash.into(),
            Modalities {
                image: Some(true),
                pdf: Some(true),
                ..Default::default()
            },
        );
        let forced = effective_modalities(inputs.target(&map, flash));
        assert_eq!(forced[0], state(true, S::Override));
        assert_eq!(forced[1], state(true, S::Override));
        assert_eq!(forced[2], state(false, S::Builtin));
    }

    #[test]
    fn custom_rows_never_take_builtin_discovery_reports() {
        use crate::media_capabilities::Modalities;
        let mut map = ModelOverridesMap::new();
        map.insert(
            "openai::shared".into(),
            ModelOverride {
                resolved_key: Some("sk".into()),
                ..Default::default()
            },
        );
        let mut inputs = MediaInputs::default();
        inputs
            .reports
            .insert("openai::shared".into(), Modalities::from_names(&["image"]));
        assert!(inputs.target(&map, "openai::shared").reported.is_unset());
        map.get_mut("openai::shared").unwrap().input_modalities = Modalities::from_names(&["file"]);
        let target = inputs.target(&map, "openai::shared");
        assert_eq!(target.reported.image, Some(false));
        assert_eq!(target.reported.pdf, Some(true));
    }

    #[test]
    fn builtin_kimi_resolves_to_moonshot_through_real_table() {
        // Locks kimi routing to Moonshot (thinking-disable dialect depends on it).
        let map = build_models_overrides(&builtin_models());
        for name in ["openai::kimi-k2.6", "openai::kimi-k3"] {
            assert_eq!(
                crate::config::resolve_dispatch_provider(&map, name),
                Some(ProviderName::Moonshot)
            );
        }
    }

    #[test]
    fn builtin_deepseek_resolves_to_deepseek_byok_slot() {
        // Namespacing is what makes routing registry-backed rather than a
        // genai prefix guess: drop the rows and the map lookup misses.
        let cfg = Config::default();
        let map = build_models_overrides(&builtin_models());
        for id in ["deepseek-flash", "deepseek-v4-flash", "deepseek-v4-pro"] {
            let genai_name = cfg.resolve_model(id);
            assert_eq!(genai_name, format!("deepseek::{id}"));
            assert_eq!(
                map.get(&genai_name).and_then(|o| o.byok_provider),
                Some(ProviderName::DeepSeek),
                "`{id}` must carry an explicit DeepSeek BYOK override"
            );
            // Endpoint stays unset so genai's DeepSeek default applies.
            assert!(map[&genai_name].endpoint.is_none());
            assert_eq!(
                crate::config::resolve_dispatch_provider(&map, &genai_name),
                Some(ProviderName::DeepSeek)
            );
        }
    }

    #[test]
    fn legacy_deepseek_flash_pins_keep_their_identity() {
        let cfg = Config::default();
        let id = "deepseek-v4-flash";
        let genai_name = "deepseek::deepseek-v4-flash";
        assert!(BUILTIN_MODELS
            .iter()
            .any(|model| model.id == id && model.genai_name == genai_name));
        assert_eq!(cfg.resolve_model(id), genai_name);
        assert_eq!(cfg.resolve_model(genai_name), genai_name);
    }

    #[test]
    fn builtin_gemini_resolves_to_gemini_byok_slot() {
        // Without the namespace a Google id routes to the Ollama fallback.
        let cfg = Config::default();
        let map = build_models_overrides(&builtin_models());
        let gemini_ids: Vec<&str> = BUILTIN_MODELS
            .iter()
            .filter(|m| m.provider == ProviderName::Gemini)
            .map(|m| m.id)
            .collect();
        assert!(!gemini_ids.is_empty(), "registry must carry Gemini rows");
        for id in gemini_ids {
            let genai_name = cfg.resolve_model(id);
            assert_eq!(genai_name, format!("gemini::{id}"));
            assert_eq!(
                map.get(&genai_name).and_then(|o| o.byok_provider),
                Some(ProviderName::Gemini),
                "`{id}` must carry an explicit Gemini BYOK override"
            );
            assert!(map[&genai_name].endpoint.is_none());
            assert_eq!(
                crate::config::resolve_dispatch_provider(&map, &genai_name),
                Some(ProviderName::Gemini)
            );
        }
    }

    #[test]
    fn builtin_gemini_ids_stay_on_genai_thinking_level_path() {
        // An id off the `gemini-3` path silently drops to legacy thinking.
        for m in BUILTIN_MODELS
            .iter()
            .filter(|m| m.provider == ProviderName::Gemini)
        {
            assert!(
                m.genai_name.contains("gemini-3"),
                "`{}` must match genai's gemini-3 thinking predicate",
                m.genai_name
            );
        }
    }

    #[test]
    fn custom_model_cannot_shadow_builtin_on_genai_name_collision() {
        // A built-in alias (kimi → Moonshot BYOK slot, no carried key).
        let mut map = ModelOverridesMap::new();
        map.insert(
            "openai::kimi-k2.6".to_string(),
            ModelOverride {
                byok_provider: Some(ProviderName::Moonshot),
                ..Default::default()
            },
        );
        // Custom model colliding on the same genai_name, carrying its own key.
        let custom = vec![
            (
                "openai::kimi-k2.6".to_string(),
                ModelOverride {
                    resolved_key: Some("oc-key".to_string()),
                    ..Default::default()
                },
            ),
            (
                "openai::glm-5.1".to_string(),
                ModelOverride {
                    resolved_key: Some("oc-key".to_string()),
                    ..Default::default()
                },
            ),
        ];
        overlay_custom_models(&mut map, custom);

        // Built-in kimi survives the collision — still Moonshot-routed, no key.
        let kimi = &map["openai::kimi-k2.6"];
        assert_eq!(kimi.byok_provider, Some(ProviderName::Moonshot));
        assert!(kimi.resolved_key.is_none());
        // Non-colliding custom model is added normally.
        assert!(map["openai::glm-5.1"].resolved_key.is_some());
    }

    /// A keyless incumbent resolves to the adapter's BYOK slot, so leaving it
    /// in place bills the user's own key for the custom provider's model.
    #[test]
    fn a_keyless_entry_loses_to_the_custom_row_that_owns_the_credential() {
        let mut map = ModelOverridesMap::new();
        map.insert(
            "openai_resp::gpt-5.5".to_string(),
            ModelOverride {
                endpoint: Some("https://somewhere.example/".to_string()),
                ..Default::default()
            },
        );
        let custom = vec![(
            "openai_resp::gpt-5.5".to_string(),
            ModelOverride {
                resolved_key: Some("subscription-token".to_string()),
                endpoint: Some("https://chatgpt.com/backend-api/codex/".to_string()),
                ..Default::default()
            },
        )];

        overlay_custom_models(&mut map, custom);

        let entry = &map["openai_resp::gpt-5.5"];
        assert_eq!(entry.resolved_key.as_deref(), Some("subscription-token"));
        assert_eq!(
            entry.endpoint.as_deref(),
            Some("https://chatgpt.com/backend-api/codex/")
        );
    }

    /// An operator entry naming a key source is deliberate config; a custom
    /// row must not hijack it just because it carries a decrypted key.
    #[test]
    fn an_operator_entry_with_a_key_source_survives_the_collision() {
        let mut map = ModelOverridesMap::new();
        for (name, held) in [
            (
                "openai::by-env",
                ModelOverride {
                    api_key_env: Some("OPERATOR_KEY".to_string()),
                    ..Default::default()
                },
            ),
            (
                "openai::by-slot",
                ModelOverride {
                    byok_provider: Some(ProviderName::Moonshot),
                    ..Default::default()
                },
            ),
        ] {
            map.insert(name.to_string(), held);
        }
        let custom: Vec<(String, ModelOverride)> = ["openai::by-env", "openai::by-slot"]
            .iter()
            .map(|n| {
                (
                    n.to_string(),
                    ModelOverride {
                        resolved_key: Some("custom-key".to_string()),
                        ..Default::default()
                    },
                )
            })
            .collect();

        overlay_custom_models(&mut map, custom);

        assert!(map["openai::by-env"].resolved_key.is_none());
        assert!(map["openai::by-slot"].resolved_key.is_none());
    }

    /// Only provider-recognized ids, operator keys and `<adapter>::<model>`
    /// (the only pin form for BYOK providers without registry rows) validate.
    #[test]
    fn is_valid_model_value_accepts_builtins_and_namespaced_names_only() {
        let mut cfg = Config::default();
        cfg.models.insert(
            "my-local".into(),
            ModelConfig {
                adapter: "ollama".into(),
                model_name: "llama3".into(),
                endpoint: None,
                api_key_env: None,
                byok_provider: None,
            },
        );
        for m in BUILTIN_MODELS {
            assert!(cfg.is_valid_model_value(m.id), "built-in id `{}`", m.id);
            assert!(cfg.is_valid_model_value(m.genai_name), "{}", m.genai_name);
        }
        for value in ["openai::gpt-4o", "groq::llama-3.3-70b", "my-local"] {
            assert!(cfg.is_valid_model_value(value), "{value}");
        }
        for value in ["haiku", "sonnet", "opus", "kimi", "totally-fake-alias", ""] {
            assert!(!cfg.is_valid_model_value(value), "{value:?}");
        }
    }

    /// Raw kimi ids mis-route to Ollama in genai, so they resolve namespaced.
    #[test]
    fn resolve_model_maps_builtin_ids_and_passes_the_rest_through() {
        let mut cfg = Config::default();
        cfg.models.insert(
            "kimi-k3".into(),
            ModelConfig {
                adapter: "openai".into(),
                model_name: "operator-kimi".into(),
                endpoint: None,
                api_key_env: None,
                byok_provider: None,
            },
        );
        for (id, want) in [
            ("kimi-k2.6", "openai::kimi-k2.6"),
            ("kimi-k3", "openai::operator-kimi"),
            ("claude-haiku-4-5", "claude-haiku-4-5"),
            ("claude-opus-4-7", "claude-opus-4-7"),
            ("claude-opus-4-8", "claude-opus-4-8"),
            ("openai::gpt-4o", "openai::gpt-4o"),
            ("unknown-model", "unknown-model"),
        ] {
            assert_eq!(cfg.resolve_model(id), want, "{id}");
        }
        assert_eq!(
            Config::default().resolve_model("kimi-k3"),
            "openai::kimi-k3"
        );
    }

    #[test]
    fn thinking_disable_support_is_per_model() {
        for (model, supported) in [
            ("openai::kimi-k2.7-code", false),
            ("openai::kimi-k3", false),
            ("openai::kimi-k2.6", true),
            ("claude-opus-4-8", true),
            ("openai::some-custom-model", true),
        ] {
            assert_eq!(model_supports_thinking_disable(model), supported, "{model}");
        }
    }

    #[tokio::test]
    async fn deepseek_flash_uses_openai_image_url_wire_format() {
        use base64::Engine as _;
        use genai::chat::{ChatMessage, ChatRequest, ContentPart};
        use genai::resolver::{AuthData, Endpoint, ServiceTargetResolver};
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "chatcmpl-deepseek-image",
                "object": "chat.completion",
                "created": 1,
                "model": "deepseek-flash",
                "choices": [{
                    "index": 0,
                    "message": {"role": "assistant", "content": "ok"},
                    "finish_reason": "stop"
                }]
            })))
            .mount(&server)
            .await;

        let endpoint = format!("{}/", server.uri());
        let resolver =
            ServiceTargetResolver::from_resolver_fn(move |mut target: genai::ServiceTarget| {
                target.endpoint = Endpoint::from_owned(endpoint.clone());
                target.auth = AuthData::from_single("test-key");
                Ok(target)
            });
        let client = genai::Client::builder()
            .with_service_target_resolver(resolver)
            .build()
            .expect("genai client builds");
        let model = "deepseek::deepseek-flash";
        assert!(crate::media_capabilities::supports_images(model));
        let image = include_bytes!("../../tests/fixtures/deepseek_image/one_pixel.png");
        let image_base64 = base64::engine::general_purpose::STANDARD.encode(image);
        let request = ChatRequest::new(vec![ChatMessage::user(vec![
            ContentPart::from_text("describe this image"),
            ContentPart::from_binary_base64(
                "image/png",
                image_base64.clone(),
                Some("one_pixel.png".to_string()),
            ),
        ])]);

        client
            .exec_chat(model, request, None)
            .await
            .expect("hermetic DeepSeek image request should succeed");

        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1);
        let body: serde_json::Value = serde_json::from_slice(&requests[0].body).unwrap();
        assert_eq!(body["model"], "deepseek-flash");
        assert_eq!(body["messages"][0]["role"], "user");
        let expected_url = format!("data:image/png;base64,{image_base64}");
        assert_eq!(
            body["messages"][0]["content"],
            serde_json::json!([
                {"type": "text", "text": "describe this image"},
                {
                    "type": "image_url",
                    "image_url": {"url": expected_url}
                }
            ])
        );
        let sent_url = body["messages"][0]["content"][1]["image_url"]["url"]
            .as_str()
            .unwrap();
        let sent_bytes = base64::engine::general_purpose::STANDARD
            .decode(sent_url.strip_prefix("data:image/png;base64,").unwrap())
            .unwrap();
        assert_eq!(sent_bytes, image);
        // Hermetic transport proof only; live acceptance requires an API account.
    }

    /// A family prefix, not a version list, on native and gateway routes;
    /// distill remixes live on hosts that reject the echo.
    #[test]
    fn deepseek_reasoning_echo_detection_spans_routes() {
        for model in [
            "deepseek::deepseek-v4-pro",
            "deepseek::deepseek-flash",
            "openai::deepseek/deepseek-v4-pro",
            "openai::deepseek/deepseek-flash",
            "openai::deepseek-chat",
            "openai::DeepSeek-V3",
            "fireworks::accounts/fireworks/models/deepseek-v3",
            "deepseek::deepseek-v5",
            "openai::deepseek/deepseek-v5",
            "openai::deepseek-v5-ultra",
        ] {
            assert!(model_wants_deepseek_reasoning_echo(model), "{model}");
        }
        for model in [
            "openai::deepseek-r1-distill-llama-70b",
            "gpt-4o",
            "openai::kimi-k3",
            "claude-opus-4-8",
        ] {
            assert!(!model_wants_deepseek_reasoning_echo(model), "{model}");
        }
    }

    #[test]
    fn builtin_rows_keep_their_tier_cap_and_recommendation() {
        let rows: Vec<_> = BUILTIN_MODELS
            .iter()
            .map(|m| {
                (
                    m.id,
                    m.tier_hint.unwrap(),
                    m.max_output_tokens,
                    m.recommended,
                )
            })
            .collect();
        let want = [
            ("claude-haiku-4-5", "cheap", Some(64_000), false),
            ("claude-sonnet-4-6", "normal", Some(128_000), false),
            ("claude-opus-4-8", "powerful", Some(128_000), true),
            ("claude-opus-4-7", "powerful", Some(128_000), false),
            ("kimi-k2.6", "normal", None, false),
            ("kimi-k3", "powerful", None, true),
            ("kimi-k2.7-code", "normal", None, false),
            ("deepseek-flash", "cheap", None, false),
            ("deepseek-v4-flash", "cheap", None, false),
            ("deepseek-v4-pro", "powerful", None, false),
            ("gemini-3.7-flash", "powerful", None, true),
            ("gemini-3.6-flash", "normal", None, false),
            ("gemini-3.5-flash", "normal", None, false),
            ("gemini-3.5-flash-lite", "cheap", None, false),
            ("gemini-3.1-flash-lite", "cheap", None, false),
        ];
        assert_eq!(rows, want);
    }

    #[test]
    fn builtin_ids_are_unique() {
        // Duplicate ids would make `GET /models` and heal picks ambiguous.
        for (i, a) in BUILTIN_MODELS.iter().enumerate() {
            assert!(
                !BUILTIN_MODELS[i + 1..].iter().any(|b| b.id == a.id),
                "duplicate built-in id `{}`",
                a.id
            );
        }
    }

    #[test]
    fn family_window_matches_the_bare_id_of_any_opus_spelling() {
        for model in [
            "claude-opus-4-8",
            "anthropic::claude-opus-5-5",
            "claude-opus-9-20300101",
        ] {
            assert_eq!(builtin_context_window(model), Some(1_000_000), "{model}");
        }
        for model in [
            "claude-sonnet-4-6",
            "anthropic::claude-opusx-5",
            "claude-opus-",
            "openai::gpt-6.1-sol",
        ] {
            assert_eq!(builtin_context_window(model), None, "{model}");
        }
    }

    #[test]
    fn cap_lookup_accepts_every_spelling_of_a_model() {
        // Bare id, genai name, and the namespaced form an operator pin or a
        // `[models.*]` key resolves to must all reach the same row.
        assert_eq!(builtin_max_output_tokens("claude-opus-4-8"), Some(128_000));
        assert_eq!(
            builtin_max_output_tokens("anthropic::claude-opus-4-8"),
            Some(128_000)
        );
        assert_eq!(builtin_max_output_tokens("openai::gpt-nonexistent"), None);
    }

    #[test]
    fn every_anthropic_row_carries_a_cap_and_no_other_row_does() {
        // A missing Anthropic cap silently un-bounds that model's reservation;
        // a cap on any other row is dead weight — nothing reserves for them.
        for m in BUILTIN_MODELS {
            assert_eq!(
                m.max_output_tokens.is_some(),
                m.genai_name.starts_with("claude-"),
                "{} cap presence",
                m.id
            );
        }
    }
}
