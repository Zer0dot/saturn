//! Built-in model registry, model-id resolution, and the per-dispatch model
//! overrides map.

use super::{Config, ModelConfig};
use crate::provider_keys::ProviderName;
use std::collections::HashMap;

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

    /// Resolve a model id to a genai model string: namespaced built-ins and
    /// operator `[models.*]` entries → `adapter::model_name`; else verbatim.
    pub fn resolve_model(&self, alias: &str) -> String {
        if let Some(model_config) = self.merged_models().get(alias) {
            return format!("{}::{}", model_config.adapter, model_config.model_name);
        }

        // Pass through verbatim (bare built-in ids ARE genai native names).
        alias.to_string()
    }

    /// Whether `<adapter>::<model>` is already minted by a built-in or
    /// operator entry. A custom row minting the same name loses the override
    /// slot to it and then dispatches on that entry's key — the wrong account
    /// pays, and the user's own endpoint is never called.
    pub fn genai_name_is_reserved(&self, genai_name: &str) -> bool {
        BUILTIN_MODELS.iter().any(|m| m.genai_name == genai_name)
            || self
                .merged_models()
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
        !model.contains("::")
            || overrides.contains_key(&model)
            || self.genai_name_is_reserved(&model)
            || crate::model_discovery::find_discovered(discovered, &model).is_some()
    }

    /// True if `value` is a known built-in id/genai_name, operator `[models.*]`
    /// entry, or namespaced genai name — catches typos before dispatch.
    pub fn is_valid_model_value(&self, value: &str) -> bool {
        // Also match genai_name so pinning a concrete version validates.
        if BUILTIN_MODELS
            .iter()
            .any(|m| m.id == value || m.genai_name == value)
        {
            return true;
        }
        if self.merged_models().contains_key(value) {
            return true;
        }
        // Namespaced names pass through verbatim — valid by construction.
        value.contains("::")
    }
}

/// Registry's max output tokens for a resolved model, `None` if unknown.
/// Static fallback for the `max_tokens` reservation when discovery hasn't
/// landed; matches on `genai_name` or the bare `id`.
pub fn builtin_max_output_tokens(genai_name: &str) -> Option<u32> {
    // Rows carry either spelling (`claude-opus-4-8`, `gemini::gemini-3.7-flash`)
    // and operator pins add their own, so match the full name before the bare
    // one — same order the discovery lookup uses.
    let bare = genai_name.rsplit("::").next().unwrap_or(genai_name);
    BUILTIN_MODELS
        .iter()
        .find(|m| m.genai_name == genai_name || m.id == genai_name)
        .or_else(|| {
            BUILTIN_MODELS
                .iter()
                .find(|m| m.genai_name == bare || m.id == bare)
        })
        .and_then(|m| m.max_output_tokens)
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

/// Whether a resolved model honors thinking-disable; looks up `genai_name` in
/// `BUILTIN_MODELS`, defaults `true` if unknown. Only used on Moonshot's off-path.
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
    /// Decrypted key for a DB-backed custom-provider model; in-memory only,
    /// takes precedence over every other auth branch.
    pub resolved_key: Option<String>,
    /// Registered but unusable: never fall through to the native BYOK slot.
    pub deny: bool,
    /// Limits the managed catalog reported for this model.
    pub limits: ModelLimits,
    /// What the custom provider's model listing reported; unset = unreported.
    pub input_modalities: crate::media_capabilities::Modalities,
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

/// Provider-reported token limits for one model.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ModelLimits {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_input_tokens: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<usize>,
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

/// Namespaced genai name → override entry; merges built-ins, operator
/// overrides, DB custom models. `Arc<RwLock<…>>` at app layer — no restart needed.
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
    /// Picker grouping hint, surfaced as `tier_hint`; also tier-heal preference.
    pub tier_hint: Option<&'static str>,
    /// Featured in the picker's "Recommended" section.
    pub recommended: bool,
    /// Whether the provider honors thinking-disable; only used on Moonshot's
    /// `reasoning_effort=off` path.
    pub supports_thinking_disable: bool,
    /// Provider's own max output tokens. Caps the `max_tokens` reservation
    /// without waiting on discovery, which is async, Anthropic-only, and can
    /// fail. Every current row sits above both reservation ceilings, so it
    /// binds only if a future row drops under one or a ceiling rises.
    /// `None` where we don't send a reservation anyway (non-Anthropic).
    pub max_output_tokens: Option<u32>,
}

/// Compiled-in registry; order is API-stable (`GET /models`) and doubles as
/// tier-heal preference — first row matching a tier hint wins the heal.
pub const BUILTIN_MODELS: &[BuiltinModel] = &[
    BuiltinModel {
        id: "claude-haiku-4-5",
        genai_name: "claude-haiku-4-5",
        provider: ProviderName::Anthropic,
        label: "Claude Haiku 4.5",
        endpoint: None,
        tier_hint: Some("cheap"),
        recommended: false,
        supports_thinking_disable: true,
        max_output_tokens: Some(64_000),
    },
    BuiltinModel {
        id: "claude-sonnet-4-6",
        genai_name: "claude-sonnet-4-6",
        provider: ProviderName::Anthropic,
        label: "Claude Sonnet 4.6",
        endpoint: None,
        tier_hint: Some("normal"),
        recommended: false,
        supports_thinking_disable: true,
        max_output_tokens: Some(128_000),
    },
    // 4-8 before 4-7 so a powerful-tier heal lands on the newer opus.
    BuiltinModel {
        id: "claude-opus-4-8",
        genai_name: "claude-opus-4-8",
        provider: ProviderName::Anthropic,
        label: "Claude Opus 4.8",
        endpoint: None,
        tier_hint: Some("powerful"),
        recommended: true,
        supports_thinking_disable: true,
        max_output_tokens: Some(128_000),
    },
    BuiltinModel {
        id: "claude-opus-4-7",
        genai_name: "claude-opus-4-7",
        provider: ProviderName::Anthropic,
        label: "Claude Opus 4.7",
        endpoint: None,
        tier_hint: Some("powerful"),
        recommended: false,
        supports_thinking_disable: true,
        max_output_tokens: Some(128_000),
    },
    // `.ai` (international) Moonshot endpoint, not `.cn` (needs Chinese phone).
    BuiltinModel {
        id: "kimi-k2.6",
        genai_name: "openai::kimi-k2.6",
        provider: ProviderName::Moonshot,
        label: "Kimi K2.6 (Moonshot)",
        endpoint: Some("https://api.moonshot.ai/v1/"),
        tier_hint: Some("normal"),
        recommended: false,
        supports_thinking_disable: true,
        max_output_tokens: None,
    },
    // K3 always thinks — Moonshot rejects an explicit thinking-disable.
    BuiltinModel {
        id: "kimi-k3",
        genai_name: "openai::kimi-k3",
        provider: ProviderName::Moonshot,
        label: "Kimi K3 (Moonshot)",
        endpoint: Some("https://api.moonshot.ai/v1/"),
        tier_hint: Some("powerful"),
        recommended: true,
        supports_thinking_disable: false,
        max_output_tokens: None,
    },
    // Moonshot rejects thinking-disable here too.
    BuiltinModel {
        id: "kimi-k2.7-code",
        genai_name: "openai::kimi-k2.7-code",
        provider: ProviderName::Moonshot,
        label: "Kimi K2.7 Code (Moonshot)",
        endpoint: Some("https://api.moonshot.ai/v1/"),
        tier_hint: Some("normal"),
        recommended: false,
        supports_thinking_disable: false,
        max_output_tokens: None,
    },
    // Namespaced unlike the bare Anthropic rows: genai's own docs disagree on
    // whether the `deepseek-` prefix is contractual, so pin the adapter.
    BuiltinModel {
        id: "deepseek-flash",
        genai_name: "deepseek::deepseek-flash",
        provider: ProviderName::DeepSeek,
        label: "DeepSeek V4.1 Flash",
        endpoint: None,
        tier_hint: Some("cheap"),
        recommended: false,
        supports_thinking_disable: true,
        max_output_tokens: None,
    },
    BuiltinModel {
        id: "deepseek-v4-flash",
        genai_name: "deepseek::deepseek-v4-flash",
        provider: ProviderName::DeepSeek,
        label: "DeepSeek V4 Flash",
        endpoint: None,
        tier_hint: Some("cheap"),
        recommended: false,
        supports_thinking_disable: true,
        max_output_tokens: None,
    },
    BuiltinModel {
        id: "deepseek-v4-pro",
        genai_name: "deepseek::deepseek-v4-pro",
        provider: ProviderName::DeepSeek,
        label: "DeepSeek V4 Pro",
        endpoint: None,
        tier_hint: Some("powerful"),
        recommended: false,
        supports_thinking_disable: true,
        max_output_tokens: None,
    },
    // Namespaced: a bare name reaches Gemini only on a `gemini` prefix, so
    // any other Google id (gemma) would route to the Ollama fallback.
    BuiltinModel {
        id: "gemini-3.7-flash",
        genai_name: "gemini::gemini-3.7-flash",
        provider: ProviderName::Gemini,
        label: "Gemini 3.7 Flash",
        endpoint: None,
        tier_hint: Some("powerful"),
        recommended: true,
        supports_thinking_disable: true,
        max_output_tokens: None,
    },
    BuiltinModel {
        id: "gemini-3.6-flash",
        genai_name: "gemini::gemini-3.6-flash",
        provider: ProviderName::Gemini,
        label: "Gemini 3.6 Flash",
        endpoint: None,
        tier_hint: Some("normal"),
        recommended: false,
        supports_thinking_disable: true,
        max_output_tokens: None,
    },
    BuiltinModel {
        id: "gemini-3.5-flash",
        genai_name: "gemini::gemini-3.5-flash",
        provider: ProviderName::Gemini,
        label: "Gemini 3.5 Flash",
        endpoint: None,
        tier_hint: Some("normal"),
        recommended: false,
        supports_thinking_disable: true,
        max_output_tokens: None,
    },
    BuiltinModel {
        id: "gemini-3.5-flash-lite",
        genai_name: "gemini::gemini-3.5-flash-lite",
        provider: ProviderName::Gemini,
        label: "Gemini 3.5 Flash-Lite",
        endpoint: None,
        tier_hint: Some("cheap"),
        recommended: false,
        supports_thinking_disable: true,
        max_output_tokens: None,
    },
    BuiltinModel {
        id: "gemini-3.1-flash-lite",
        genai_name: "gemini::gemini-3.1-flash-lite",
        provider: ProviderName::Gemini,
        label: "Gemini 3.1 Flash-Lite",
        endpoint: None,
        tier_hint: Some("cheap"),
        recommended: false,
        supports_thinking_disable: true,
        max_output_tokens: None,
    },
];

/// Whether a model's endpoint speaks DeepSeek's reasoning-echo contract
/// (thinking mode 400s unless replayed `reasoning_content` is passed back).
/// Matches the family on any route — native adapter or an OpenAI-wire
/// gateway slug (`openai::deepseek/deepseek-v4-pro`, OpenRouter-style).
/// `distill` remixes are excluded: their hosts (e.g. Cerebras) speak plain
/// OpenAI wire and reject the field instead.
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

/// Built-in rows as `ModelConfig` for `merged_models()` overlay; only
/// namespaced entries needing endpoint/BYOK override materialize here.
fn builtin_models() -> HashMap<String, ModelConfig> {
    let mut m = HashMap::new();
    for entry in BUILTIN_MODELS {
        // Bare genai names need no ModelConfig; genai routes by model name.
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

/// Build the per-dispatch overrides map from merged models, keyed by full
/// namespaced genai name. Used by genai dispatch + the executor's provider-key gate.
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
                    resolved_key: None,
                    deny: false,
                    limits: ModelLimits::default(),
                    input_modalities: Default::default(),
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
        match base.get(&genai_name) {
            // An incumbent naming no key source at all would dispatch on the
            // adapter's BYOK slot — the wrong account pays for a model only
            // the custom row can authenticate.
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

/// Shared detail fragment for "unknown model value" API errors — single
/// copy so wording can't drift across surfaces.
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
        assert!(cfg.is_valid_model_value(id));
        assert!(cfg.is_valid_model_value(genai_name));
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

    #[test]
    fn is_valid_model_value_accepts_every_builtin_id() {
        let cfg = Config::default();
        for m in BUILTIN_MODELS {
            assert!(
                cfg.is_valid_model_value(m.id),
                "built-in id `{}` should validate",
                m.id
            );
        }
    }

    #[test]
    fn floating_alias_ids_are_gone() {
        // Aliases left the registry; only provider-recognized ids validate.
        let cfg = Config::default();
        for alias in ["haiku", "sonnet", "opus", "kimi"] {
            assert!(
                !cfg.is_valid_model_value(alias),
                "removed alias `{}` must no longer validate",
                alias
            );
        }
    }

    /// `<adapter>::<model>` is the only reachable pin form for BYOK providers
    /// with no built-in registry rows (OpenAI, Groq, Gemini, …), and it is
    /// documented as such — it must stay valid on its own.
    #[test]
    fn is_valid_model_value_accepts_a_bare_namespaced_name() {
        let cfg = Config::default();
        assert!(cfg.is_valid_model_value("openai::gpt-4o"));
        assert!(cfg.is_valid_model_value("groq::llama-3.3-70b"));
        assert!(
            cfg.is_valid_model_value("openai::kimi-k3"),
            "a built-in namespaced genai_name stays pinnable"
        );
    }

    #[test]
    fn is_valid_model_value_rejects_unknown_alias() {
        let cfg = Config::default();
        assert!(!cfg.is_valid_model_value("totally-fake-alias"));
    }

    #[test]
    fn is_valid_model_value_rejects_empty_string() {
        let cfg = Config::default();
        assert!(!cfg.is_valid_model_value(""));
    }

    #[test]
    fn resolve_model_kimi_returns_namespaced_genai_name() {
        // Raw kimi ids mis-route to Ollama in genai; must resolve namespaced.
        let cfg = Config::default();
        assert_eq!(cfg.resolve_model("kimi-k2.6"), "openai::kimi-k2.6");
        assert_eq!(cfg.resolve_model("kimi-k3"), "openai::kimi-k3");
    }

    #[test]
    fn resolve_model_bare_builtin_returns_bare_genai_name() {
        let cfg = Config::default();
        assert_eq!(cfg.resolve_model("claude-haiku-4-5"), "claude-haiku-4-5");
    }

    #[test]
    fn resolve_model_namespaced_passes_through() {
        let cfg = Config::default();
        assert_eq!(cfg.resolve_model("openai::gpt-4o"), "openai::gpt-4o");
    }

    #[test]
    fn is_valid_model_value_accepts_pinned_concrete_versions() {
        // Bare concrete ids must validate so agents can pin any family version.
        let cfg = Config::default();
        for value in [
            "claude-opus-4-7", // old
            "claude-opus-4-8", // new
            "claude-haiku-4-5",
            "claude-sonnet-4-6",
            "kimi-k2.6",
            "kimi-k3",
            "kimi-k2.7-code",
        ] {
            assert!(
                cfg.is_valid_model_value(value),
                "pinned version `{}` should validate",
                value
            );
        }
    }

    #[test]
    fn thinking_disable_support_is_per_model() {
        // kimi-k3/k2.7-code force thinking on; unknown models default to true.
        assert!(!model_supports_thinking_disable("openai::kimi-k2.7-code"));
        assert!(!model_supports_thinking_disable("openai::kimi-k3"));
        assert!(model_supports_thinking_disable("openai::kimi-k2.6"));
        assert!(model_supports_thinking_disable("claude-opus-4-8"));
        assert!(model_supports_thinking_disable("openai::some-custom-model"));
    }

    #[test]
    fn concrete_versions_resolve_without_drift() {
        let cfg = Config::default();
        assert_eq!(cfg.resolve_model("claude-opus-4-7"), "claude-opus-4-7");
        assert_eq!(cfg.resolve_model("claude-opus-4-8"), "claude-opus-4-8");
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

    #[test]
    fn deepseek_reasoning_echo_detection_spans_routes() {
        // Native adapter and OpenAI-wire gateway slugs both count.
        assert!(model_wants_deepseek_reasoning_echo(
            "deepseek::deepseek-v4-pro"
        ));
        assert!(model_wants_deepseek_reasoning_echo(
            "deepseek::deepseek-flash"
        ));
        assert!(model_wants_deepseek_reasoning_echo(
            "openai::deepseek/deepseek-v4-pro"
        ));
        assert!(model_wants_deepseek_reasoning_echo(
            "openai::deepseek/deepseek-flash"
        ));
        assert!(model_wants_deepseek_reasoning_echo("openai::deepseek-chat"));
        assert!(model_wants_deepseek_reasoning_echo("openai::DeepSeek-V3"));
        assert!(model_wants_deepseek_reasoning_echo(
            "fireworks::accounts/fireworks/models/deepseek-v3"
        ));
        // Family prefix, not a version list — future models match unedited.
        assert!(model_wants_deepseek_reasoning_echo("deepseek::deepseek-v5"));
        assert!(model_wants_deepseek_reasoning_echo(
            "openai::deepseek/deepseek-v5"
        ));
        assert!(model_wants_deepseek_reasoning_echo(
            "openai::deepseek-v5-ultra"
        ));
    }

    #[test]
    fn deepseek_reasoning_echo_detection_excludes_distills_and_foreign_models() {
        // Distill remixes live on hosts that reject the reasoning echo.
        assert!(!model_wants_deepseek_reasoning_echo(
            "openai::deepseek-r1-distill-llama-70b"
        ));
        assert!(!model_wants_deepseek_reasoning_echo("gpt-4o"));
        assert!(!model_wants_deepseek_reasoning_echo("openai::kimi-k3"));
        assert!(!model_wants_deepseek_reasoning_echo("claude-opus-4-8"));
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
}

#[cfg(test)]
mod output_cap_tests {
    use super::*;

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
