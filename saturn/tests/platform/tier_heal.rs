//! Tier self-heal — provider-key and custom-provider mutations re-point any
//! tier stuck on an un-dispatchable model, so tier defaults always dispatch.

use axum::http::{Method, StatusCode};
use saturn::events::SystemEvent;
use tower::ServiceExt;

const PROVIDER_KEYS: &str = "/api/v1/provider-keys";
const TIER_MODELS: &str = "/api/v1/settings/tier-models";
const CUSTOM_PROVIDERS: &str = "/api/v1/custom-providers";

async fn post_json(
    app: axum::Router,
    uri: &str,
    cookie: &str,
    body: serde_json::Value,
) -> axum::response::Response {
    app.oneshot(crate::common::json_req(Method::POST, uri, cookie, &body))
        .await
        .unwrap()
}

async fn delete_uri(app: axum::Router, uri: &str, cookie: &str) -> axum::response::Response {
    app.oneshot(crate::common::req(Method::DELETE, uri, cookie))
        .await
        .unwrap()
}

async fn set_key(app: &axum::Router, cookie: &str, provider: &str) {
    let resp = post_json(
        app.clone(),
        PROVIDER_KEYS,
        cookie,
        serde_json::json!({"provider": provider, "value": format!("sk-{provider}")}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
}

async fn tiers(app: &axum::Router, cookie: &str) -> (String, String, String) {
    let resp = app
        .clone()
        .oneshot(crate::common::get_req(TIER_MODELS, cookie))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = crate::common::body_json(resp).await;
    (
        body["cheap"].as_str().unwrap().to_string(),
        body["normal"].as_str().unwrap().to_string(),
        body["powerful"].as_str().unwrap().to_string(),
    )
}

/// Create a custom provider (IP-literal https URL: SSRF-safe, no DNS).
async fn create_custom_provider(app: &axum::Router, cookie: &str, name: &str) -> String {
    let resp = post_json(
        app.clone(),
        CUSTOM_PROVIDERS,
        cookie,
        serde_json::json!({
            "display_name": name,
            "base_url": "https://1.1.1.1/v1/",
            "api_key": "sk-custom",
        }),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::CREATED);
    crate::common::body_json(resp).await["id"]
        .as_str()
        .unwrap()
        .to_string()
}

async fn add_custom_model(
    app: &axum::Router,
    cookie: &str,
    provider_id: &str,
    model_id: &str,
    tier_hint: Option<&str>,
) -> String {
    let resp = post_json(
        app.clone(),
        &format!("{CUSTOM_PROVIDERS}/{provider_id}/models"),
        cookie,
        serde_json::json!({
            "model_id": model_id,
            "display_label": model_id,
            "tier_hint": tier_hint,
        }),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::CREATED);
    crate::common::body_json(resp).await["id"]
        .as_str()
        .unwrap()
        .to_string()
}

#[tokio::test]
async fn first_anthropic_key_heals_the_keyless_normal_tier() {
    let (app, _pool, cookie) = crate::common::test_app_authed().await;
    set_key(&app, &cookie, "anthropic").await;
    // Compile default normal=kimi-k2.6 has no Moonshot key → healed to sonnet;
    // cheap/powerful already dispatch on the new key and stay put.
    assert_eq!(
        tiers(&app, &cookie).await,
        (
            "claude-haiku-4-5".into(),
            "claude-sonnet-4-6".into(),
            "claude-opus-4-8".into()
        )
    );
}

#[tokio::test]
async fn first_moonshot_key_heals_all_tiers_to_kimi() {
    let (app, _pool, cookie) = crate::common::test_app_authed().await;
    set_key(&app, &cookie, "moonshot").await;
    // cheap has no Moonshot hint match → falls back to the first kimi row;
    // powerful heals to the powerful-hinted kimi-k3.
    assert_eq!(
        tiers(&app, &cookie).await,
        ("kimi-k2.6".into(), "kimi-k2.6".into(), "kimi-k3".into())
    );
}

#[tokio::test]
async fn first_deepseek_key_heals_all_tiers_to_deepseek() {
    let (app, _pool, cookie) = crate::common::test_app_authed().await;
    set_key(&app, &cookie, "deepseek").await;
    // normal has no DeepSeek hint match → falls back to the first row;
    // powerful heals to the powerful-hinted pro.
    assert_eq!(
        tiers(&app, &cookie).await,
        (
            "deepseek-flash".into(),
            "deepseek-flash".into(),
            "deepseek-v4-pro".into()
        )
    );
}

#[tokio::test]
async fn custom_provider_model_heals_all_tiers() {
    let (app, _pool, cookie) = crate::common::test_app_authed().await;
    let id = create_custom_provider(&app, &cookie, "OpenCode Zen").await;
    // Keyed provider with zero models offers no candidates — tiers untouched.
    assert_eq!(
        tiers(&app, &cookie).await,
        (
            "claude-haiku-4-5".into(),
            "kimi-k2.6".into(),
            "claude-opus-4-8".into()
        )
    );
    add_custom_model(&app, &cookie, &id, "glm-5", None).await;
    assert_eq!(
        tiers(&app, &cookie).await,
        (
            "openai::glm-5".into(),
            "openai::glm-5".into(),
            "openai::glm-5".into()
        )
    );
}

#[tokio::test]
async fn dispatchable_tiers_survive_a_second_key() {
    let (app, _pool, cookie) = crate::common::test_app_authed().await;
    set_key(&app, &cookie, "moonshot").await;
    set_key(&app, &cookie, "anthropic").await;
    // All three dispatch on the Moonshot key — the new key must not stomp.
    assert_eq!(
        tiers(&app, &cookie).await,
        ("kimi-k2.6".into(), "kimi-k2.6".into(), "kimi-k3".into())
    );
}

#[tokio::test]
async fn deleting_a_key_heals_to_the_remaining_provider() {
    let (app, _pool, cookie) = crate::common::test_app_authed().await;
    set_key(&app, &cookie, "anthropic").await;
    set_key(&app, &cookie, "moonshot").await;
    let resp = delete_uri(app.clone(), &format!("{PROVIDER_KEYS}/anthropic"), &cookie).await;
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    assert_eq!(
        tiers(&app, &cookie).await,
        ("kimi-k2.6".into(), "kimi-k2.6".into(), "kimi-k3".into())
    );
}

#[tokio::test]
async fn deleting_last_key_leaves_tiers_alone() {
    let (app, _pool, cookie) = crate::common::test_app_authed().await;
    set_key(&app, &cookie, "anthropic").await;
    let resp = delete_uri(app.clone(), &format!("{PROVIDER_KEYS}/anthropic"), &cookie).await;
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    // No candidates left — nothing to heal to; tiers keep the healed values.
    assert_eq!(
        tiers(&app, &cookie).await,
        (
            "claude-haiku-4-5".into(),
            "claude-sonnet-4-6".into(),
            "claude-opus-4-8".into()
        )
    );
}

#[tokio::test]
async fn builtin_collision_custom_model_is_not_a_candidate() {
    let (app, _pool, cookie) = crate::common::test_app_authed().await;
    let id = create_custom_provider(&app, &cookie, "Kimi Mirror").await;
    // genai_name openai::kimi-k2.6 collides with the built-in, which keeps the
    // override slot — the row would spend the Moonshot BYOK key and never
    // reach this provider, so registering it is refused outright.
    let resp = post_json(
        app.clone(),
        &format!("{CUSTOM_PROVIDERS}/{id}/models"),
        &cookie,
        serde_json::json!({ "model_id": "kimi-k2.6", "display_label": "kimi-k2.6" }),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::CONFLICT);

    assert_eq!(
        tiers(&app, &cookie).await,
        (
            "claude-haiku-4-5".into(),
            "kimi-k2.6".into(),
            "claude-opus-4-8".into()
        )
    );
}

#[tokio::test]
async fn wire_protocol_change_heals_renamed_genai_ids() {
    let (app, _pool, cookie) = crate::common::test_app_authed().await;
    let id = create_custom_provider(&app, &cookie, "OpenCode Zen").await;
    add_custom_model(&app, &cookie, &id, "glm-5", None).await;
    // wire_protocol prefixes genai ids — the edit renames openai::glm-5 to
    // anthropic::glm-5, stranding the healed tiers on the old name.
    let resp = app
        .clone()
        .oneshot(crate::common::json_req(
            Method::PUT,
            &format!("{CUSTOM_PROVIDERS}/{id}"),
            &cookie,
            &serde_json::json!({
                "display_name": "OpenCode Zen",
                "base_url": "https://1.1.1.1/v1/",
                "wire_protocol": "anthropic",
            }),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    assert_eq!(
        tiers(&app, &cookie).await,
        (
            "anthropic::glm-5".into(),
            "anthropic::glm-5".into(),
            "anthropic::glm-5".into()
        )
    );
}

#[tokio::test]
async fn removing_custom_model_heals_back_to_builtin() {
    let (app, _pool, cookie) = crate::common::test_app_authed().await;
    let pid = create_custom_provider(&app, &cookie, "OpenCode Zen").await;
    let mid = add_custom_model(&app, &cookie, &pid, "glm-5", None).await;
    set_key(&app, &cookie, "anthropic").await; // dispatchable tiers → no stomp
    assert_eq!(tiers(&app, &cookie).await.0, "openai::glm-5");
    let resp = delete_uri(
        app.clone(),
        &format!("/api/v1/custom-models/{mid}"),
        &cookie,
    )
    .await;
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    assert_eq!(
        tiers(&app, &cookie).await,
        (
            "claude-haiku-4-5".into(),
            "claude-sonnet-4-6".into(),
            "claude-opus-4-8".into()
        )
    );
}

#[tokio::test]
async fn deleting_custom_provider_heals_back_to_builtin() {
    let (app, _pool, cookie) = crate::common::test_app_authed().await;
    let pid = create_custom_provider(&app, &cookie, "OpenCode Zen").await;
    add_custom_model(&app, &cookie, &pid, "glm-5", None).await;
    set_key(&app, &cookie, "anthropic").await;
    let resp = delete_uri(app.clone(), &format!("{CUSTOM_PROVIDERS}/{pid}"), &cookie).await;
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    assert_eq!(
        tiers(&app, &cookie).await,
        (
            "claude-haiku-4-5".into(),
            "claude-sonnet-4-6".into(),
            "claude-opus-4-8".into()
        )
    );
}

#[tokio::test]
async fn custom_tier_hints_are_respected() {
    let (app, _pool, cookie) = crate::common::test_app_authed().await;
    set_key(&app, &cookie, "moonshot").await; // kimi tiers keep adds no-op
    let pid = create_custom_provider(&app, &cookie, "OpenCode Zen").await;
    add_custom_model(&app, &cookie, &pid, "glm-lite", Some("cheap")).await;
    add_custom_model(&app, &cookie, &pid, "glm-big", Some("powerful")).await;
    let resp = delete_uri(app.clone(), &format!("{PROVIDER_KEYS}/moonshot"), &cookie).await;
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    // Hint matches win per tier; hint-less normal falls back to the first
    // candidate (creation order) — exercises the discovery-row plumbing.
    assert_eq!(
        tiers(&app, &cookie).await,
        (
            "openai::glm-lite".into(),
            "openai::glm-lite".into(),
            "openai::glm-big".into()
        )
    );
}

#[tokio::test]
async fn fallback_pick_is_first_created_among_hintless_candidates() {
    let (app, _pool, cookie) = crate::common::test_app_authed().await;
    set_key(&app, &cookie, "moonshot").await; // kimi tiers keep adds no-op
    let pid = create_custom_provider(&app, &cookie, "OpenCode Zen").await;
    add_custom_model(&app, &cookie, &pid, "glm-first", None).await;
    add_custom_model(&app, &cookie, &pid, "glm-second", None).await;
    let resp = delete_uri(app.clone(), &format!("{PROVIDER_KEYS}/moonshot"), &cookie).await;
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    // Same-second hint-less candidates: the rowid tiebreak keeps discovery in
    // insertion order, so every tier heals to the first-created model.
    assert_eq!(
        tiers(&app, &cookie).await,
        (
            "openai::glm-first".into(),
            "openai::glm-first".into(),
            "openai::glm-first".into()
        )
    );
}

#[tokio::test]
async fn explicit_dispatchable_choice_survives_key_mutation() {
    let (app, _pool, cookie) = crate::common::test_app_authed().await;
    set_key(&app, &cookie, "anthropic").await;
    let resp = post_json(
        app.clone(),
        TIER_MODELS,
        &cookie,
        serde_json::json!({"normal": "claude-haiku-4-5"}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    set_key(&app, &cookie, "moonshot").await;
    assert_eq!(
        tiers(&app, &cookie).await,
        (
            "claude-haiku-4-5".into(),
            "claude-haiku-4-5".into(),
            "claude-opus-4-8".into()
        )
    );
}

#[tokio::test]
async fn explicit_broken_choice_is_healed_on_next_key_mutation() {
    let (app, _pool, cookie) = crate::common::test_app_authed().await;
    set_key(&app, &cookie, "moonshot").await;
    // Valid model id, but no Anthropic key — POST accepts it (syntax-only check).
    let resp = post_json(
        app.clone(),
        TIER_MODELS,
        &cookie,
        serde_json::json!({"normal": "claude-sonnet-4-6"}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    assert_eq!(tiers(&app, &cookie).await.1, "claude-sonnet-4-6");
    set_key(&app, &cookie, "moonshot").await; // any key mutation re-runs heal
    assert_eq!(
        tiers(&app, &cookie).await,
        ("kimi-k2.6".into(), "kimi-k2.6".into(), "kimi-k3".into())
    );
}

#[tokio::test]
async fn heal_emits_per_tier_sse_events() {
    let (app, _pool, events_tx) = crate::common::test_app_with_events().await;
    let mut rx = events_tx.subscribe();
    let cookie = crate::common::make_test_cookie(&app, "heal-sse-tester")
        .await
        .unwrap();
    let me = app
        .clone()
        .oneshot(crate::common::get_req("/api/v1/me", &cookie))
        .await
        .unwrap();
    let acting_user_id = crate::common::body_json(me).await["id"]
        .as_str()
        .unwrap()
        .to_string();
    set_key(&app, &cookie, "moonshot").await;

    let mut healed_tiers = Vec::new();
    while let Ok(event) = rx.try_recv() {
        if let SystemEvent::SettingsTierModelsUpdated {
            tier,
            model,
            set_by_user_id,
            ..
        } = event
        {
            let expected = if tier == "powerful" {
                "kimi-k3"
            } else {
                "kimi-k2.6"
            };
            assert_eq!(model.as_deref(), Some(expected));
            // Heal is a system action even when a user's mutation triggered
            // it; the client keys its notice toast on this attribution.
            assert_eq!(set_by_user_id, "system");
            assert_ne!(set_by_user_id, acting_user_id);
            healed_tiers.push(tier);
        }
    }
    // normal=kimi-k2.6 became dispatchable with the key itself — only the two
    // tiers still pointing at keyless Anthropic models get healed.
    healed_tiers.sort();
    assert_eq!(healed_tiers, vec!["cheap", "powerful"]);
}

#[tokio::test]
async fn heal_moving_default_tier_effort_emits_legacy_effort_event() {
    let (app, _pool, events_tx) = crate::common::test_app_with_events().await;
    let cookie = crate::common::make_test_cookie(&app, "heal-legacy-effort")
        .await
        .unwrap();
    let legacy = || async {
        let res = app
            .clone()
            .oneshot(crate::common::get_req(
                "/api/v1/settings/reasoning-effort",
                &cookie,
            ))
            .await
            .unwrap();
        crate::common::body_json(res).await["value"]
            .as_str()
            .unwrap()
            .to_string()
    };
    set_key(&app, &cookie, "anthropic").await;
    set_key(&app, &cookie, "moonshot").await;
    // Default tier normal on opus at xhigh (kimi-k2.6 does not offer xhigh).
    let resp = post_json(
        app.clone(),
        TIER_MODELS,
        &cookie,
        serde_json::json!({"normal": "claude-opus-4-8", "efforts": {"normal": "xhigh"}}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    let before = legacy().await;
    assert_eq!(before, "xhigh");
    let mut rx = events_tx.subscribe();
    // Deleting the Anthropic key heals normal to kimi-k2.6; xhigh is not in
    // its level set, so the stored effort normalizes and the alias moves.
    let resp = delete_uri(app.clone(), &format!("{PROVIDER_KEYS}/anthropic"), &cookie).await;
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    let after = legacy().await;
    assert_ne!(before, after, "scenario must move the legacy alias");
    let mut legacy_events = Vec::new();
    while let Ok(event) = rx.try_recv() {
        if let SystemEvent::SettingsReasoningEffortUpdated {
            value,
            set_by_user_id,
        } = event
        {
            assert_eq!(set_by_user_id, "system");
            legacy_events.push(value);
        }
    }
    assert_eq!(legacy_events, vec![after]);
}

#[tokio::test]
async fn retired_tier_requires_explicit_reselection_even_with_an_anthropic_key() {
    use genai::{adapter::AdapterKind, resolver::AuthData};
    use saturn::{config, db, executor};
    let (app, state) = crate::common::test_app_with_config_and_state(Default::default()).await;
    let cookie = crate::common::make_test_cookie(&app, "operator")
        .await
        .unwrap();
    let retired = "anthropic::claude-haiku-4-5";
    let byok = "claude-haiku-4-5";
    db::set_setting(&state.pool, db::TIER_KEY_NORMAL, retired)
        .await
        .unwrap();
    state.models_overrides.write().unwrap().insert(
        retired.into(),
        config::ModelOverride {
            retired: true,
            deny: true,
            ..Default::default()
        },
    );
    set_key(&app, &cookie, "anthropic").await;
    assert_eq!(tiers(&app, &cookie).await.1, retired);
    {
        let overrides = state.models_overrides.read().unwrap();
        let keys = &state.provider_keys;
        assert!(matches!(
            executor::check_provider_key_required(retired, keys, &overrides),
            Some(executor::ExecutorError::RetiredProvider)
        ));
        assert!(matches!(
            config::resolve_byok_auth(&overrides, keys, retired, AdapterKind::Anthropic),
            Some(AuthData::None)
        ));
        assert!(matches!(
            config::resolve_byok_auth(&overrides, keys, byok, AdapterKind::Anthropic),
            Some(AuthData::Key(_))
        ));
    }
    for model in [retired, byok] {
        let response = post_json(
            app.clone(),
            TIER_MODELS,
            &cookie,
            serde_json::json!({"normal":model}),
        )
        .await;
        if model == retired {
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        } else {
            assert!(response.status().is_success());
        }
    }
    assert_eq!(tiers(&app, &cookie).await.1, byok);
}
