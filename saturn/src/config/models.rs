//! Built-in model registry, alias resolution, and the per-dispatch model
//! overrides map.

use super::{Config, ModelConfig};
use crate::provider_keys::ProviderName;
use std::collections::HashMap;

impl Config {
    /// Built-in aliases overlaid with operator `[models.*]` entries; operator
    /// entries win on key collision.
    pub fn merged_models(&self) -> HashMap<String, ModelConfig> {
        let mut models = builtin_models();
        for (k, v) in &self.models {
            models.insert(k.clone(), v.clone());
        }
        models
    }

    /// Resolve an alias to a genai model string: bare aliases resolve directly,
    /// `kimi`/operator entries → namespaced `adapter::model_name`; else verbatim.
    pub fn resolve_model(&self, alias: &str) -> String {
        // Namespaced entries use merged_models() for endpoint/byok overrides.
        if let Some(entry) = BUILTIN_MODELS
            .iter()
            .find(|m| m.id == alias && !m.genai_name.contains("::"))
        {
            return entry.genai_name.to_string();
        }

        // Merged built-in + operator [models.*] aliases.
        if let Some(model_config) = self.merged_models().get(alias) {
            return format!("{}::{}", model_config.adapter, model_config.model_name);
        }

        // Pass through verbatim (genai native model names).
        alias.to_string()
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

/// One row in the built-in registry. `is_alias` rows float to the newest
/// release via `genai_name`; non-alias rows are immutable pinned versions.
/// Add a model: append a pinned row, then re-point its alias.
pub struct BuiltinModel {
    pub id: &'static str,
    pub genai_name: &'static str,
    pub provider: ProviderName,
    pub label: &'static str,
    /// Custom endpoint for OpenAI-compatible providers; `None` for native genai adapters.
    pub endpoint: Option<&'static str>,
    /// Picker grouping hint, surfaced as `tier_hint`; display-only.
    pub tier_hint: Option<&'static str>,
    /// Featured in the picker's "Recommended" section.
    pub recommended: bool,
    /// Floating tier shortcut vs. immutable pinnable concrete version.
    pub is_alias: bool,
    /// Whether the provider honors thinking-disable; only used on Moonshot's
    /// `reasoning_effort=off` path.
    pub supports_thinking_disable: bool,
}

/// Compiled-in registry; order is API-stable (`GET /models`): floating
/// aliases first, then pinned versions per family. Only kimi needs namespaced BYOK.
pub const BUILTIN_MODELS: &[BuiltinModel] = &[
    BuiltinModel {
        id: "haiku",
        genai_name: "claude-haiku-4-5",
        provider: ProviderName::Anthropic,
        label: "Claude Haiku (latest)",
        endpoint: None,
        tier_hint: Some("cheap"),
        recommended: false,
        is_alias: true,
        supports_thinking_disable: true,
    },
    BuiltinModel {
        id: "sonnet",
        genai_name: "claude-sonnet-4-6",
        provider: ProviderName::Anthropic,
        label: "Claude Sonnet (latest)",
        endpoint: None,
        tier_hint: Some("normal"),
        recommended: false,
        is_alias: true,
        supports_thinking_disable: true,
    },
    BuiltinModel {
        id: "opus",
        genai_name: "claude-opus-4-8",
        provider: ProviderName::Anthropic,
        label: "Claude Opus (latest)",
        endpoint: None,
        tier_hint: Some("powerful"),
        recommended: true,
        is_alias: true,
        supports_thinking_disable: true,
    },
    // `.ai` (international) Moonshot endpoint, not `.cn` (needs Chinese phone).
    BuiltinModel {
        id: "kimi",
        genai_name: "openai::kimi-k2.6",
        provider: ProviderName::Moonshot,
        label: "Kimi (latest, Moonshot)",
        endpoint: Some("https://api.moonshot.ai/v1/"),
        tier_hint: Some("normal"),
        recommended: false,
        is_alias: true,
        supports_thinking_disable: true,
    },
    BuiltinModel {
        id: "claude-haiku-4-5",
        genai_name: "claude-haiku-4-5",
        provider: ProviderName::Anthropic,
        label: "Claude Haiku 4.5",
        endpoint: None,
        tier_hint: Some("cheap"),
        recommended: false,
        is_alias: false,
        supports_thinking_disable: true,
    },
    BuiltinModel {
        id: "claude-sonnet-4-6",
        genai_name: "claude-sonnet-4-6",
        provider: ProviderName::Anthropic,
        label: "Claude Sonnet 4.6",
        endpoint: None,
        tier_hint: Some("normal"),
        recommended: false,
        is_alias: false,
        supports_thinking_disable: true,
    },
    BuiltinModel {
        id: "claude-opus-4-7",
        genai_name: "claude-opus-4-7",
        provider: ProviderName::Anthropic,
        label: "Claude Opus 4.7",
        endpoint: None,
        tier_hint: Some("powerful"),
        recommended: false,
        is_alias: false,
        supports_thinking_disable: true,
    },
    BuiltinModel {
        id: "claude-opus-4-8",
        genai_name: "claude-opus-4-8",
        provider: ProviderName::Anthropic,
        label: "Claude Opus 4.8",
        endpoint: None,
        tier_hint: Some("powerful"),
        recommended: false,
        is_alias: false,
        supports_thinking_disable: true,
    },
    BuiltinModel {
        id: "kimi-k2.6",
        genai_name: "openai::kimi-k2.6",
        provider: ProviderName::Moonshot,
        label: "Kimi K2.6 (Moonshot)",
        endpoint: Some("https://api.moonshot.ai/v1/"),
        tier_hint: Some("normal"),
        recommended: false,
        is_alias: false,
        supports_thinking_disable: true,
    },
    // Pin-only; kimi alias stays on k2.6. Moonshot rejects thinking-disable here.
    BuiltinModel {
        id: "kimi-k2.7-code",
        genai_name: "openai::kimi-k2.7-code",
        provider: ProviderName::Moonshot,
        label: "Kimi K2.7 Code (Moonshot)",
        endpoint: Some("https://api.moonshot.ai/v1/"),
        tier_hint: Some("normal"),
        recommended: false,
        is_alias: false,
        supports_thinking_disable: false,
    },
];

/// Built-in aliases as `ModelConfig` for `merged_models()` overlay; only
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
                },
            )
        })
        .collect()
}

/// Overlay DB-backed custom-model overrides onto `base`. Built-in/operator
/// entries win on `genai_name` collision — a custom provider can't shadow e.g. `kimi`.
pub fn overlay_custom_models(base: &mut ModelOverridesMap, custom: Vec<(String, ModelOverride)>) {
    for (genai_name, ovr) in custom {
        base.entry(genai_name).or_insert(ovr);
    }
}

/// Shared detail fragment for "unknown model value" API errors — single
/// copy so wording can't drift across surfaces.
pub const UNKNOWN_MODEL_VALUE_DETAIL: &str =
    "does not match any known alias or namespaced genai model name";

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider_keys::ProviderName;

    #[test]
    fn builtin_kimi_resolves_to_moonshot_through_real_table() {
        // Locks kimi routing to Moonshot (thinking-disable dialect depends on it).
        let map = build_models_overrides(&builtin_models());
        assert_eq!(
            crate::config::resolve_dispatch_provider(&map, "openai::kimi-k2.6"),
            Some(ProviderName::Moonshot)
        );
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

    #[test]
    fn is_valid_model_value_accepts_all_builtin_aliases() {
        let cfg = Config::default();
        for alias in ["haiku", "sonnet", "opus", "kimi"] {
            assert!(
                cfg.is_valid_model_value(alias),
                "built-in alias `{}` should validate",
                alias
            );
        }
    }

    #[test]
    fn is_valid_model_value_accepts_namespaced_genai_name() {
        let cfg = Config::default();
        assert!(cfg.is_valid_model_value("openai::gpt-4o"));
        assert!(cfg.is_valid_model_value("anthropic::claude-opus-4-7"));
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
        // Raw "kimi" mis-routes to Ollama in genai; must resolve namespaced.
        let cfg = Config::default();
        assert_eq!(cfg.resolve_model("kimi"), "openai::kimi-k2.6");
    }

    #[test]
    fn resolve_model_haiku_returns_bare_genai_name() {
        let cfg = Config::default();
        assert_eq!(cfg.resolve_model("haiku"), "claude-haiku-4-5");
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
    fn kimi_k2_7_code_is_pinnable_but_alias_stays_on_k2_6() {
        // The coder is pin-only; the `kimi` alias intentionally stays on k2.6.
        let cfg = Config::default();
        assert_eq!(
            cfg.resolve_model("kimi-k2.7-code"),
            "openai::kimi-k2.7-code"
        );
        assert_eq!(cfg.resolve_model("kimi"), "openai::kimi-k2.6");
    }

    #[test]
    fn thinking_disable_support_is_per_model() {
        // kimi-k2.7-code forces thinking on; unknown models default to true.
        assert!(!model_supports_thinking_disable("openai::kimi-k2.7-code"));
        assert!(model_supports_thinking_disable("openai::kimi-k2.6"));
        assert!(model_supports_thinking_disable("claude-opus-4-8"));
        assert!(model_supports_thinking_disable("openai::some-custom-model"));
    }

    #[test]
    fn pinned_opus_versions_resolve_without_drift() {
        // Pinned versions never drift; the floating alias points at the newest.
        let cfg = Config::default();
        assert_eq!(cfg.resolve_model("claude-opus-4-7"), "claude-opus-4-7");
        assert_eq!(cfg.resolve_model("claude-opus-4-8"), "claude-opus-4-8");
        assert_eq!(cfg.resolve_model("opus"), "claude-opus-4-8");
    }

    #[test]
    fn every_floating_alias_points_at_a_pinned_version() {
        // Every floating alias's target must exist as a pinned version row.
        for alias in BUILTIN_MODELS.iter().filter(|m| m.is_alias) {
            assert!(
                BUILTIN_MODELS
                    .iter()
                    .any(|m| !m.is_alias && m.genai_name == alias.genai_name),
                "floating alias `{}` -> `{}` has no pinned version row",
                alias.id,
                alias.genai_name
            );
        }
    }
}
