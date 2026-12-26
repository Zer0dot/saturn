//! BYOK auth resolution and genai client construction: which key backs a
//! dispatch and whose reasoning it may carry, the `ServiceTargetResolver` that
//! applies it, and the hardened HTTP client wiring.

use super::ModelOverridesMap;
use crate::provider_keys::{ProviderKeys, ProviderName};
use genai::adapter::AdapterKind;
use genai::resolver::{AuthData, Endpoint, ServiceTargetResolver};
use genai::{Client, ServiceTarget};
use hmac::{Hmac, Mac};
use std::future::Future;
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

/// Endpoint override and auth of a dispatch. They are independent: a
/// repointed built-in still uses its BYOK key.
fn route(
    overrides: &ModelOverridesMap,
    provider_keys: &Arc<RwLock<ProviderKeys>>,
    model_name: &str,
    adapter: AdapterKind,
) -> (Option<String>, Option<AuthData>) {
    let endpoint = overrides.get(model_name).and_then(|o| o.endpoint.clone());
    let auth = resolve_byok_auth(overrides, provider_keys, model_name, adapter);
    (endpoint, auth)
}

/// Where one provider request goes and as whom, read at one moment.
#[derive(Clone)]
pub(crate) struct Destination {
    pub provider: Option<ProviderName>,
    adapter: Option<AdapterKind>,
    /// `None` is the adapter's own endpoint.
    pub endpoint: Option<String>,
    auth: Option<AuthData>,
    /// ChatGPT account of a Codex destination.
    account: Option<String>,
    /// Names who can read the private reasoning issued here; `None` when that
    /// is unknown, which matches no issuer.
    pub binding: Option<String>,
}

tokio::task_local! {
    /// The destination of the genai call in progress.
    static SENDING: Destination;
}

/// `model_name`'s destination; `install_key` keys its binding.
pub(crate) fn resolve_destination(
    overrides: &ModelOverridesMap,
    provider_keys: &Arc<RwLock<ProviderKeys>>,
    install_key: &str,
    model_name: &str,
) -> Destination {
    let adapter = AdapterKind::from_model(model_name).ok();
    let (endpoint, auth) = adapter
        .map(|adapter| route(overrides, provider_keys, model_name, adapter))
        .unwrap_or_default();
    let mut destination = Destination {
        provider: resolve_dispatch_provider(overrides, model_name),
        adapter,
        endpoint,
        auth,
        account: overrides
            .get(model_name)
            .and_then(|entry| entry.account_id.clone()),
        binding: None,
    };
    destination.binding = destination.binding_id(install_key);
    destination
}

impl Destination {
    /// Runs one genai call against exactly this endpoint and auth.
    pub async fn send<F: Future>(&self, call: F) -> F::Output {
        SENDING.scope(self.clone(), call).await
    }

    /// Whether this is the Codex backend of a ChatGPT sign-in.
    pub fn is_codex(&self) -> bool {
        let endpoint = self.endpoint.as_deref();
        endpoint.is_some_and(crate::codex_oauth::is_endpoint)
    }

    /// The ChatGPT account that owns the token sent to Codex, if known.
    pub fn codex_account(&self) -> Option<&str> {
        self.account.as_deref().filter(|_| self.is_codex())
    }

    pub fn codex_token(&self) -> Option<String> {
        let auth = self.auth.as_ref().filter(|_| self.is_codex())?;
        auth.single_key_value().ok()
    }

    /// Keyed digest of the endpoint and, where private state belongs to an
    /// account, of that account.
    fn binding_id(&self, install_key: &str) -> Option<String> {
        let endpoint = match (&self.endpoint, self.adapter?) {
            (Some(endpoint), _) => endpoint,
            (None, adapter) => default_endpoint(adapter),
        };
        let url = reqwest::Url::parse(endpoint).ok();
        let host = url.as_ref().and_then(|url| url.host_str());
        let account = if self.account.is_some() || crate::codex_oauth::is_endpoint(endpoint) {
            self.account.clone()?
        } else if host.is_some_and(scopes_state_to_key) {
            self.auth.as_ref()?.single_key_value().ok()?
        } else {
            String::new()
        };
        let issuer = url.as_ref().map_or(endpoint, reqwest::Url::as_str);
        let mut mac = Hmac::<sha2::Sha256>::new_from_slice(install_key.as_bytes())
            .expect("HMAC accepts any key length");
        for field in ["destination", issuer.trim_end_matches('/'), &account] {
            mac.update(field.as_bytes());
            mac.update(&[0]);
        }
        Some(hex::encode(&mac.finalize().into_bytes()[..16]))
    }
}

/// genai's endpoint for `adapter`; the adapter's name where the URL is not
/// needed.
fn default_endpoint(adapter: AdapterKind) -> &'static str {
    match adapter {
        AdapterKind::OpenAI | AdapterKind::OpenAIResp => "https://api.openai.com/v1/",
        AdapterKind::Anthropic => "https://api.anthropic.com/v1/",
        AdapterKind::Gemini | AdapterKind::GeminiIx => {
            "https://generativelanguage.googleapis.com/v1beta/"
        }
        other => other.as_lower_str(),
    }
}

/// Hosts that may refuse private state issued under another API key.
fn scopes_state_to_key(host: &str) -> bool {
    host == "api.openai.com"
        || host.ends_with(".api.openai.com")
        || host == "generativelanguage.googleapis.com"
}

/// Swaps in auth and any endpoint override at every genai dispatch: those of
/// the [`Destination::send`] in progress, else the live ones.
pub fn build_service_target_resolver(
    overrides: Arc<RwLock<ModelOverridesMap>>,
    provider_keys: Arc<RwLock<ProviderKeys>>,
) -> ServiceTargetResolver {
    ServiceTargetResolver::from_resolver_fn(move |mut service_target: ServiceTarget| {
        let (endpoint, auth) = SENDING
            .try_with(|sending| (sending.endpoint.clone(), sending.auth.clone()))
            .unwrap_or_else(|_| {
                let overrides = overrides.read().unwrap_or_else(|e| e.into_inner());
                let model = &service_target.model;
                let adapter = model.adapter_kind;
                route(&overrides, &provider_keys, &model.model_name, adapter)
            });
        if let Some(url) = endpoint {
            service_target.endpoint = Endpoint::from_owned(url);
        }
        if let Some(auth) = auth {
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
    use ProviderName::{Anthropic, DeepSeek, Gemini, Moonshot, OpenAI};

    type Keys = Arc<RwLock<ProviderKeys>>;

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

    fn keyed(provider: ProviderName, key: &str) -> Keys {
        let mut keys = ProviderKeys::empty();
        keys.set(provider, key.into());
        Arc::new(RwLock::new(keys))
    }

    fn at(endpoint: &str) -> ModelOverride {
        ModelOverride {
            endpoint: Some(endpoint.into()),
            ..Default::default()
        }
    }

    fn codex(token: &str, account: Option<&str>) -> ModelOverride {
        ModelOverride {
            resolved_key: Some(token.into()),
            account_id: account.map(str::to_string),
            ..at(crate::codex_oauth::BASE_URL)
        }
    }

    fn gateway(token: &str, endpoint: &str) -> ModelOverride {
        ModelOverride {
            resolved_key: Some(token.into()),
            ..at(endpoint)
        }
    }

    #[test]
    fn a_binding_follows_the_endpoint_and_only_accounts_that_own_the_state() {
        let bind = |model: &str, ovr: ModelOverride, keys: &Keys| {
            resolve_destination(&one(model, ovr), keys, "install", model).binding
        };
        let none = Arc::new(RwLock::new(ProviderKeys::empty()));
        let native = ModelOverride::default;
        let regional = || at("https://eu.api.openai.com/v1/");
        let (chat, responses) = ("openai::gpt-4o", "openai_resp::gpt-5.6");
        let (claude, gemini) = ("claude-opus-4-8", "gemini-3.1-pro-preview");
        let interactions = "gemini_ix::gemini-4-flash";

        let key_a = keyed(OpenAI, "sk-secret-a");
        let openai = bind(responses, native(), &key_a);
        let same = [
            bind(chat, native(), &key_a),
            bind(responses, at("https://API.openai.com:443/v1"), &key_a),
            bind(
                responses,
                gateway("sk-secret-a", "https://api.openai.com/v1/"),
                &none,
            ),
        ];
        assert_eq!(same, [(); 3].map(|()| openai.clone()));
        let slot = || routed(None, Some(Gemini));
        assert_eq!(
            bind(interactions, slot(), &keyed(Gemini, "a")),
            bind(gemini, native(), &keyed(Gemini, "a"))
        );

        let account = bind(responses, codex("at-1", Some("acct-1")), &key_a);
        let refreshed = bind(responses, codex("at-2", Some("acct-1")), &key_a);
        assert_eq!(account, refreshed, "a token refresh keeps the account");

        for (model, provider) in [
            (claude, Anthropic),
            ("deepseek::deepseek-reasoner", DeepSeek),
        ] {
            let [old, new] = ["old", "new"].map(|key| bind(model, native(), &keyed(provider, key)));
            assert_eq!(old, new, "{model}");
        }
        let kimi = |key| {
            let endpoint = at("https://api.moonshot.ai/v1/");
            let byok_provider = Some(Moonshot);
            let ovr = ModelOverride {
                byok_provider,
                ..endpoint
            };
            bind("openai::kimi-k2.6", ovr, &keyed(Moonshot, key))
        };
        assert_eq!(kimi("old"), kimi("new"));
        let one_host =
            ["old", "new"].map(|key| bind(chat, gateway(key, "https://a.test/v1"), &none));
        assert_eq!(one_host[0], one_host[1]);

        let distinct = [
            openai,
            bind(responses, native(), &keyed(OpenAI, "sk-secret-b")),
            bind(responses, regional(), &key_a),
            bind(responses, regional(), &keyed(OpenAI, "sk-secret-b")),
            account,
            bind(responses, codex("at-1", Some("acct-2")), &key_a),
            bind(claude, native(), &keyed(Anthropic, "k")),
            bind(
                claude,
                at("https://claude.test/v1/"),
                &keyed(Anthropic, "k"),
            ),
            bind(gemini, native(), &keyed(Gemini, "a")),
            bind(gemini, native(), &keyed(Gemini, "b")),
            kimi("old"),
            one_host[0].clone(),
            bind(chat, gateway("old", "http://a.test/v1"), &none),
            bind(chat, gateway("old", "https://a.test/v2"), &none),
            resolve_destination(&Default::default(), &key_a, "other install", responses).binding,
        ];
        let ids: std::collections::HashSet<_> = distinct.iter().flatten().collect();
        assert_eq!(ids.len(), distinct.len(), "{distinct:?}");

        let unknown = [
            bind(responses, codex("at-1", None), &key_a),
            bind(responses, native(), &none),
            bind(gemini, native(), &none),
            bind(interactions, slot(), &none),
        ];
        assert_eq!(unknown, [(); 4].map(|()| None));
    }

    #[tokio::test]
    async fn default_endpoints_are_genais_own() {
        let client = Client::new().unwrap();
        for model in [
            "openai::gpt-4o",
            "openai_resp::gpt-5.6",
            "claude-opus-4-8",
            "gemini-3.1-pro-preview",
            "gemini_ix::gemini-4-flash",
        ] {
            let target = client.resolve_service_target(model).await.unwrap();
            let expected = default_endpoint(target.model.adapter_kind);
            assert_eq!(target.endpoint.base_url(), expected, "{model}");
        }
    }

    #[tokio::test]
    async fn a_call_goes_to_the_destination_it_was_built_for() {
        let model = "openai_resp::gpt-5.6";
        let overrides = Arc::new(RwLock::new(one(model, codex("at-1", Some("acct-1")))));
        let keys = keyed(OpenAI, "sk-own");
        let resolver = build_service_target_resolver(overrides.clone(), keys.clone());
        let client = Client::builder()
            .with_service_target_resolver(resolver)
            .build()
            .unwrap();
        let built = resolve_destination(&overrides.read().unwrap(), &keys, "install", model);
        overrides.write().unwrap().clear();

        let target = || async {
            let target = client.resolve_service_target(model).await.unwrap();
            let key = target.auth.single_key_value().unwrap();
            (target.endpoint.base_url().to_string(), key)
        };
        let codex = (crate::codex_oauth::BASE_URL.to_string(), "at-1".into());
        assert_eq!(built.send(target()).await, codex);
        let own = ("https://api.openai.com/v1/".to_string(), "sk-own".into());
        assert_eq!(target().await, own);
    }
}
