//! Built-in model registry, alias resolution, and the per-dispatch model
//! overrides map.

use super::{Config, ModelConfig};
use crate::provider_keys::ProviderName;
use std::collections::HashMap;

impl Config {
    /// Merged view of compiled-in built-in aliases (e.g. `kimi`) overlaid
    /// with operator `[models.*]` entries. Operator entries with the same
    /// key win — a `[models.kimi]` stanza in `saturn.toml` overrides the
    /// built-in (custom Moonshot deployment, pinned model version, etc.).
    pub fn merged_models(&self) -> HashMap<String, ModelConfig> {
        let mut models = builtin_models();
        for (k, v) in &self.models {
            models.insert(k.clone(), v.clone());
        }
        models
    }

    /// Resolve a CLI model alias to a genai model string.
    ///
    /// Built-in CLI shortcuts (haiku/sonnet/opus) resolve via the bare-name
    /// arm of the `BUILTIN_MODELS` table; the built-in `kimi` alias (and
    /// operator `[models.*]` entries) resolve to namespaced
    /// `adapter::model_name` strings via the merged models map. Anything
    /// unknown passes through verbatim (genai native names like "openai::gpt-4o").
    pub fn resolve_model(&self, alias: &str) -> String {
        // BUILTIN_MODELS table is the source-of-truth for built-in alias
        // shapes. Bare-genai-name entries (no `::` in genai_name) resolve
        // here directly — genai routes them by model name. Namespaced
        // entries fall through to the merged_models() lookup below, which
        // materializes them as ModelConfig rows (so the resolver picks up
        // endpoint + byok_provider overrides).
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

        // Pass through verbatim (genai native model names)
        alias.to_string()
    }

    /// True if `value` is a known alias (CLI shortcut, built-in, operator
    /// `[models.*]` entry) or a raw namespaced genai model name. Used by
    /// every API surface that accepts a model string (tier-models endpoint,
    /// `POST /agents`, `PUT /agents/{id}`) to catch typos before they reach
    /// dispatch and surface as a runtime adapter mis-route.
    pub fn is_valid_model_value(&self, value: &str) -> bool {
        if matches!(value, "haiku" | "sonnet" | "opus") {
            return true;
        }
        if self.merged_models().contains_key(value) {
            return true;
        }
        // Namespaced genai model names (e.g. "openai::gpt-4o") pass through
        // resolve_model verbatim and are valid by construction.
        value.contains("::")
    }
}

/// One row of the per-dispatch overrides map. `byok_provider` (if set)
/// takes precedence over `api_key_env`; mutual exclusion is enforced at
/// config-load via `validate_model_config`. `resolved_key` is set only for
/// DB-backed custom-provider models (decrypted in-memory; never serialized,
/// redacted in `Debug`) and short-circuits auth to the carried key.
#[derive(Clone, Default)]
pub struct ModelOverride {
    pub endpoint: Option<String>,
    pub api_key_env: Option<String>,
    pub byok_provider: Option<ProviderName>,
    /// Decrypted API key for a DB-backed custom-provider model. In-memory
    /// only — loaded from the encrypted `credentials` row at startup / on
    /// registry mutation. Takes precedence over every other auth branch.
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

/// Map of full namespaced genai model string → override entry. Holds the
/// merged `[models.X]` config entries (built-in aliases + operator overrides)
/// plus DB-backed custom-provider models folded in at startup / on mutation.
/// Wrapped in `Arc<RwLock<…>>` at the app layer: read by the genai resolver
/// closure and the executor pre-LLM gate on every dispatch, rewritten (in
/// place) when the custom-provider registry changes — no restart.
pub type ModelOverridesMap = HashMap<String, ModelOverride>;

/// One row in the built-in model registry. Source-of-truth for every
/// CLI-shortcut alias (`haiku`/`sonnet`/`opus`/`kimi`); drives the
/// `GET /api/v1/models` discovery endpoint, `Config::resolve_model`'s
/// alias lookup, and `builtin_models()`'s `ModelConfig` construction.
///
/// `genai_name` is bare (`"claude-haiku-4-5"`) when genai auto-routes by
/// model name to a built-in adapter, or namespaced (`"openai::kimi-k2.6"`)
/// when alias-level routing is required (custom endpoint, alias-specific
/// BYOK provider). Namespaced entries also need an `endpoint` value;
/// `builtin_models()` materializes them into `ModelConfig` rows so the
/// resolver picks up the override.
///
/// **Bump site:** adding a new built-in alias requires a new row here.
/// `builtin_label`'s job is handled by the `label` field; no second
/// static map to keep in sync.
pub struct BuiltinModel {
    pub id: &'static str,
    pub genai_name: &'static str,
    pub provider: ProviderName,
    pub label: &'static str,
    /// Custom endpoint URL — set for OpenAI-compatible providers like
    /// Moonshot. `None` for native genai adapters that hit their default
    /// endpoint.
    pub endpoint: Option<&'static str>,
    /// Picker grouping hint (`cheap`|`normal`|`powerful`); surfaced by
    /// `GET /models` as `tier_hint`. Display-only — not the `[tiers]` system.
    pub tier_hint: Option<&'static str>,
    /// Featured in the picker's "Recommended" section.
    pub recommended: bool,
}

/// Compiled-in registry of built-in model aliases. Order is API-stable
/// (the `GET /models` endpoint returns entries in this order). Kimi is the
/// only entry that requires alias-level BYOK routing today; haiku/sonnet/opus
/// dispatch via `AdapterKind::Anthropic` and need no endpoint override.
pub const BUILTIN_MODELS: &[BuiltinModel] = &[
    BuiltinModel {
        id: "haiku",
        genai_name: "claude-haiku-4-5",
        provider: ProviderName::Anthropic,
        label: "Claude Haiku 4.5",
        endpoint: None,
        tier_hint: Some("cheap"),
        recommended: false,
    },
    BuiltinModel {
        id: "sonnet",
        genai_name: "claude-sonnet-4-6",
        provider: ProviderName::Anthropic,
        label: "Claude Sonnet 4.6",
        endpoint: None,
        tier_hint: Some("normal"),
        recommended: false,
    },
    BuiltinModel {
        id: "opus",
        genai_name: "claude-opus-4-7",
        provider: ProviderName::Anthropic,
        label: "Claude Opus 4.7",
        endpoint: None,
        tier_hint: Some("powerful"),
        recommended: true,
    },
    // Endpoint matches the international (`.ai`) Moonshot deployment used
    // in saturn.docker.toml — not the China-region (`.cn`) endpoint which
    // requires a Chinese phone number. Alias name `kimi` matches the model
    // family; BYOK slot is `moonshot` to match the `MOONSHOT_API_KEY`
    // convention and the company-name pattern of every other provider.
    BuiltinModel {
        id: "kimi",
        genai_name: "openai::kimi-k2.6",
        provider: ProviderName::Moonshot,
        label: "Kimi K2.6 (Moonshot)",
        endpoint: Some("https://api.moonshot.ai/v1/"),
        tier_hint: Some("normal"),
        recommended: false,
    },
];

/// Built-in model aliases compiled into the binary, in `ModelConfig` shape
/// suitable for `merged_models()` overlay. Only entries with namespaced
/// `genai_name` (those needing alias-level routing — endpoint override or
/// BYOK-provider override) materialize here; bare-genai-name aliases like
/// haiku/sonnet/opus resolve through `resolve_model`'s direct table lookup.
///
/// Operator `[models.X]` entries with the same key win over these via
/// `merged_models()`'s overlay.
fn builtin_models() -> HashMap<String, ModelConfig> {
    let mut m = HashMap::new();
    for entry in BUILTIN_MODELS {
        // Bare genai names (haiku/sonnet/opus) need no ModelConfig — the
        // resolver returns them as-is and genai routes by model name.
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

/// Validate a single `ModelConfig`'s field constraints. Currently: reject
/// entries that set both `api_key_env` and `byok_provider` (only one auth
/// source per alias).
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

/// Build the per-dispatch overrides map from the merged models map (built-in
/// aliases + operator `[models.*]` entries). Keyed by the full namespaced
/// genai model string (e.g. `"openai::kimi-k2.6"`). Shared at runtime by:
///   - `build_service_target_resolver` (resolver path — applies overrides
///     during genai dispatch).
///   - `check_provider_key_required` in the executor (pre-LLM gate —
///     skips halting when a custom `api_key_env` is configured, and checks
///     the alias-specified `byok_provider` slot before falling back to the
///     adapter-derived BYOK slot).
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

/// Overlay DB-backed custom-model overrides onto a `base` map built from
/// built-in + operator `[models.*]` entries. Built-in/operator entries WIN on a
/// `genai_name` collision (`or_insert`), so a custom provider's model can never
/// silently shadow a built-in alias like `kimi` (which would route the agent
/// through the custom key/endpoint while the UI still shows the built-in).
/// Shared by startup (`main.rs`) and the runtime rebuild (`rebuild_and_swap`)
/// so the two paths can't diverge on collision precedence.
pub fn overlay_custom_models(base: &mut ModelOverridesMap, custom: Vec<(String, ModelOverride)>) {
    for (genai_name, ovr) in custom {
        base.entry(genai_name).or_insert(ovr);
    }
}

/// Shared detail fragment for "unknown model value" API errors. Every
/// surface that rejects via `Config::is_valid_model_value` (`POST /agents`,
/// `PUT /agents/{id}`, the tier-models settings endpoint) composes its
/// wire message around this single copy so the wording can't drift.
pub const UNKNOWN_MODEL_VALUE_DETAIL: &str =
    "does not match any known alias or namespaced genai model name";

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider_keys::ProviderName;

    #[test]
    fn builtin_kimi_resolves_to_moonshot_through_real_table() {
        // End-to-end through the real built-in table: BUILTIN_MODELS →
        // build_models_overrides → resolve_dispatch_provider. Locks the
        // kimi=Moonshot routing the thinking-disable dialect depends on against
        // a BUILTIN_MODELS edit (the hand-built override tests don't catch a
        // table regression).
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
        // A custom provider (e.g. OpenCode Go) whose model collides on the same
        // genai_name, carrying its own key and no BYOK slot.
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
        // Locks the bug: previously the per-agent dispatch path took `"kimi"`
        // raw and genai routed it to Ollama. resolve_model must produce the
        // BUILTIN_MODELS kimi.genai_name verbatim.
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
}
