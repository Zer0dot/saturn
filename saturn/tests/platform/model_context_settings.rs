//! Per-model context-override settings surface.
//!
//! Locks the contract: overrides are keyed by the resolved genai model
//! (bare-id POSTs land on the same entry as namespaced POSTs); POST replaces the
//! whole override and validates model/fields; DELETE is the only removal
//! path (404 when nothing stored); every write emits
//! `settings.model_context_updated` and swaps the live map.

use axum::http::{Method, StatusCode};
use saturn::db::{self, MODEL_CONTEXT_KEY};
use saturn::events::SystemEvent;
use serde_json::{json, Value};

use crate::common::{drain, test_app, test_app_with_events, Api};

const MODEL_CONTEXT: &str = "/api/v1/settings/model-context";

async fn overrides(api: &Api) -> Value {
    api.get(MODEL_CONTEXT).await.ok()["overrides"].clone()
}

async fn delete(api: &Api, key: &str) -> StatusCode {
    api.delete(&format!("{MODEL_CONTEXT}/{key}")).await.status
}

#[tokio::test]
async fn get_model_context_empty_returns_no_overrides_and_globals() {
    let (api, _pool) = Api::authed().await;
    let body = api.get(MODEL_CONTEXT).await.ok();
    assert_eq!(body["overrides"], json!({}));
    // Global [context] compile defaults ride along for UI placeholders.
    assert_eq!(body["global"]["max_tokens"], 200_000);
    assert_eq!(body["global"]["compact_threshold"], 136_000);
    assert_eq!(body["global"]["compact_tail_tokens"], 30_000);
}

/// "kimi-k2.6" and "openai::kimi-k2.6" share one entry, and a POST replaces
/// the whole override.
#[tokio::test]
async fn bare_and_namespaced_posts_share_one_replaced_override_entry() {
    let (api, _pool) = Api::authed().await;
    api.post(
        MODEL_CONTEXT,
        json!({"model": "kimi-k2.6", "max_tokens": 131072}),
    )
    .await
    .is(StatusCode::NO_CONTENT);
    let stored = overrides(&api).await;
    assert_eq!(stored["openai::kimi-k2.6"]["max_tokens"], 131072);
    assert!(stored.get("kimi-k2.6").is_none());

    let body = json!({"model": "openai::kimi-k2.6", "compact_threshold": 90000});
    api.post(MODEL_CONTEXT, body).await;
    let stored = overrides(&api).await;
    let stored = stored.as_object().unwrap();
    assert_eq!(
        stored.len(),
        1,
        "bare and namespaced must collapse to one key"
    );
    assert_eq!(
        stored["openai::kimi-k2.6"],
        json!({"compact_threshold": 90000}),
        "max_tokens from the first POST is gone"
    );
}

/// Every rejected POST names its error code (`None`: rejected at parse with
/// any 4xx) and none of them writes anything.
#[tokio::test]
async fn post_rejects_invalid_overrides_without_writing() {
    let (api, _pool) = Api::authed().await;
    let opus = |extra: Value| {
        let mut body = json!({"model": "claude-opus-4-8"});
        body.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        body
    };
    let mut cases = vec![
        (
            json!({"model": "kimi", "max_tokens": 131072}),
            Some("unknown_model"),
            "removed floating alias",
        ),
        (
            json!({"model": "totally-fake-model", "max_tokens": 100000}),
            Some("unknown_model"),
            "unknown model",
        ),
        (opus(json!({})), Some("empty_override"), "all fields absent"),
        (
            opus(json!({"max_tokens": 128000, "compact_threshold": 128000})),
            Some("contradictory_override"),
            "threshold == max",
        ),
        (
            opus(json!({"max_tokens": 128000, "compact_threshold": 130000})),
            Some("contradictory_override"),
            "threshold > max",
        ),
        (
            json!({"model": "claude-sonnet-4-6", "compact_threshold": 250_000}),
            Some("contradictory_override"),
            "threshold-only body resolves against the global max",
        ),
        (
            opus(json!({"max_tokens": 0})),
            Some("invalid_max_tokens"),
            "zero max",
        ),
        (
            opus(json!({"max_tokens": 4})),
            Some("invalid_max_tokens"),
            "max below floor",
        ),
        (
            opus(json!({"compact_threshold": 0})),
            Some("invalid_compact_threshold"),
            "zero threshold",
        ),
        (
            opus(json!({"compact_threshold": 999})),
            Some("invalid_compact_threshold"),
            "threshold below floor",
        ),
        (
            json!({"model": "claude-haiku-4-5", "max_output_tokens": 100_000}),
            Some("invalid_max_output_tokens"),
            "output above the model cap",
        ),
        (
            opus(json!({"max_tokens": 200_000, "compact_threshold": 136_000,
                "max_output_tokens": 64_001})),
            Some("contradictory_override"),
            "output must fit the window above the threshold",
        ),
        (
            opus(json!({"max_tokens": 10_000, "compact_threshold": 9_500,
                "max_output_tokens": 1_025})),
            Some("contradictory_override"),
            "thin headroom admits only the floor",
        ),
    ];
    for bad in [0, 91, 100, 300] {
        let body = opus(json!({"retain_percent": bad}));
        cases.push((body, Some("invalid_retain_percent"), "retain_percent range"));
    }
    for bad in [json!(0), json!(5_000_000_000u64), json!(600_000)] {
        let body = opus(json!({"max_output_tokens": bad}));
        cases.push((
            body,
            Some("invalid_max_output_tokens"),
            "max_output_tokens range",
        ));
    }
    for field in ["retain_percent", "max_tokens", "compact_threshold"] {
        for bad in [json!(-5), json!(20.5), json!(2000.5)] {
            let body = opus(json!({ field: bad }));
            cases.push((body, None, "negative or fractional"));
        }
    }

    for (body, code, why) in cases {
        let reply = api.post(MODEL_CONTEXT, body.clone()).await;
        match code {
            Some(code) => {
                assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{why}: {body}");
                assert_eq!(reply.body["code"], code, "{why}: {body}");
            }
            None => assert!(
                reply.status.is_client_error(),
                "{why}: {body} must be rejected, got {}",
                reply.status
            ),
        }
    }
    assert_eq!(overrides(&api).await, json!({}), "no partial write");
}

#[tokio::test]
async fn post_accepts_boundary_values() {
    let (api, _pool) = Api::authed().await;
    for (body, why) in [
        (
            json!({"model": "claude-opus-4-8", "retain_percent": 1}),
            "retain floor",
        ),
        (
            json!({"model": "claude-opus-4-8", "retain_percent": 90}),
            "retain ceiling",
        ),
        (
            json!({"model": "claude-sonnet-4-6", "compact_threshold": 150_000}),
            "threshold-only below the global max",
        ),
        (
            json!({"model": "claude-opus-4-8", "max_tokens": 10_000,
                "compact_threshold": 9_500, "max_output_tokens": 1_024}),
            "thin headroom still admits the floor",
        ),
    ] {
        let status = api.post(MODEL_CONTEXT, body).await.status;
        assert_eq!(status, StatusCode::NO_CONTENT, "{why}");
    }
}

/// DELETE resolves bare ids, raw namespaced keys and percent-encoded keys
/// containing `/` (OpenRouter/Fireworks names) to the stored entry.
#[tokio::test]
async fn delete_resolves_every_key_spelling_and_404s_when_nothing_stored() {
    let (api, _pool) = Api::authed().await;
    let unset = format!("{MODEL_CONTEXT}/claude-opus-4-8");
    api.delete(&unset)
        .await
        .code(StatusCode::NOT_FOUND, "no_override");
    for (posted, path) in [
        (
            json!({"model": "openai::kimi-k2.6", "retain_percent": 25}),
            "kimi-k2.6",
        ),
        (
            json!({"model": "openai::kimi-k2.6", "retain_percent": 25}),
            "openai::kimi-k2.6",
        ),
        (
            json!({"model": "openai::moonshotai/kimi-k2", "max_tokens": 131072}),
            "openai%3A%3Amoonshotai%2Fkimi-k2",
        ),
    ] {
        api.post(MODEL_CONTEXT, posted)
            .await
            .is(StatusCode::NO_CONTENT);
        assert_eq!(delete(&api, path).await, StatusCode::NO_CONTENT, "{path}");
        assert_eq!(overrides(&api).await, json!({}), "{path}");
    }
    api.delete(&unset)
        .await
        .code(StatusCode::NOT_FOUND, "no_override");
}

/// Read-modify-write of the single blob is serialized by the write lock;
/// without it one concurrent write silently erases the other's entry.
#[tokio::test]
async fn concurrent_posts_for_different_models_all_persist() {
    let (api, _pool) = Api::authed().await;
    let mut handles = Vec::new();
    for i in 0..8 {
        let api = api.clone();
        handles.push(tokio::spawn(async move {
            let body =
                json!({"model": format!("openai::race-model-{i}"), "max_tokens": 100000 + i});
            api.post(MODEL_CONTEXT, body)
                .await
                .is(StatusCode::NO_CONTENT);
        }));
    }
    for h in handles {
        h.await.unwrap();
    }
    let stored = overrides(&api).await;
    assert_eq!(
        stored.as_object().unwrap().len(),
        8,
        "every concurrent write must survive"
    );
}

/// A corrupt blob degrades to empty for reads, but a write rebuilding from
/// that empty base would permanently discard every stored override.
#[tokio::test]
async fn corrupt_blob_reads_empty_and_writes_fail_without_discarding_it() {
    let (api, pool) = Api::authed().await;
    db::set_setting(&pool, MODEL_CONTEXT_KEY, "{not json")
        .await
        .unwrap();
    let loaded = db::get_model_context_overrides(&pool).await.unwrap();
    assert!(
        loaded.is_empty(),
        "corrupt blob must degrade to empty, not error"
    );

    let body = json!({"model": "claude-opus-4-8", "max_tokens": 100000});
    api.post(MODEL_CONTEXT, body)
        .await
        .is(StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        delete(&api, "claude-opus-4-8").await,
        StatusCode::INTERNAL_SERVER_ERROR
    );
    let stored = db::get_setting(&pool, MODEL_CONTEXT_KEY).await.unwrap();
    assert_eq!(stored.as_deref(), Some("{not json"), "blob left untouched");
}

#[tokio::test]
async fn post_and_delete_emit_model_context_updated_events() {
    let (app, _pool, events_tx) = test_app_with_events().await;
    let mut rx = events_tx.subscribe();
    let api = Api::login(&app, "sse-model-context").await;
    let updates = |rx: &mut tokio::sync::broadcast::Receiver<SystemEvent>| {
        let mut updates = Vec::new();
        for event in drain(rx) {
            if let SystemEvent::SettingsModelContextUpdated {
                model,
                override_config,
                set_by_user_id,
            } = event
            {
                updates.push((model, override_config, set_by_user_id));
            }
        }
        updates
    };

    let body = json!({"model": "claude-sonnet-4-6", "max_tokens": 250000, "retain_percent": 15});
    api.post(MODEL_CONTEXT, body).await;
    let posted = updates(&mut rx);
    assert!(
        !posted.is_empty(),
        "expected SettingsModelContextUpdated after POST"
    );
    for (model, override_config, set_by_user_id) in posted {
        assert_eq!(
            model, "claude-sonnet-4-6",
            "event carries the canonical key"
        );
        let ovr = override_config.expect("POST event must carry the override");
        assert_eq!(ovr.max_tokens, Some(250_000));
        assert_eq!(ovr.retain_percent, Some(15));
        assert!(!set_by_user_id.is_empty());
    }

    delete(&api, "claude-sonnet-4-6").await;
    let deleted = updates(&mut rx);
    assert!(
        !deleted.is_empty(),
        "expected SettingsModelContextUpdated after DELETE"
    );
    for (model, override_config, _) in deleted {
        assert_eq!(model, "claude-sonnet-4-6");
        assert!(
            override_config.is_none(),
            "DELETE event must carry override: null"
        );
    }
}

#[tokio::test]
async fn model_context_endpoints_require_session() {
    let (app, _pool) = test_app().await;
    let anon = Api::anon(&app);
    let delete_uri = format!("{MODEL_CONTEXT}/opus");
    for (method, uri) in [
        (Method::GET, MODEL_CONTEXT),
        (Method::POST, MODEL_CONTEXT),
        (Method::DELETE, delete_uri.as_str()),
    ] {
        let status = anon.call(method.clone(), uri, Some(json!({}))).await.status;
        assert_eq!(
            status,
            StatusCode::UNAUTHORIZED,
            "{method} {uri} must require session"
        );
    }
}

/// A fresh load (process-restart path) sees the persisted map.
#[tokio::test]
async fn overrides_persist_and_reload_from_settings_table() {
    let (api, pool) = Api::authed().await;
    let body = json!({"model": "claude-opus-4-8", "compact_threshold": 120000});
    api.post(MODEL_CONTEXT, body).await;
    let reloaded = db::get_model_context_overrides(&pool).await.unwrap();
    assert_eq!(reloaded["claude-opus-4-8"].compact_threshold, Some(120_000));
}

#[tokio::test]
async fn max_output_tokens_round_trips() {
    let (api, _pool) = Api::authed().await;
    let body = json!({"model": "claude-opus-4-8", "max_output_tokens": 32000});
    api.post(MODEL_CONTEXT, body)
        .await
        .is(StatusCode::NO_CONTENT);
    let body = api.get(MODEL_CONTEXT).await.ok();
    assert_eq!(
        body["overrides"]["claude-opus-4-8"],
        json!({"max_output_tokens": 32000})
    );
    assert_eq!(
        body["discovered"]["claude-opus-4-8"]["max_output_tokens"], 64_000,
        "the blank default is what a turn sends, not the raw 128K cap"
    );
}
