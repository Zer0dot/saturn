//! Per-model context-override settings surface.
//!
//! Locks the contract: overrides are keyed by the resolved genai model
//! (bare-id POSTs land on the same entry as namespaced POSTs); POST replaces the
//! whole override and validates model/fields; DELETE is the only removal
//! path (404 when nothing stored); every write emits
//! `settings.model_context_updated` and swaps the live map.

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use saturn::events::SystemEvent;
use tower::ServiceExt;

const MODEL_CONTEXT: &str = "/api/v1/settings/model-context";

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

async fn get_uri(app: axum::Router, uri: &str, cookie: &str) -> axum::response::Response {
    app.oneshot(crate::common::get_req(uri, cookie))
        .await
        .unwrap()
}

async fn delete_uri(app: axum::Router, uri: &str, cookie: &str) -> axum::response::Response {
    app.oneshot(crate::common::req(Method::DELETE, uri, cookie))
        .await
        .unwrap()
}

#[tokio::test]
async fn get_model_context_empty_returns_no_overrides_and_globals() {
    let (app, _pool, cookie) = crate::common::test_app_authed().await;
    let resp = get_uri(app, MODEL_CONTEXT, &cookie).await;
    assert_eq!(resp.status(), StatusCode::OK);
    let body = crate::common::body_json(resp).await;
    assert_eq!(body["overrides"], serde_json::json!({}));
    // Global [context] compile defaults ride along for UI placeholders.
    assert_eq!(body["global"]["max_tokens"], 200_000);
    assert_eq!(body["global"]["compact_threshold"], 136_000);
    assert_eq!(body["global"]["compact_tail_tokens"], 30_000);
}

#[tokio::test]
async fn post_bare_id_stores_override_under_resolved_namespaced_key() {
    // "kimi-k2.6" and "openai::kimi-k2.6" must share one entry.
    let (app, _pool, cookie) = crate::common::test_app_authed().await;
    let resp = post_json(
        app.clone(),
        MODEL_CONTEXT,
        &cookie,
        serde_json::json!({"model": "kimi-k2.6", "max_tokens": 131072}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);

    let body = crate::common::body_json(get_uri(app, MODEL_CONTEXT, &cookie).await).await;
    assert_eq!(body["overrides"]["openai::kimi-k2.6"]["max_tokens"], 131072);
    assert!(body["overrides"].get("kimi-k2.6").is_none());
}

#[tokio::test]
async fn bare_and_namespaced_posts_share_one_override_entry() {
    let (app, _pool, cookie) = crate::common::test_app_authed().await;
    let _ = post_json(
        app.clone(),
        MODEL_CONTEXT,
        &cookie,
        serde_json::json!({"model": "kimi-k2.6", "max_tokens": 300000}),
    )
    .await;
    let _ = post_json(
        app.clone(),
        MODEL_CONTEXT,
        &cookie,
        serde_json::json!({"model": "openai::kimi-k2.6", "compact_threshold": 90000}),
    )
    .await;

    let body = crate::common::body_json(get_uri(app, MODEL_CONTEXT, &cookie).await).await;
    let overrides = body["overrides"].as_object().unwrap();
    assert_eq!(
        overrides.len(),
        1,
        "bare and namespaced must collapse to one key"
    );
    // POST replaces the whole override — max_tokens from the first POST is gone.
    assert_eq!(
        overrides["openai::kimi-k2.6"],
        serde_json::json!({"compact_threshold": 90000})
    );
}

#[tokio::test]
async fn post_rejects_removed_floating_alias() {
    // The alias system is gone — `kimi` must 400 like any unknown model.
    let (app, _pool, cookie) = crate::common::test_app_authed().await;
    let resp = post_json(
        app.clone(),
        MODEL_CONTEXT,
        &cookie,
        serde_json::json!({"model": "kimi", "max_tokens": 131072}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let body = crate::common::body_json(resp).await;
    assert_eq!(body["code"], "unknown_model");
}

#[tokio::test]
async fn delete_via_bare_id_removes_override_posted_as_namespaced() {
    let (app, _pool, cookie) = crate::common::test_app_authed().await;
    let _ = post_json(
        app.clone(),
        MODEL_CONTEXT,
        &cookie,
        serde_json::json!({"model": "openai::kimi-k2.6", "retain_percent": 25}),
    )
    .await;

    let resp = delete_uri(
        app.clone(),
        &format!("{}/kimi-k2.6", MODEL_CONTEXT),
        &cookie,
    )
    .await;
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);

    let body = crate::common::body_json(get_uri(app, MODEL_CONTEXT, &cookie).await).await;
    assert_eq!(body["overrides"], serde_json::json!({}));
}

#[tokio::test]
async fn post_rejects_unknown_model() {
    let (app, _pool, cookie) = crate::common::test_app_authed().await;
    let resp = post_json(
        app.clone(),
        MODEL_CONTEXT,
        &cookie,
        serde_json::json!({"model": "totally-fake-model", "max_tokens": 100000}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let body = crate::common::body_json(resp).await;
    assert_eq!(body["code"], "unknown_model");

    let body = crate::common::body_json(get_uri(app, MODEL_CONTEXT, &cookie).await).await;
    assert_eq!(body["overrides"], serde_json::json!({}), "no partial write");
}

#[tokio::test]
async fn post_rejects_all_fields_absent() {
    let (app, _pool, cookie) = crate::common::test_app_authed().await;
    let resp = post_json(
        app,
        MODEL_CONTEXT,
        &cookie,
        serde_json::json!({"model": "claude-opus-4-8"}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let body = crate::common::body_json(resp).await;
    assert_eq!(body["code"], "empty_override");
}

#[tokio::test]
async fn post_rejects_retain_percent_out_of_range() {
    let (app, _pool, cookie) = crate::common::test_app_authed().await;
    for bad in [0, 91, 100, 300] {
        let resp = post_json(
            app.clone(),
            MODEL_CONTEXT,
            &cookie,
            serde_json::json!({"model": "claude-opus-4-8", "retain_percent": bad}),
        )
        .await;
        assert_eq!(
            resp.status(),
            StatusCode::BAD_REQUEST,
            "retain_percent={bad}"
        );
        let body = crate::common::body_json(resp).await;
        assert_eq!(body["code"], "invalid_retain_percent");
    }
    // Boundary values are accepted.
    for good in [1, 90] {
        let resp = post_json(
            app.clone(),
            MODEL_CONTEXT,
            &cookie,
            serde_json::json!({"model": "claude-opus-4-8", "retain_percent": good}),
        )
        .await;
        assert_eq!(
            resp.status(),
            StatusCode::NO_CONTENT,
            "retain_percent={good}"
        );
    }
}

#[tokio::test]
async fn post_rejects_threshold_gte_max_when_both_set() {
    let (app, _pool, cookie) = crate::common::test_app_authed().await;
    for threshold in [128_000, 130_000] {
        let resp = post_json(
            app.clone(),
            MODEL_CONTEXT,
            &cookie,
            serde_json::json!({"model": "claude-opus-4-8", "max_tokens": 128000, "compact_threshold": threshold}),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let body = crate::common::body_json(resp).await;
        assert_eq!(body["code"], "contradictory_override");
    }
}

#[tokio::test]
async fn post_rejects_threshold_only_gte_global_max() {
    // Replace semantics: a threshold-only body resolves against the global
    // max — storing a larger value would be silently clamped at dispatch
    // while GET reports the raw number.
    let (app, _pool, cookie) = crate::common::test_app_authed().await;
    let resp = post_json(
        app.clone(),
        MODEL_CONTEXT,
        &cookie,
        serde_json::json!({"model": "claude-sonnet-4-6", "compact_threshold": 250_000}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let body = crate::common::body_json(resp).await;
    assert_eq!(body["code"], "contradictory_override");
    // Below the global max stays legal.
    let resp = post_json(
        app.clone(),
        MODEL_CONTEXT,
        &cookie,
        serde_json::json!({"model": "claude-sonnet-4-6", "compact_threshold": 150_000}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn post_rejects_zero_token_values() {
    let (app, _pool, cookie) = crate::common::test_app_authed().await;
    let resp = post_json(
        app.clone(),
        MODEL_CONTEXT,
        &cookie,
        serde_json::json!({"model": "claude-opus-4-8", "max_tokens": 0}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        crate::common::body_json(resp).await["code"],
        "invalid_max_tokens"
    );

    let resp = post_json(
        app,
        MODEL_CONTEXT,
        &cookie,
        serde_json::json!({"model": "claude-opus-4-8", "compact_threshold": 0}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        crate::common::body_json(resp).await["code"],
        "invalid_compact_threshold"
    );
}

#[tokio::test]
async fn delete_accepts_raw_namespaced_genai_key() {
    let (app, _pool, cookie) = crate::common::test_app_authed().await;
    let _ = post_json(
        app.clone(),
        MODEL_CONTEXT,
        &cookie,
        serde_json::json!({"model": "openai::kimi-k2.6", "retain_percent": 25}),
    )
    .await;

    let resp = delete_uri(
        app.clone(),
        &format!("{}/openai::kimi-k2.6", MODEL_CONTEXT),
        &cookie,
    )
    .await;
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);

    let body = crate::common::body_json(get_uri(app, MODEL_CONTEXT, &cookie).await).await;
    assert_eq!(body["overrides"], serde_json::json!({}));
}

#[tokio::test]
async fn delete_accepts_percent_encoded_slash_containing_key() {
    // OpenRouter/Fireworks-style names carry `/`; the client sends the key
    // percent-encoded so it stays one path segment.
    let (app, _pool, cookie) = crate::common::test_app_authed().await;
    let _ = post_json(
        app.clone(),
        MODEL_CONTEXT,
        &cookie,
        serde_json::json!({"model": "openai::moonshotai/kimi-k2", "max_tokens": 131072}),
    )
    .await;

    let resp = delete_uri(
        app.clone(),
        &format!("{}/openai%3A%3Amoonshotai%2Fkimi-k2", MODEL_CONTEXT),
        &cookie,
    )
    .await;
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);

    let body = crate::common::body_json(get_uri(app, MODEL_CONTEXT, &cookie).await).await;
    assert_eq!(body["overrides"], serde_json::json!({}));
}

#[tokio::test]
async fn concurrent_posts_for_different_models_all_persist() {
    // Read-modify-write of the single blob is serialized by the write lock;
    // without it one concurrent write silently erases the other's entry.
    let (app, _pool, cookie) = crate::common::test_app_authed().await;
    let mut handles = Vec::new();
    for i in 0..8 {
        let app = app.clone();
        let cookie = cookie.clone();
        handles.push(tokio::spawn(async move {
            let resp = post_json(
                app,
                MODEL_CONTEXT,
                &cookie,
                serde_json::json!({"model": format!("openai::race-model-{i}"), "max_tokens": 100000 + i}),
            )
            .await;
            assert_eq!(resp.status(), StatusCode::NO_CONTENT);
        }));
    }
    for h in handles {
        h.await.unwrap();
    }

    let body = crate::common::body_json(get_uri(app, MODEL_CONTEXT, &cookie).await).await;
    let overrides = body["overrides"].as_object().unwrap();
    assert_eq!(overrides.len(), 8, "every concurrent write must survive");
}

#[tokio::test]
async fn post_rejects_token_values_below_floor() {
    let (app, _pool, cookie) = crate::common::test_app_authed().await;
    let resp = post_json(
        app.clone(),
        MODEL_CONTEXT,
        &cookie,
        serde_json::json!({"model": "claude-opus-4-8", "max_tokens": 4}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        crate::common::body_json(resp).await["code"],
        "invalid_max_tokens"
    );

    let resp = post_json(
        app,
        MODEL_CONTEXT,
        &cookie,
        serde_json::json!({"model": "claude-opus-4-8", "compact_threshold": 999}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        crate::common::body_json(resp).await["code"],
        "invalid_compact_threshold"
    );
}

#[tokio::test]
async fn post_rejects_negative_and_fractional_retain_percent_at_parse() {
    let (app, _pool, cookie) = crate::common::test_app_authed().await;
    for bad in [serde_json::json!(-5), serde_json::json!(20.5)] {
        let resp = post_json(
            app.clone(),
            MODEL_CONTEXT,
            &cookie,
            serde_json::json!({"model": "claude-opus-4-8", "retain_percent": bad}),
        )
        .await;
        assert!(
            resp.status().is_client_error(),
            "non-u64 retain_percent must be rejected, got {}",
            resp.status()
        );
    }
}

#[tokio::test]
async fn post_rejects_negative_and_fractional_token_fields_at_parse() {
    let (app, _pool, cookie) = crate::common::test_app_authed().await;
    for field in ["max_tokens", "compact_threshold"] {
        for bad in [serde_json::json!(-5), serde_json::json!(2000.5)] {
            let mut body = serde_json::json!({"model": "claude-opus-4-8"});
            body[field] = bad.clone();
            let resp = post_json(app.clone(), MODEL_CONTEXT, &cookie, body).await;
            assert!(
                resp.status().is_client_error(),
                "non-usize {field} = {bad} must be rejected, got {}",
                resp.status()
            );
        }
    }
}

#[tokio::test]
async fn write_on_corrupt_blob_fails_without_discarding_it() {
    // A corrupt blob degrades to empty for reads, but a write rebuilding from
    // that empty base would permanently discard every stored override.
    let (app, pool, cookie) = crate::common::test_app_authed().await;
    saturn::db::set_setting(&pool, saturn::db::MODEL_CONTEXT_KEY, "{not json")
        .await
        .unwrap();

    let resp = post_json(
        app.clone(),
        MODEL_CONTEXT,
        &cookie,
        serde_json::json!({"model": "claude-opus-4-8", "max_tokens": 100000}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);

    let resp = delete_uri(app, &format!("{}/claude-opus-4-8", MODEL_CONTEXT), &cookie).await;
    assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);

    let stored = saturn::db::get_setting(&pool, saturn::db::MODEL_CONTEXT_KEY)
        .await
        .unwrap();
    assert_eq!(stored.as_deref(), Some("{not json"), "blob left untouched");
}

#[tokio::test]
async fn delete_without_override_returns_404() {
    let (app, _pool, cookie) = crate::common::test_app_authed().await;
    let resp = delete_uri(app, &format!("{}/claude-opus-4-8", MODEL_CONTEXT), &cookie).await;
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    let body = crate::common::body_json(resp).await;
    assert_eq!(body["code"], "no_override");
}

#[tokio::test]
async fn post_and_delete_emit_model_context_updated_events() {
    let (app, _pool, events_tx) = crate::common::test_app_with_events().await;
    let mut rx = events_tx.subscribe();
    let cookie = crate::common::make_test_cookie(&app, "sse-model-context")
        .await
        .unwrap();

    let _ = post_json(
        app.clone(),
        MODEL_CONTEXT,
        &cookie,
        serde_json::json!({"model": "claude-sonnet-4-6", "max_tokens": 250000, "retain_percent": 15}),
    )
    .await;

    let mut saw_set = false;
    while let Ok(event) = rx.try_recv() {
        if let SystemEvent::SettingsModelContextUpdated {
            model,
            override_config,
            set_by_user_id,
        } = event
        {
            assert_eq!(
                model, "claude-sonnet-4-6",
                "event carries the canonical key"
            );
            let ovr = override_config.expect("POST event must carry the override");
            assert_eq!(ovr.max_tokens, Some(250_000));
            assert_eq!(ovr.retain_percent, Some(15));
            assert!(!set_by_user_id.is_empty());
            saw_set = true;
        }
    }
    assert!(saw_set, "expected SettingsModelContextUpdated after POST");

    let _ = delete_uri(
        app,
        &format!("{}/claude-sonnet-4-6", MODEL_CONTEXT),
        &cookie,
    )
    .await;
    let mut saw_removed = false;
    while let Ok(event) = rx.try_recv() {
        if let SystemEvent::SettingsModelContextUpdated {
            model,
            override_config,
            ..
        } = event
        {
            assert_eq!(model, "claude-sonnet-4-6");
            assert!(
                override_config.is_none(),
                "DELETE event must carry override: null"
            );
            saw_removed = true;
        }
    }
    assert!(
        saw_removed,
        "expected SettingsModelContextUpdated after DELETE"
    );
}

#[tokio::test]
async fn model_context_endpoints_require_session() {
    let (app, _pool) = crate::common::test_app().await;
    let cases = vec![
        (Method::GET, MODEL_CONTEXT.to_string()),
        (Method::POST, MODEL_CONTEXT.to_string()),
        (Method::DELETE, format!("{}/opus", MODEL_CONTEXT)),
    ];
    for (method, uri) in cases {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(method.clone())
                    .uri(&uri)
                    .header("content-type", "application/json")
                    .body(Body::from("{}"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::UNAUTHORIZED,
            "{} {} must require session",
            method,
            uri
        );
    }
}

#[tokio::test]
async fn overrides_persist_and_reload_from_settings_table() {
    let (app, pool, cookie) = crate::common::test_app_authed().await;
    let _ = post_json(
        app,
        MODEL_CONTEXT,
        &cookie,
        serde_json::json!({"model": "claude-opus-4-8", "compact_threshold": 120000}),
    )
    .await;

    // A fresh load (process-restart path) sees the persisted map.
    let reloaded = saturn::db::get_model_context_overrides(&pool)
        .await
        .unwrap();
    assert_eq!(reloaded["claude-opus-4-8"].compact_threshold, Some(120_000));
}

#[tokio::test]
async fn corrupt_stored_blob_degrades_to_no_overrides() {
    let pool = crate::common::test_pool().await;
    saturn::db::set_setting(&pool, saturn::db::MODEL_CONTEXT_KEY, "{not json")
        .await
        .unwrap();
    let loaded = saturn::db::get_model_context_overrides(&pool)
        .await
        .unwrap();
    assert!(
        loaded.is_empty(),
        "corrupt blob must degrade to empty, not error"
    );
}

#[tokio::test]
async fn max_output_tokens_round_trips_and_is_validated() {
    let (app, _pool, cookie) = crate::common::test_app_authed().await;
    let resp = post_json(
        app.clone(),
        MODEL_CONTEXT,
        &cookie,
        serde_json::json!({"model": "claude-opus-4-8", "max_output_tokens": 32000}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    let body = crate::common::body_json(get_uri(app.clone(), MODEL_CONTEXT, &cookie).await).await;
    assert_eq!(
        body["overrides"]["claude-opus-4-8"],
        serde_json::json!({"max_output_tokens": 32000})
    );
    assert_eq!(
        body["discovered"]["claude-opus-4-8"]["max_output_tokens"], 64_000,
        "the blank default is what a turn sends, not the raw 128K cap"
    );

    for (model, value, code) in [
        (
            "claude-opus-4-8",
            serde_json::json!(0),
            "invalid_max_output_tokens",
        ),
        (
            "claude-haiku-4-5",
            serde_json::json!(100_000),
            "invalid_max_output_tokens",
        ),
        (
            "claude-opus-4-8",
            serde_json::json!(5_000_000_000u64),
            "invalid_max_output_tokens",
        ),
        (
            "claude-opus-4-8",
            serde_json::json!(600_000),
            "invalid_max_output_tokens",
        ),
    ] {
        let resp = post_json(
            app.clone(),
            MODEL_CONTEXT,
            &cookie,
            serde_json::json!({"model": model, "max_output_tokens": value}),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{value}");
        assert_eq!(
            crate::common::body_json(resp).await["code"],
            code,
            "{value}"
        );
    }
    let resp = post_json(
        app.clone(),
        MODEL_CONTEXT,
        &cookie,
        serde_json::json!({"model": "claude-opus-4-8", "max_tokens": 200_000,
            "compact_threshold": 136_000, "max_output_tokens": 64_001}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        crate::common::body_json(resp).await["code"],
        "contradictory_override",
        "output must fit the window above the threshold"
    );
    for (out, status) in [
        (1_024, StatusCode::NO_CONTENT),
        (1_025, StatusCode::BAD_REQUEST),
    ] {
        let resp = post_json(
            app.clone(),
            MODEL_CONTEXT,
            &cookie,
            serde_json::json!({"model": "claude-opus-4-8", "max_tokens": 10_000,
                "compact_threshold": 9_500, "max_output_tokens": out}),
        )
        .await;
        assert_eq!(
            resp.status(),
            status,
            "thin headroom still admits the floor: {out}"
        );
    }
}
