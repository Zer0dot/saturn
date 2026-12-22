//! BYOK auth resolution and genai client construction: which key backs a
//! dispatch, the `ServiceTargetResolver` that applies it, and the hardened
//! HTTP client wiring.

use super::ModelOverridesMap;
use crate::provider_keys::{ProviderKeys, ProviderName};
use genai::adapter::AdapterKind;
use genai::resolver::{AuthData, Endpoint, ServiceTargetResolver};
use genai::{Client, ServiceTarget};
use std::sync::{Arc, RwLock};

/// Normalize base URL for genai's `Url::join`, which is relative to the
/// base — must end in `/` or the last path segment is dropped. Idempotent.
pub fn normalize_base_url(url: &str) -> String {
    if url.ends_with('/') {
        url.to_string()
    } else {
        format!("{url}/")
    }
}

/// BYOK slot backing a dispatch: alias `byok_provider`, then the adapter;
/// `None` if env-routed or unmapped.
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

/// Provider whose wire dialect a dispatch speaks. Unlike auth resolution,
/// `api_key_env` must not nullify this: it moves the key, not the dialect.
pub fn resolve_dispatch_provider(
    overrides: &ModelOverridesMap,
    model_name: &str,
) -> Option<ProviderName> {
    let adapter = AdapterKind::from_model(model_name).ok()?;
    if let Some(p) = overrides.get(model_name).and_then(|o| o.byok_provider) {
        return Some(p);
    }
    ProviderName::from_adapter_kind(adapter)
}

/// Per-dispatch auth; `None` keeps genai's env-read auth. Precedence:
/// resolved_key > api_key_env > BYOK slot (`AuthData::None` when empty, never
/// an env fallback) > unmapped (`None`).
pub fn resolve_byok_auth(
    overrides: &ModelOverridesMap,
    provider_keys: &Arc<RwLock<ProviderKeys>>,
    model_name: &str,
    adapter_kind: AdapterKind,
) -> Option<AuthData> {
    if let Some(ovr) = overrides.get(model_name) {
        // Denied ownership must never spend the adapter's native BYOK key.
        if ovr.deny || ovr.retired {
            return Some(AuthData::None);
        }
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

/// Pre-LLM gate: `Some(p)` iff [`resolve_byok_auth`] lands on `p`'s empty slot.
pub fn resolve_missing_byok_provider(
    overrides: &ModelOverridesMap,
    provider_keys: &Arc<RwLock<ProviderKeys>>,
    model_name: &str,
    adapter_kind: AdapterKind,
) -> Option<ProviderName> {
    match resolve_byok_auth(overrides, provider_keys, model_name, adapter_kind)? {
        AuthData::None => resolve_required_byok_provider(overrides, model_name, adapter_kind),
        _ => None,
    }
}

/// Swaps in auth and any endpoint override at every genai dispatch.
pub fn build_service_target_resolver(
    overrides: Arc<RwLock<ModelOverridesMap>>,
    provider_keys: Arc<RwLock<ProviderKeys>>,
) -> ServiceTargetResolver {
    ServiceTargetResolver::from_resolver_fn(move |mut service_target: ServiceTarget| {
        let model_name = service_target.model.model_name.to_string();
        let overrides_guard = overrides.read().unwrap_or_else(|e| e.into_inner());
        // Independent of auth: a repointed built-in still uses its BYOK key.
        if let Some(ovr) = overrides_guard.get(&model_name) {
            if let Some(url) = &ovr.endpoint {
                service_target.endpoint = Endpoint::from_owned(url.clone());
            }
        }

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

/// genai client whose resolver drives auth for every dispatch.
pub fn build_client(
    overrides: Arc<RwLock<ModelOverridesMap>>,
    provider_keys: Arc<RwLock<ProviderKeys>>,
) -> Client {
    let resolver = build_service_target_resolver(overrides, provider_keys);
    // No redirects: a 3xx to a private host would bypass endpoint validation.
    // Connect timeout only; a read timeout would cut streams.
    let http = reqwest013::Client::builder()
        .redirect(reqwest013::redirect::Policy::none())
        .connect_timeout(std::time::Duration::from_secs(10))
        .build()
        .expect("reqwest client builds with static config");
    Client::builder()
        .with_reqwest(http)
        .with_service_target_resolver(resolver)
        .build()
        .expect("genai client uses the prebuilt HTTP client")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{ModelOverride, ModelOverridesMap};
    use ProviderName::{DeepSeek, Moonshot, OpenAI};

    fn one(model: &str, ovr: ModelOverride) -> ModelOverridesMap {
        ModelOverridesMap::from([(model.to_string(), ovr)])
    }

    fn routed(env: Option<&str>, byok: Option<ProviderName>) -> ModelOverride {
        ModelOverride {
            api_key_env: env.map(str::to_string),
            byok_provider: byok,
            ..Default::default()
        }
    }

    /// Wire shaping keys on the endpoint, not the key source: env routing
    /// never erases the provider, and `byok_provider` beats the adapter.
    #[test]
    fn dispatch_provider_is_byok_provider_then_adapter() {
        let kimi = "openai::kimi-k2.6";
        let ds = "deepseek::deepseek-v4-pro";
        for (model, ovr, want) in [
            (kimi, Some(routed(None, Some(Moonshot))), Some(Moonshot)),
            ("gpt-4o", None, Some(OpenAI)),
            (
                ds,
                Some(routed(Some("MY_DEEPSEEK_KEY"), Some(DeepSeek))),
                Some(DeepSeek),
            ),
            (
                kimi,
                Some(routed(Some("MOONSHOT_API_KEY"), Some(Moonshot))),
                Some(Moonshot),
            ),
            (
                ds,
                Some(routed(Some("MY_DEEPSEEK_KEY"), None)),
                Some(DeepSeek),
            ),
            ("ollama::llama3", None, None),
            (
                "openai::custom-model",
                Some(routed(Some("MY_KEY"), None)),
                Some(OpenAI),
            ),
        ] {
            let overrides = ovr.map(|o| one(model, o)).unwrap_or_default();
            let got = resolve_dispatch_provider(&overrides, model);
            assert_eq!(got, want, "{model} {:?}", overrides.get(model));
        }
        let env_only = one(ds, routed(Some("MY_DEEPSEEK_KEY"), None));
        assert_eq!(
            resolve_required_byok_provider(&env_only, ds, AdapterKind::DeepSeek),
            None,
            "auth routing still lets the env override win"
        );
    }

    #[test]
    fn a_backed_custom_model_still_gets_its_own_key() {
        let model = "openai_resp::gpt-5.5";
        let overrides = one(
            model,
            ModelOverride {
                resolved_key: Some("at-fresh".to_string()),
                ..Default::default()
            },
        );
        let keys = Arc::new(RwLock::new(ProviderKeys::empty()));
        let auth = resolve_byok_auth(&overrides, &keys, model, AdapterKind::OpenAIResp);
        assert!(matches!(auth, Some(AuthData::Key(k)) if k == "at-fresh"));
    }
}
