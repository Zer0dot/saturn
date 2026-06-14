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

    /// True if `value` is a known built-in (a floating alias `id` like `opus`
    /// or a pinned version `id`/`genai_name` like `claude-opus-4-8`), an
    /// operator `[models.*]` entry, or a raw namespaced genai model name. Used
    /// by every API surface that accepts a model string (tier-models endpoint,
    /// `POST /agents`, `PUT /agents/{id}`) to catch typos before they reach
    /// dispatch and surface as a runtime adapter mis-route.
    pub fn is_valid_model_value(&self, value: &str) -> bool {
        // Registry-driven — the single source of truth for built-in values.
        // Matching `genai_name` (not just `id`) is what lets an agent pin a
        // bare concrete Anthropic version (`claude-opus-4-7`); without it,
        // bare names fail here even though `resolve_model` passes them through.
        if BUILTIN_MODELS
            .iter()
            .any(|m| m.id == value || m.genai_name == value)
        {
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

/// Whether the given resolved model (genai name, e.g. `openai::kimi-k2.6`)
/// honors an explicit thinking-disable request. Looks the model up in
/// `BUILTIN_MODELS` by `genai_name`; defaults to `true` for anything not in
/// the table (operator/custom models — assume disable works unless we know
/// otherwise). Only meaningful on the Moonshot `reasoning_effort=off` path,
/// where `stream_chat_options` consults it before sending the disable body.
pub fn model_supports_thinking_disable(genai_name: &str) -> bool {
    BUILTIN_MODELS
        .iter()
        .find(|m| m.genai_name == genai_name)
        .map(|m| m.supports_thinking_disable)
        .unwrap_or(true)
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
/// built-in model value an agent can hold; drives the `GET /api/v1/models`
/// discovery endpoint, `Config::resolve_model`'s lookup, `builtin_models()`'s
/// `ModelConfig` construction, and `Config::is_valid_model_value`.
///
/// Two row roles, distinguished by `is_alias`:
/// - **Floating alias** (`is_alias = true`) — a tier shortcut (`opus`) whose
///   `genai_name` is re-pointed to the newest release. These are the only
///   rows that mutate, and the `[tiers]` defaults reference them by `id`.
/// - **Pinned version** (`is_alias = false`) — an immutable concrete version
///   (`claude-opus-4-8`). An agent pinned to one never drifts when an alias
///   floats. This is how old and new models coexist: keep the old version
///   row, append the new one.
///
/// `genai_name` is bare (`"claude-haiku-4-5"`) when genai auto-routes by
/// model name to a built-in adapter, or namespaced (`"openai::kimi-k2.6"`)
/// when alias-level routing is required (custom endpoint, alias-specific
/// BYOK provider). Namespaced entries also need an `endpoint` value;
/// `builtin_models()` materializes them into `ModelConfig` rows so the
/// resolver picks up the override.
///
/// **Adding a model:** append a `is_alias = false` version row (never mutate
/// an existing one — that retires the old model), then re-point the matching
/// floating alias's `genai_name`/`label` to it.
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
    /// `true` for a floating tier shortcut (`opus`) that re-points to the
    /// newest release; `false` for an immutable, pinnable concrete version
    /// (`claude-opus-4-8`). Surfaced by `GET /models` so the picker can split
    /// "latest" shortcuts from explicit version choices.
    pub is_alias: bool,
    /// Whether the provider honors an explicit "disable thinking" request for
    /// this model. Consulted ONLY on the Moonshot `reasoning_effort=off` path
    /// (`stream_chat_options` sends `thinking:{"type":"disabled"}`):
    /// `kimi-k2.7-code` forces thinking on and 400s on `disabled`, so it is
    /// `false`. `true` (and unused) for non-Moonshot rows.
    pub supports_thinking_disable: bool,
}

/// Compiled-in registry of built-in models. Order is API-stable (the
/// `GET /models` endpoint returns entries in this order): floating tier
/// aliases first, then pinned concrete versions grouped by family.
///
/// The kimi entries are the only ones that require alias-level BYOK routing
/// (namespaced `genai_name` + endpoint); the Anthropic entries dispatch via
/// `AdapterKind::Anthropic` by bare model name and need no endpoint override.
pub const BUILTIN_MODELS: &[BuiltinModel] = &[
    // --- Floating tier shortcuts. `genai_name`/`label` re-point to the
    // newest release; the `[tiers]` defaults reference these by `id`. An
    // agent pinned to one of these auto-upgrades when it floats.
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
    // Endpoint matches the international (`.ai`) Moonshot deployment used
    // in saturn.docker.toml — not the China-region (`.cn`) endpoint which
    // requires a Chinese phone number. Alias name `kimi` matches the model
    // family; BYOK slot is `moonshot` to match the `MOONSHOT_API_KEY`
    // convention and the company-name pattern of every other provider.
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
    // --- Pinned concrete versions. Immutable + append-only: each carries its
    // own `genai_name` so an agent can pin a version that never drifts. Old
    // and new versions of the same family both live here (e.g. opus 4.7 + 4.8).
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
    // Coding-specialized model (released 2026-06-12). Pinnable only — the
    // `kimi` floating alias intentionally stays on k2.6 (a general model)
    // rather than floating onto this coder. Forces thinking on: the Moonshot
    // API rejects `thinking:{"type":"disabled"}` for it, so
    // `supports_thinking_disable` is false (see `stream_chat_options`).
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

    #[test]
    fn is_valid_model_value_accepts_pinned_concrete_versions() {
        // Regression: before the registry-driven validator, a bare concrete
        // Anthropic id (no `::`) failed here even though `resolve_model`
        // passed it through — so an agent could not pin a specific version.
        // Old and new versions of a family must both validate.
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
        // Pin-only: the coder is selectable by its concrete id, but the `kimi`
        // floating alias intentionally does NOT drift onto it (it's a
        // coding-specialized model, not a general normal-tier upgrade).
        let cfg = Config::default();
        assert_eq!(
            cfg.resolve_model("kimi-k2.7-code"),
            "openai::kimi-k2.7-code"
        );
        assert_eq!(cfg.resolve_model("kimi"), "openai::kimi-k2.6");
    }

    #[test]
    fn thinking_disable_support_is_per_model() {
        // kimi-k2.7-code forces thinking on (400s on `disabled`); every other
        // built-in supports the disable path. Unknown models default to true.
        assert!(!model_supports_thinking_disable("openai::kimi-k2.7-code"));
        assert!(model_supports_thinking_disable("openai::kimi-k2.6"));
        assert!(model_supports_thinking_disable("claude-opus-4-8"));
        assert!(model_supports_thinking_disable("openai::some-custom-model"));
    }

    #[test]
    fn pinned_opus_versions_resolve_without_drift() {
        // The old + new coexistence guarantee: each pinned version resolves to
        // its own concrete genai string, while the floating `opus` alias points
        // at the newest. An agent on `claude-opus-4-7` never floats to 4.8.
        let cfg = Config::default();
        assert_eq!(cfg.resolve_model("claude-opus-4-7"), "claude-opus-4-7");
        assert_eq!(cfg.resolve_model("claude-opus-4-8"), "claude-opus-4-8");
        assert_eq!(cfg.resolve_model("opus"), "claude-opus-4-8");
    }

    #[test]
    fn every_floating_alias_points_at_a_pinned_version() {
        // Invariant for the append-only catalog: a floating alias's target
        // must exist as a pinned version row, so the picker can always offer
        // the concrete version the alias currently resolves to.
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
