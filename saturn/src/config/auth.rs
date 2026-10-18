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

/// Resolves the BYOK provider slot (if any) backing a dispatch; pure over
/// `overrides`, shared with `check_provider_key_required` so both agree.
/// Order: alias `byok_provider` then adapter mapping; `None` if env-routed or unmapped.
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

/// Resolves which provider a dispatch routes through, for provider-specific
/// wire shaping (reasoning echo, Moonshot's `thinking: disabled`). Unlike
/// auth resolution, `api_key_env` must NOT nullify this: it changes where
/// the key comes from, not the endpoint's dialect.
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

/// Pure, testable per-dispatch auth resolution. `Some` overrides genai's default auth;
/// `None` keeps env-read auth intact. Precedence: resolved_key > api_key_env > alias
/// byok_provider > adapter BYOK slot (`Some(None)` if unset, never env-fallback) >
/// unmapped (`None`). Mapped must fall through to BYOK; unmapped must not be clobbered.
pub fn resolve_byok_auth(
    overrides: &ModelOverridesMap,
    provider_keys: &Arc<RwLock<ProviderKeys>>,
    model_name: &str,
    adapter_kind: AdapterKind,
) -> Option<AuthData> {
    if let Some(ovr) = overrides.get(model_name) {
        // Withheld: fail loudly rather than fall through to the BYOK slot,
        // which would spend the user's own key for a subscription model.
        if ovr.deny {
            return Some(AuthData::None);
        }
        // DB-backed custom-provider model: uses its own decrypted key.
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

/// The BYOK provider a dispatch would route to *with no key present* — i.e.
/// the pre-LLM gate's missing-key condition. `Some(p)` iff dispatch-time
/// [`resolve_byok_auth`] lands on provider `p`'s empty slot (`AuthData::None`);
/// `None` when resolution is keyed (resolved_key/api_key_env/present slot) or
/// unmapped. Shares the same precedence so the gate can't drift from routing.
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

/// Build a `ServiceTargetResolver` that swaps in auth (and optional custom
/// endpoint overrides) at every genai dispatch; delegates to `resolve_byok_auth`.
pub fn build_service_target_resolver(
    overrides: Arc<RwLock<ModelOverridesMap>>,
    provider_keys: Arc<RwLock<ProviderKeys>>,
) -> ServiceTargetResolver {
    ServiceTargetResolver::from_resolver_fn(move |mut service_target: ServiceTarget| {
        let model_name = service_target.model.model_name.to_string();

        // Read override map once for endpoint+auth; holding the guard is
        // safe since the closure is synchronous (no `.await`).
        let overrides_guard = overrides.read().unwrap_or_else(|e| e.into_inner());

        // Endpoint override is independent of auth — operator can repoint
        // a built-in adapter while still using BYOK for the key.
        if let Some(ovr) = overrides_guard.get(&model_name) {
            if let Some(url) = &ovr.endpoint {
                service_target.endpoint = Endpoint::from_owned(url.clone());
            }
        }

        // Override auth only if the helper returns Some; None leaves
        // genai's default_auth() env-read intact for unmapped adapters.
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

/// Build a configured `Client`. Always wires the resolver — BYOK store
/// drives auth for every built-in adapter dispatch, even with no `[models.X]`.
pub fn build_client(
    overrides: Arc<RwLock<ModelOverridesMap>>,
    provider_keys: Arc<RwLock<ProviderKeys>>,
) -> Client {
    let resolver = build_service_target_resolver(overrides, provider_keys);
    // User-supplied endpoints get a hardened client: `redirect::none()` blocks
    // the validated-host-then-3xx-to-private-host SSRF bypass; connect timeout
    // stops a black-holed target hanging a worker. No read timeout (streaming).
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

    #[test]
    fn dispatch_provider_honors_builtin_byok_override() {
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
            "kimi-style entry must resolve to its byok_provider, not the OpenAI adapter"
        );
    }

    /// A live custom model resolves to its own endpoint key, not a BYOK slot.
    #[test]
    fn a_backed_custom_model_still_gets_its_own_key() {
        let mut overrides = ModelOverridesMap::default();
        overrides.insert(
            "openai_resp::gpt-5.5".to_string(),
            ModelOverride {
                resolved_key: Some("at-fresh".to_string()),
                ..Default::default()
            },
        );
        let keys = Arc::new(RwLock::new(ProviderKeys::empty()));

        let auth = resolve_byok_auth(
            &overrides,
            &keys,
            "openai_resp::gpt-5.5",
            AdapterKind::OpenAIResp,
        );

        assert!(matches!(auth, Some(AuthData::Key(k)) if k == "at-fresh"));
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
    fn dispatch_provider_survives_api_key_env_routing() {
        // Wire shaping (reasoning echo, thinking dialects) keys on the
        // endpoint, not the key source — env-routed auth must not erase it.
        let mut overrides = ModelOverridesMap::default();
        overrides.insert(
            "deepseek::deepseek-v4-pro".to_string(),
            ModelOverride {
                api_key_env: Some("MY_DEEPSEEK_KEY".to_string()),
                byok_provider: Some(ProviderName::DeepSeek),
                ..Default::default()
            },
        );
        assert_eq!(
            resolve_dispatch_provider(&overrides, "deepseek::deepseek-v4-pro"),
            Some(ProviderName::DeepSeek)
        );
        // byok_provider wins over the adapter even when api_key_env is set —
        // pins precedence where the adapter alone would say OpenAI. (Config
        // validation forbids both keys together; the map can still hold both.)
        let mut kimi = ModelOverridesMap::default();
        kimi.insert(
            "openai::kimi-k2.6".to_string(),
            ModelOverride {
                api_key_env: Some("MOONSHOT_API_KEY".to_string()),
                byok_provider: Some(ProviderName::Moonshot),
                ..Default::default()
            },
        );
        assert_eq!(
            resolve_dispatch_provider(&kimi, "openai::kimi-k2.6"),
            Some(ProviderName::Moonshot)
        );
        // Even with no byok_provider on the override, the adapter decides.
        let mut bare = ModelOverridesMap::default();
        bare.insert(
            "deepseek::deepseek-v4-pro".to_string(),
            ModelOverride {
                api_key_env: Some("MY_DEEPSEEK_KEY".to_string()),
                ..Default::default()
            },
        );
        assert_eq!(
            resolve_dispatch_provider(&bare, "deepseek::deepseek-v4-pro"),
            Some(ProviderName::DeepSeek)
        );
        // Unmapped adapters resolve to no provider at all.
        assert_eq!(
            resolve_dispatch_provider(&ModelOverridesMap::default(), "ollama::llama3"),
            None
        );
        // Auth routing is unaffected: env override still wins there.
        assert_eq!(
            resolve_required_byok_provider(
                &bare,
                "deepseek::deepseek-v4-pro",
                AdapterKind::DeepSeek
            ),
            None
        );
    }

    #[test]
    fn dispatch_provider_uses_adapter_for_env_routed_models() {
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
            Some(ProviderName::OpenAI),
            "env-routed models keep adapter wire shaping (neutral for OpenAI)"
        );
    }
}
