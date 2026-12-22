//! `GET /api/v1/models`: built-ins only (concrete ids; operator `[models.*]`
//! invisible), `dispatchable` flips with BYOK keys, a stable response shape
//! in `BUILTIN_MODELS` order, and `models.updated` on BYOK writes only.

use crate::common::*;
use axum::http::StatusCode;
use saturn::config::{Config, ModelConfig, BUILTIN_MODELS};
use saturn::events::SystemEvent;
use saturn::provider_keys::ProviderName;
use serde_json::{json, Value};

const GET_MODELS: &str = "/api/v1/models";
const PROVIDER_KEYS: &str = "/api/v1/provider-keys";

async fn models(api: &Api) -> Vec<Value> {
    let body = api.get(GET_MODELS).await.ok();
    body["models"].as_array().expect("`models` array").clone()
}

/// Finds an entry by `id`, so new pinned rows don't break tests.
fn entry<'a>(models: &'a [Value], id: &str) -> &'a Value {
    models
        .iter()
        .find(|m| m["id"] == id)
        .unwrap_or_else(|| panic!("no model entry with id `{id}`"))
}

/// An operator alias for `adapter::model_name` at `endpoint`.
fn alias(adapter: &str, model_name: &str, endpoint: &str, key_env: &str) -> ModelConfig {
    ModelConfig {
        adapter: adapter.into(),
        model_name: model_name.into(),
        endpoint: Some(endpoint.into()),
        api_key_env: Some(key_env.into()),
        byok_provider: None,
    }
}

#[tokio::test]
async fn future_discovered_family_has_picker_hint_without_exposing_operator_alias() {
    use wiremock::matchers::method;
    use wiremock::{Mock, MockServer, ResponseTemplate};
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [
                {"id":"claude-opus-11-3","display_name":"Future Opus"},
                {"id":"claude-opus-11-3-text","display_name":"Text Variant"},
            ], "has_more":false, "last_id":"claude-opus-11-3-text"
        })))
        .mount(&server)
        .await;
    let discovered = saturn::model_discovery::fetch_anthropic_models(&server.uri(), "fake-key")
        .await
        .unwrap();
    let mut cfg = test_config();
    let future = alias(
        "anthropic",
        "claude-opus-9-1",
        &server.uri(),
        "FAKE_LOCAL_KEY",
    );
    cfg.models.insert("future-opus".into(), future);
    let resolved = cfg.resolve_model("future-opus");
    assert_eq!(resolved, "anthropic::claude-opus-9-1");
    assert!(saturn::media_capabilities::supports_native(
        &resolved,
        "application/pdf"
    ));
    let (app, state) = test_app_with_config_and_state(cfg).await;
    *state.discovered_models.write().unwrap() = discovered;
    let keys = &state.provider_keys;
    keys.write()
        .unwrap()
        .set(ProviderName::Anthropic, "fake-key".into());
    let api = Api::login(&app, "future-opus-picker").await;
    let agent = json!({"title":"Configured future Opus","model":"future-opus"});
    api.post("/api/v1/agents", agent)
        .await
        .is(StatusCode::CREATED);

    let rows = models(&api).await;
    let future = entry(&rows, "claude-opus-11-3");
    assert_eq!(future["source"], "discovered");
    assert_eq!(future["dispatchable"], true);
    assert_eq!(future["supports_images"], true);
    assert_eq!(
        entry(&rows, "claude-opus-11-3-text")["supports_images"],
        false
    );
    assert!(!rows.iter().any(|m| m["id"] == "future-opus"));
}

#[tokio::test]
async fn configured_constellation_alias_uses_responses_wire_without_picker_alias() {
    let mut cfg = test_config();
    let sol = alias(
        "openai_resp",
        "gpt-6-sol",
        "http://127.0.0.1:1/",
        "FAKE_LOCAL_KEY",
    );
    cfg.models.insert("future-sol".into(), sol);
    let resolved = cfg.resolve_model("future-sol");
    assert_eq!(resolved, "openai_resp::gpt-6-sol");
    assert!(saturn::media_capabilities::supports_native(
        &resolved,
        "application/pdf"
    ));
    let (app, _state) = test_app_with_config_and_state(cfg).await;
    let api = Api::login(&app, "future-sol-picker").await;
    let agent = json!({"title":"Configured future Sol","model":"future-sol"});
    api.post("/api/v1/agents", agent)
        .await
        .is(StatusCode::CREATED);
    assert!(!models(&api).await.iter().any(|m| m["id"] == "future-sol"));
}

/// With no keys: one entry per `BUILTIN_MODELS` row in declaration order,
/// concrete ids only, none dispatchable, each with the full entry shape.
#[tokio::test]
async fn get_models_lists_the_builtin_catalog_without_keys() {
    let (api, _pool) = Api::authed().await;
    let models = models(&api).await;
    let ids: Vec<&str> = models.iter().map(|m| m["id"].as_str().unwrap()).collect();
    let builtin_ids: Vec<&str> = BUILTIN_MODELS.iter().map(|m| m.id).collect();
    assert_eq!(ids, builtin_ids);
    for gone in ["haiku", "sonnet", "opus", "kimi"] {
        assert!(!ids.contains(&gone), "removed alias `{gone}` is listed");
    }

    let known_providers: Vec<&str> = ProviderName::all().iter().map(|p| p.as_str()).collect();
    for m in &models {
        assert!(
            m.get("is_alias").is_none(),
            "is_alias left the wire contract"
        );
        for text in ["id", "genai_name", "label"] {
            let filled = m[text].as_str().is_some_and(|s| !s.is_empty());
            assert!(filled, "{text}: {m}");
        }
        assert_eq!(m["dispatchable"], false, "{m}");
        assert!(m["supports_images"].is_boolean(), "{m}");
        let provider = m["provider"].as_str().expect("provider must be string");
        assert!(known_providers.contains(&provider), "{provider}");
    }

    for (id, field, value) in [
        ("claude-haiku-4-5", "genai_name", "claude-haiku-4-5"),
        ("claude-haiku-4-5", "provider", "anthropic"),
        // Old and new opus both surface for explicit picks.
        ("claude-opus-4-7", "genai_name", "claude-opus-4-7"),
        ("claude-opus-4-8", "genai_name", "claude-opus-4-8"),
        ("kimi-k2.6", "genai_name", "openai::kimi-k2.6"),
        ("kimi-k2.6", "provider", "moonshot"),
        ("kimi-k3", "genai_name", "openai::kimi-k3"),
        ("kimi-k3", "provider", "moonshot"),
        ("kimi-k3", "tier_hint", "powerful"),
        ("kimi-k2.7-code", "genai_name", "openai::kimi-k2.7-code"),
        ("kimi-k2.7-code", "provider", "moonshot"),
        ("deepseek-flash", "genai_name", "deepseek::deepseek-flash"),
        ("deepseek-flash", "provider", "deepseek"),
        ("deepseek-flash", "group", "DeepSeek"),
        ("deepseek-flash", "source", "builtin"),
        ("deepseek-flash", "tier_hint", "cheap"),
        (
            "deepseek-v4-flash",
            "genai_name",
            "deepseek::deepseek-v4-flash",
        ),
        ("deepseek-v4-flash", "label", "DeepSeek V4 Flash"),
        ("deepseek-v4-flash", "tier_hint", "cheap"),
        ("deepseek-v4-pro", "genai_name", "deepseek::deepseek-v4-pro"),
        ("deepseek-v4-pro", "provider", "deepseek"),
        ("deepseek-v4-pro", "tier_hint", "powerful"),
    ] {
        assert_eq!(entry(&models, id)[field], value, "{id}.{field}");
    }
    for (id, images) in [
        ("deepseek-flash", true),
        ("deepseek-v4-flash", false),
        ("deepseek-v4-pro", false),
        ("claude-opus-4-8", true),
        ("kimi-k3", true),
        ("gemini-3.7-flash", true),
    ] {
        assert_eq!(entry(&models, id)["supports_images"], images, "{id}");
    }
}

/// A BYOK key makes exactly that provider's built-ins dispatchable.
#[tokio::test]
async fn get_models_marks_the_keyed_provider_dispatchable() {
    for (provider, key) in [
        ("anthropic", "sk-ant-test"),
        ("moonshot", "sk-moonshot-test"),
        ("deepseek", "sk-deepseek-test"),
    ] {
        let (api, _pool) = Api::authed().await;
        let body = json!({"provider": provider, "value": key});
        api.post(PROVIDER_KEYS, body)
            .await
            .is(StatusCode::NO_CONTENT);
        let models = models(&api).await;
        // Without this the provider-keyed loop passes on an empty set.
        assert!(
            models.iter().any(|m| m["provider"] == provider),
            "{provider}"
        );
        for m in &models {
            let expected = m["provider"] == provider;
            assert_eq!(m["dispatchable"], expected, "{provider} key: {}", m["id"]);
        }
    }
}

/// Operator `[models.X]` aliases stay reachable via CLI flag or a direct
/// `POST /agents`, but never in the dropdown.
#[tokio::test]
async fn get_models_ignores_operator_alias_in_saturn_toml() {
    let mut cfg = Config::default();
    let llama = alias(
        "openai",
        "llama-3.3-70b",
        "https://api.together.xyz/v1/",
        "TOGETHER_API_KEY",
    );
    cfg.models.insert("togetherllama".to_string(), llama);
    let (app, _pool) = test_app_with_config(cfg).await;
    let models = models(&Api::login(&app, "scope-test-user").await).await;
    assert_eq!(models.len(), BUILTIN_MODELS.len(), "no operator aliases");
    let ids: Vec<&str> = models.iter().map(|m| m["id"].as_str().unwrap()).collect();
    assert!(!ids.contains(&"togetherllama"), "leaked: {ids:?}");
}

#[tokio::test]
async fn get_models_requires_session() {
    let (app, _pool) = test_app().await;
    let reply = Api::anon(&app).get(GET_MODELS).await;
    reply.is(StatusCode::UNAUTHORIZED);
}

/// The providers of the `ModelsUpdated` events queued on `rx`.
fn models_updated(rx: &mut tokio::sync::broadcast::Receiver<SystemEvent>) -> Vec<String> {
    drain(rx)
        .into_iter()
        .filter_map(|event| match event {
            SystemEvent::ModelsUpdated { provider } => Some(provider),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn provider_key_writes_emit_models_updated() {
    let (app, _pool, events) = test_app_with_events().await;
    let mut rx = events.subscribe();
    let api = Api::login(&app, "sse-models-updated").await;
    for provider in ["anthropic", "moonshot"] {
        let body = json!({"provider": provider, "value": "sk-test"});
        api.post(PROVIDER_KEYS, body)
            .await
            .is(StatusCode::NO_CONTENT);
        let updated = models_updated(&mut rx);
        assert!(!updated.is_empty(), "POST {provider} key: no ModelsUpdated");
        assert!(updated.iter().all(|p| p == provider), "{updated:?}");
    }

    api.delete(&format!("{PROVIDER_KEYS}/moonshot"))
        .await
        .is(StatusCode::NO_CONTENT);
    let updated = models_updated(&mut rx);
    assert!(!updated.is_empty(), "DELETE must emit ModelsUpdated");
    assert!(updated.iter().all(|p| p == "moonshot"), "{updated:?}");
}

/// Tier settings do not change the model list.
#[tokio::test]
async fn models_updated_does_not_fire_on_tier_settings_write() {
    let (app, _pool, events) = test_app_with_events().await;
    let mut rx = events.subscribe();
    let api = Api::login(&app, "sse-no-models-on-tier-write").await;
    let tiers = json!({"normal": "claude-haiku-4-5"});
    api.post("/api/v1/settings/tier-models", tiers)
        .await
        .is(StatusCode::NO_CONTENT);
    assert_eq!(models_updated(&mut rx), Vec::<String>::new());
}

/// `resolve_model` returns each entry's `genai_name`: the inline match must
/// not drift from the const.
#[test]
fn builtin_models_and_resolve_model_share_one_table() {
    let cfg = Config::default();
    for entry in BUILTIN_MODELS {
        let resolved = cfg.resolve_model(entry.id);
        assert_eq!(resolved, entry.genai_name, "resolve_model({})", entry.id);
    }
}

/// kimi-k3's `BUILTIN_MODELS` entry materializes into the `ModelConfig`
/// that `merged_models` serves the resolver.
#[test]
fn builtin_models_kimi_entry_drives_builtin_modelconfig() {
    let merged = Config::default().merged_models();
    let kimi_mc = merged.get("kimi-k3").expect("kimi-k3 in merged_models");
    let kimi_builtin = BUILTIN_MODELS
        .iter()
        .find(|m| m.id == "kimi-k3")
        .expect("kimi-k3 in BUILTIN_MODELS");
    assert_eq!(kimi_mc.adapter, "openai");
    assert_eq!(kimi_mc.model_name, "kimi-k3");
    assert_eq!(kimi_mc.endpoint.as_deref(), kimi_builtin.endpoint);
    assert_eq!(kimi_mc.byok_provider, Some(kimi_builtin.provider));
    assert_eq!(kimi_builtin.provider, ProviderName::Moonshot);
    assert_eq!(
        format!("{}::{}", kimi_mc.adapter, kimi_mc.model_name),
        kimi_builtin.genai_name
    );
}
