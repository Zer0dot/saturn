//! BYOK auth resolution and genai client construction: which key backs a
//! dispatch, the `ServiceTargetResolver` that applies it, and the hardened
//! HTTP client wiring.

use super::ModelOverridesMap;
use crate::provider_keys::{ProviderKeys, ProviderName};
use genai::adapter::AdapterKind;
use genai::resolver::{AuthData, Endpoint, ServiceTargetResolver};
use genai::{Client, ServiceTarget};
use std::sync::{Arc, RwLock};

/// Normalize a provider base URL for genai's `Url::join`, which appends
/// `chat/completions` (etc.) *relative* to the base — so the base MUST end in a
/// trailing slash or `Url::join` drops the last path segment. Idempotent.
pub fn normalize_base_url(url: &str) -> String {
    if url.ends_with('/') {
        url.to_string()
    } else {
        format!("{url}/")
    }
}

/// Resolve which BYOK provider slot (if any) backs a given dispatch. Pure
/// function over the captured overrides — does NOT read `ProviderKeys`. Used
/// by both `resolve_byok_auth` (auth path) and `check_provider_key_required`
/// (pre-LLM gate) so they agree on which slot a given model dispatches
/// against.
///
/// Resolution order:
/// 1. Alias-level `byok_provider` (e.g. built-in `kimi` alias → Moonshot slot).
/// 2. Adapter-derived BYOK mapping (`AdapterKind::Anthropic` → Anthropic slot).
///
/// Returns `None` when the dispatch does NOT route through a BYOK slot:
/// custom-env-routed (`api_key_env` set), unmapped adapter (Ollama,
/// Together, Vertex, etc.), or any combination thereof.
pub fn resolve_required_byok_provider(
    overrides: &ModelOverridesMap,
    model_name: &str,
    adapter_kind: AdapterKind,
) -> Option<ProviderName> {
    if let Some(ovr) = overrides.get(model_name) {
        if ovr.api_key_env.is_some() {
            return None;
        }
        if let Some(p) = ovr.byok_provider {
            return Some(p);
        }
    }
    ProviderName::from_adapter_kind(adapter_kind)
}

/// Resolve which provider a model dispatch routes through, for
/// provider-specific request shaping (e.g. Moonshot's `thinking: disabled`
/// dialect when reasoning effort is `off`). Same resolution as the auth
/// path — keyed off `resolve_required_byok_provider` so the dialect decision
/// can't drift from where the request is actually sent. `None` for
/// custom-env-routed models and unmapped adapters: those get no
/// provider-specific shaping (a future per-model `thinking_dialect` field is
/// the explicit opt-in for that case).
pub fn resolve_dispatch_provider(
    overrides: &ModelOverridesMap,
    model_name: &str,
) -> Option<ProviderName> {
    let adapter = AdapterKind::from_model(model_name).ok()?;
    resolve_required_byok_provider(overrides, model_name, adapter)
}

/// Auth resolution for a single dispatch — extracted from the resolver
/// closure so it can be unit-tested without constructing a `ServiceTarget`.
/// Pure function over the captured state.
///
/// Returns `Some(auth)` when the resolver should OVERRIDE genai's
/// `default_auth(adapter)`. Returns `None` when the resolver should leave
/// `service_target.auth` alone so genai's per-adapter default takes effect
/// (env reads for adapters Saturn doesn't BYOK-route — Vertex / Together /
/// Fireworks / Bigmodel / Aliyun / Nebius / Mimo / Zai).
///
/// Resolution order:
/// 0. **Custom-provider key** — a DB-backed custom model carries its own
///    decrypted key (`resolved_key`); returns `Some(AuthData::Key(key))`.
/// 1. **Custom-model env name** wins if `[models.X.api_key_env]` is set —
///    returns `Some(AuthData::FromEnv(env_name))` regardless of adapter.
/// 2. **Alias-level `byok_provider`** — e.g. built-in `kimi` alias routes
///    to the Kimi BYOK slot even though its adapter is OpenAI.
/// 3. **Adapter-derived BYOK** — if the adapter maps to a `ProviderName`,
///    look up the captured value. Returns `Some(AuthData::Key(captured))`
///    or `Some(AuthData::None)` if the slot is empty (BYOK-only intent:
///    a built-in adapter without a captured key must NOT fall back to
///    env; the pre-LLM gate halts the agent with an actionable message).
/// 4. **Unmapped adapter, no override** — returns `None` so genai's
///    `default_auth()` env read keeps working for operators who use
///    non-BYOK adapters via env vars.
///
/// Critical contracts:
/// - A `[models.X]` entry with both `endpoint=None` AND `api_key_env=None`
///   AND `byok_provider=None` MUST fall through to BYOK on a mapped adapter.
/// - An UNMAPPED adapter without a custom override MUST NOT have its auth
///   clobbered.
pub fn resolve_byok_auth(
    overrides: &ModelOverridesMap,
    provider_keys: &Arc<RwLock<ProviderKeys>>,
    model_name: &str,
    adapter_kind: AdapterKind,
) -> Option<AuthData> {
    if let Some(ovr) = overrides.get(model_name) {
        // DB-backed custom-provider model: use its own decrypted key.
        if let Some(key) = &ovr.resolved_key {
            return Some(AuthData::from_single(key.clone()));
        }
        if let Some(env_name) = &ovr.api_key_env {
            return Some(AuthData::from_env(env_name.clone()));
        }
    }
    let provider = resolve_required_byok_provider(overrides, model_name, adapter_kind)?;
    let key = {
        let guard = provider_keys.read().expect("provider_keys RwLock poisoned");
        guard.get(provider).map(str::to_string)
    };
    Some(match key {
        Some(k) => AuthData::from_single(k),
        None => AuthData::None,
    })
}

/// Build a `ServiceTargetResolver` that swaps in auth (and optional endpoint
/// overrides for custom models) at every genai dispatch. Resolver closure
/// is thin — auth resolution delegates to `resolve_byok_auth`.
pub fn build_service_target_resolver(
    overrides: Arc<RwLock<ModelOverridesMap>>,
    provider_keys: Arc<RwLock<ProviderKeys>>,
) -> ServiceTargetResolver {
    ServiceTargetResolver::from_resolver_fn(move |mut service_target: ServiceTarget| {
        let model_name = service_target.model.model_name.to_string();

        // Read the live override map once for both endpoint + auth. The
        // closure is synchronous (no `.await`), so holding the read guard
        // across its body is fine; the map is rewritten only on a
        // custom-provider registry mutation.
        let overrides_guard = overrides.read().unwrap_or_else(|e| e.into_inner());

        // Apply custom-endpoint override independently of auth — operator
        // may point a built-in adapter at a compatible alternate endpoint
        // and still want BYOK to supply the key for it.
        if let Some(ovr) = overrides_guard.get(&model_name) {
            if let Some(url) = &ovr.endpoint {
                service_target.endpoint = Endpoint::from_owned(url.clone());
            }
        }

        // Only override auth when the helper returns Some — leaving the
        // service_target's existing auth alone for unmapped adapters lets
        // genai's `default_auth()` env-read keep working (Vertex/Together/
        // Fireworks/etc.). For built-in adapters and custom env-name
        // entries the helper returns Some and overrides as expected.
        if let Some(auth) = resolve_byok_auth(
            &overrides_guard,
            &provider_keys,
            &model_name,
            service_target.model.adapter_kind,
        ) {
            service_target.auth = auth;
        }

        Ok(service_target)
    })
}

/// Build a configured `Client` with service target resolver. Always wires
/// the resolver — even without custom `[models.X]` entries, the BYOK store
/// drives auth for every built-in adapter dispatch.
pub fn build_client(
    overrides: Arc<RwLock<ModelOverridesMap>>,
    provider_keys: Arc<RwLock<ProviderKeys>>,
) -> Client {
    let resolver = build_service_target_resolver(overrides, provider_keys);
    // Custom-provider base URLs are user-supplied, so inject a hardened HTTP
    // client for LLM dispatch (genai's default follows redirects with no
    // validation). `redirect::none()` stops a 3xx from a save-time-validated
    // public host to a private one from bypassing the SSRF check; a connect
    // timeout stops a black-holed internal target from hanging a worker. No
    // total/read timeout — streaming completions are legitimately long-running.
    let http = reqwest013::Client::builder()
        .redirect(reqwest013::redirect::Policy::none())
        .connect_timeout(std::time::Duration::from_secs(10))
        .build()
        .expect("reqwest client builds with static config");
    Client::builder()
        .with_reqwest(http)
        .with_service_target_resolver(resolver)
        .build()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{ModelOverride, ModelOverridesMap};

    #[test]
    fn dispatch_provider_honors_alias_byok_override() {
        let mut overrides = ModelOverridesMap::default();
        overrides.insert(
            "openai::kimi-k2.6".to_string(),
            ModelOverride {
                byok_provider: Some(ProviderName::Moonshot),
                ..Default::default()
            },
        );
        assert_eq!(
            resolve_dispatch_provider(&overrides, "openai::kimi-k2.6"),
            Some(ProviderName::Moonshot),
            "kimi-style alias must resolve to its byok_provider, not the OpenAI adapter"
        );
    }

    #[test]
    fn dispatch_provider_falls_back_to_adapter_mapping() {
        let overrides = ModelOverridesMap::default();
        assert_eq!(
            resolve_dispatch_provider(&overrides, "gpt-4o"),
            Some(ProviderName::OpenAI)
        );
    }

    #[test]
    fn dispatch_provider_none_for_env_routed_models() {
        let mut overrides = ModelOverridesMap::default();
        overrides.insert(
            "openai::custom-model".to_string(),
            ModelOverride {
                api_key_env: Some("MY_KEY".to_string()),
                ..Default::default()
            },
        );
        assert_eq!(
            resolve_dispatch_provider(&overrides, "openai::custom-model"),
            None,
            "custom-env-routed models get no provider-specific request shaping"
        );
    }
}
