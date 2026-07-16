//! Anthropic model discovery: paginated fetch, settings-blob persistence,
//! registry merge in `GET /models`, context seeding, and the provider-key
//! refresh trigger — all against a local mock Models API (no network).

use axum::body::Body;
use axum::http::{header, Method, Request, StatusCode};
use saturn::config::Config;
use saturn::events::SystemEvent;
use saturn::model_discovery::{
    fetch_anthropic_models, find_discovered_for_model, id_matches_model, refresh_anthropic_models,
    DiscoveredModel,
};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use tower::ServiceExt;

async fn serve_mock(app: axum::Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock");
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    format!("http://{addr}/v1/models")
}

/// Serves `pages` in request order (the client paginates sequentially);
/// returns the endpoint URL, a hit counter, and the raw query per request.
async fn spawn_mock(
    pages: Vec<String>,
) -> (String, Arc<AtomicUsize>, Arc<std::sync::Mutex<Vec<String>>>) {
    let hits = Arc::new(AtomicUsize::new(0));
    let queries = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let hits_handle = hits.clone();
    let queries_handle = queries.clone();
    let app = axum::Router::new().route(
        "/v1/models",
        axum::routing::get(move |axum::extract::RawQuery(q): axum::extract::RawQuery| {
            let pages = pages.clone();
            let hits = hits_handle.clone();
            let queries = queries_handle.clone();
            async move {
                let n = hits.fetch_add(1, Ordering::SeqCst);
                queries.lock().unwrap().push(q.unwrap_or_default());
                let body = pages[n.min(pages.len() - 1)].clone();
                ([(header::CONTENT_TYPE, "application/json")], body)
            }
        }),
    );
    (serve_mock(app).await, hits, queries)
}

fn page(models: &[(&str, &str, usize)], has_more: bool, last_id: &str) -> String {
    let data: Vec<serde_json::Value> = models
        .iter()
        .map(|(id, name, max_input)| {
            serde_json::json!({
                "id": id,
                "display_name": name,
                "created_at": "2026-01-01T00:00:00Z",
                "max_input_tokens": max_input,
                "max_tokens": 64_000,
            })
        })
        .collect();
    serde_json::json!({ "data": data, "has_more": has_more, "last_id": last_id }).to_string()
}

fn discovered(id: &str, max_input: Option<usize>) -> DiscoveredModel {
    DiscoveredModel {
        id: id.to_string(),
        display_name: format!("{id} (display)"),
        max_input_tokens: max_input,
        max_output_tokens: Some(64_000),
    }
}

async fn get(app: axum::Router, uri: &str, cookie: &str) -> axum::response::Response {
    app.oneshot(crate::common::get_req(uri, cookie))
        .await
        .unwrap()
}

async fn post_json(
    app: axum::Router,
    uri: &str,
    cookie: &str,
    body: serde_json::Value,
) -> axum::response::Response {
    app.oneshot(
        Request::builder()
            .method(Method::POST)
            .uri(uri)
            .header("cookie", cookie)
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap(),
    )
    .await
    .unwrap()
}

async fn put_json(
    app: axum::Router,
    uri: &str,
    cookie: &str,
    body: serde_json::Value,
) -> axum::response::Response {
    app.oneshot(
        Request::builder()
            .method(Method::PUT)
            .uri(uri)
            .header("cookie", cookie)
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap(),
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn fetch_follows_pagination_to_exhaustion() {
    let (url, hits, queries) = spawn_mock(vec![
        page(
            &[("claude-nova-1", "Claude Nova 1", 500_000)],
            true,
            "claude-nova-1",
        ),
        page(
            &[("claude-nova-2", "Claude Nova 2", 200_000)],
            false,
            "claude-nova-2",
        ),
    ])
    .await;

    let models = fetch_anthropic_models(&url, "sk-ant-test").await.unwrap();
    assert_eq!(hits.load(Ordering::SeqCst), 2, "must fetch every page");
    assert_eq!(models.len(), 2);
    assert_eq!(models[0].id, "claude-nova-1");
    assert_eq!(models[0].display_name, "Claude Nova 1");
    assert_eq!(models[0].max_input_tokens, Some(500_000));
    assert_eq!(models[0].max_output_tokens, Some(64_000));
    assert_eq!(models[1].id, "claude-nova-2");

    // The follow-up request must carry the page-1 cursor and the page size.
    let queries = queries.lock().unwrap();
    assert!(queries[0].contains("limit=100"), "page 1: {}", queries[0]);
    assert!(
        !queries[0].contains("after_id"),
        "page 1 must not send a cursor: {}",
        queries[0]
    );
    assert!(
        queries[1].contains("after_id=claude-nova-1"),
        "page 2 must send the cursor: {}",
        queries[1]
    );
    assert!(queries[1].contains("limit=100"), "page 2: {}", queries[1]);
}

#[tokio::test]
async fn fetch_sends_auth_headers_on_every_page() {
    let headers_seen = Arc::new(std::sync::Mutex::new(Vec::<(String, String)>::new()));
    let handle = headers_seen.clone();
    let bodies = vec![
        page(
            &[("claude-nova-1", "Claude Nova 1", 500_000)],
            true,
            "claude-nova-1",
        ),
        page(
            &[("claude-nova-2", "Claude Nova 2", 200_000)],
            false,
            "claude-nova-2",
        ),
    ];
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_handle = hits.clone();
    let app = axum::Router::new().route(
        "/v1/models",
        axum::routing::get(move |req_headers: axum::http::HeaderMap| {
            let bodies = bodies.clone();
            let handle = handle.clone();
            let hits = hits_handle.clone();
            async move {
                let n = hits.fetch_add(1, Ordering::SeqCst);
                let get = |name: &str| {
                    req_headers
                        .get(name)
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("")
                        .to_string()
                };
                handle
                    .lock()
                    .unwrap()
                    .push((get("x-api-key"), get("anthropic-version")));
                let body = bodies[n.min(bodies.len() - 1)].clone();
                ([(header::CONTENT_TYPE, "application/json")], body)
            }
        }),
    );
    let url = serve_mock(app).await;

    fetch_anthropic_models(&url, "sk-ant-test").await.unwrap();
    let seen = headers_seen.lock().unwrap();
    assert_eq!(seen.len(), 2);
    for (key, version) in seen.iter() {
        assert_eq!(key, "sk-ant-test", "every page must carry x-api-key");
        assert_eq!(
            version, "2023-06-01",
            "every page must carry anthropic-version"
        );
    }
}

#[tokio::test]
async fn has_more_without_last_id_falls_back_to_last_data_id() {
    let page1 = serde_json::json!({
        "data": [
            { "id": "claude-nova-1", "display_name": "Claude Nova 1", "max_input_tokens": 500_000 },
        ],
        "has_more": true,
    })
    .to_string();
    let page2 = page(
        &[("claude-nova-2", "Claude Nova 2", 200_000)],
        false,
        "claude-nova-2",
    );
    let (url, _, queries) = spawn_mock(vec![page1, page2]).await;

    let models = fetch_anthropic_models(&url, "sk-ant-test").await.unwrap();
    assert_eq!(models.len(), 2);
    let queries = queries.lock().unwrap();
    assert!(
        queries[1].contains("after_id=claude-nova-1"),
        "cursor must fall back to the last data id: {}",
        queries[1]
    );
}

#[tokio::test]
async fn non_2xx_status_fails_fetch() {
    let app = axum::Router::new().route(
        "/v1/models",
        axum::routing::get(|| async { (StatusCode::INTERNAL_SERVER_ERROR, "boom") }),
    );
    let url = serve_mock(app).await;
    let err = fetch_anthropic_models(&url, "sk-ant-test")
        .await
        .unwrap_err();
    assert!(err.contains("500"), "{err}");
}

#[tokio::test]
async fn has_more_without_cursor_fails_fetch() {
    let body = serde_json::json!({ "data": [], "has_more": true }).to_string();
    let (url, _, _) = spawn_mock(vec![body]).await;
    let err = fetch_anthropic_models(&url, "sk-ant-test")
        .await
        .unwrap_err();
    assert!(err.contains("without a cursor"), "{err}");
}

#[tokio::test]
async fn runaway_pagination_aborts_at_page_cap() {
    // Every page claims has_more with a fresh cursor; the fetch must abort
    // with an error instead of looping forever.
    let (url, hits, _) = spawn_mock(vec![page(
        &[("claude-loop", "Loop", 200_000)],
        true,
        "claude-loop",
    )])
    .await;
    let err = fetch_anthropic_models(&url, "sk-ant-test")
        .await
        .unwrap_err();
    assert!(err.contains("exceeded"), "{err}");
    assert!(hits.load(Ordering::SeqCst) >= 2);
}

#[tokio::test]
async fn cross_page_duplicate_ids_collapse_to_one_entry() {
    let (url, _, _) = spawn_mock(vec![
        page(
            &[("claude-nova-1", "Claude Nova 1", 500_000)],
            true,
            "claude-nova-1",
        ),
        page(
            &[
                ("claude-nova-1", "Claude Nova 1", 500_000),
                ("claude-nova-2", "Claude Nova 2", 200_000),
            ],
            false,
            "claude-nova-2",
        ),
    ])
    .await;

    let models = fetch_anthropic_models(&url, "sk-ant-test").await.unwrap();
    assert_eq!(models.len(), 2);
    assert_eq!(models[0].id, "claude-nova-1");
    assert_eq!(models[1].id, "claude-nova-2");
}

#[tokio::test]
async fn fetch_tolerates_missing_metadata_and_floors_tiny_windows() {
    let body = serde_json::json!({
        "data": [
            { "id": "claude-min", "type": "model" },
            { "id": "claude-tiny", "display_name": "Tiny", "max_input_tokens": 999 },
        ],
        "has_more": false,
    })
    .to_string();
    let (url, _, _) = spawn_mock(vec![body]).await;

    let models = fetch_anthropic_models(&url, "sk-ant-test").await.unwrap();
    // Absent display_name falls back to the id; absent metadata stays unset.
    assert_eq!(models[0].display_name, "claude-min");
    assert_eq!(models[0].max_input_tokens, None);
    // A window below the compaction floor is treated as unknown, not seeded.
    assert_eq!(models[1].max_input_tokens, None);
}

#[tokio::test]
async fn malformed_page_fails_fetch_and_refresh_keeps_previous_set() {
    let (url, _, _) = spawn_mock(vec![
        page(
            &[("claude-nova-1", "Claude Nova 1", 500_000)],
            true,
            "claude-nova-1",
        ),
        "{ not json".to_string(),
    ])
    .await;
    assert!(fetch_anthropic_models(&url, "sk-ant-test").await.is_err());

    let pool = crate::common::test_pool().await;
    let previous = vec![discovered("claude-old", Some(200_000))];
    saturn::db::set_discovered_models(&pool, &previous)
        .await
        .unwrap();
    let store = Arc::new(std::sync::RwLock::new(previous.clone()));
    let (events, _) = tokio::sync::broadcast::channel::<SystemEvent>(16);
    let mut rx = events.subscribe();

    let changed = refresh_anthropic_models(&pool, &url, "sk-ant-test", &store, &events).await;
    assert!(!changed);
    assert_eq!(
        *store.read().unwrap(),
        previous,
        "store must keep the old set"
    );
    assert_eq!(
        saturn::db::get_discovered_models(&pool).await.unwrap(),
        previous,
        "persisted blob must keep the old set"
    );
    assert!(rx.try_recv().is_err(), "no models.updated on failure");
}

#[tokio::test]
async fn refresh_replaces_set_persists_blob_and_emits_models_updated() {
    let (url, _, _) = spawn_mock(vec![page(
        &[("claude-nova-1", "Claude Nova 1", 500_000)],
        false,
        "claude-nova-1",
    )])
    .await;

    let pool = crate::common::test_pool().await;
    let previous = vec![discovered("claude-retired", Some(100_000))];
    saturn::db::set_discovered_models(&pool, &previous)
        .await
        .unwrap();
    let store = Arc::new(std::sync::RwLock::new(previous));
    let (events, _) = tokio::sync::broadcast::channel::<SystemEvent>(16);
    let mut rx = events.subscribe();

    let changed = refresh_anthropic_models(&pool, &url, "sk-ant-test", &store, &events).await;
    assert!(changed);

    let now = store.read().unwrap().clone();
    assert_eq!(now.len(), 1, "refresh replaces the whole set");
    assert_eq!(now[0].id, "claude-nova-1");
    // Blob reloads to the same set (fresh-start path reads this).
    assert_eq!(saturn::db::get_discovered_models(&pool).await.unwrap(), now);
    match rx.try_recv() {
        Ok(SystemEvent::ModelsUpdated { provider }) => assert_eq!(provider, "anthropic"),
        other => panic!("expected ModelsUpdated, got {other:?}"),
    }

    // Identical second refresh: no persist, no event.
    let changed = refresh_anthropic_models(&pool, &url, "sk-ant-test", &store, &events).await;
    assert!(!changed);
    assert!(rx.try_recv().is_err(), "unchanged refresh must not emit");
}

#[tokio::test]
async fn corrupt_discovered_blob_degrades_to_empty() {
    let pool = crate::common::test_pool().await;
    saturn::db::set_setting(&pool, saturn::db::DISCOVERED_MODELS_KEY, "{ not json")
        .await
        .unwrap();
    assert!(saturn::db::get_discovered_models(&pool)
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn get_models_merges_discovered_entries_with_builtins() {
    let (app, state) = crate::common::test_app_with_config_and_state(Config::default()).await;
    let cookie = crate::common::make_test_cookie(&app, "discovery-merge")
        .await
        .unwrap();
    state.provider_keys.write().unwrap().set(
        saturn::provider_keys::ProviderName::Anthropic,
        "sk-ant-test".to_string(),
    );
    *state.discovered_models.write().unwrap() = vec![
        discovered("claude-nova-1", Some(500_000)),
        discovered("claude-opus-4-8", Some(300_000)),
    ];

    let resp = get(app, "/api/v1/models", &cookie).await;
    assert_eq!(resp.status(), StatusCode::OK);
    let body = crate::common::body_json(resp).await;
    let models = body["models"].as_array().unwrap();

    // Unknown id → new dispatchable Anthropic entry grouped with the family.
    let nova = models
        .iter()
        .find(|m| m["id"] == "claude-nova-1")
        .expect("discovered model must be listed");
    assert_eq!(nova["source"], "discovered");
    assert_eq!(nova["provider"], "anthropic");
    assert_eq!(nova["group"], "Anthropic");
    assert_eq!(nova["label"], "claude-nova-1 (display)");
    assert_eq!(nova["is_alias"], false);
    assert_eq!(nova["recommended"], false);
    assert_eq!(nova["tier_hint"], serde_json::Value::Null);
    assert_eq!(nova["dispatchable"], true);
    assert_eq!(nova["max_input_tokens"], 500_000);
    assert_eq!(nova["max_output_tokens"], 64_000);

    // Already-builtin id: the builtin row wins but gains the metadata; no
    // duplicate discovered row appears.
    let opus_rows: Vec<_> = models
        .iter()
        .filter(|m| m["id"] == "claude-opus-4-8")
        .collect();
    assert_eq!(opus_rows.len(), 1);
    assert_eq!(opus_rows[0]["source"], "builtin");
    assert_eq!(opus_rows[0]["label"], "Claude Opus 4.8");
    assert_eq!(opus_rows[0]["max_input_tokens"], 300_000);
    // The floating alias pointing at that id carries the metadata too.
    let opus_alias = models.iter().find(|m| m["id"] == "opus").unwrap();
    assert_eq!(opus_alias["is_alias"], true);
    assert_eq!(opus_alias["max_input_tokens"], 300_000);
    // Non-discovered builtins expose no metadata fields.
    let kimi = models.iter().find(|m| m["id"] == "kimi").unwrap();
    assert!(kimi.get("max_input_tokens").is_none());
}

#[tokio::test]
async fn get_models_discovered_entries_not_dispatchable_without_key() {
    let (app, state) = crate::common::test_app_with_config_and_state(Config::default()).await;
    let cookie = crate::common::make_test_cookie(&app, "discovery-nokey")
        .await
        .unwrap();
    *state.discovered_models.write().unwrap() = vec![discovered("claude-nova-1", Some(500_000))];

    let body = crate::common::body_json(get(app, "/api/v1/models", &cookie).await).await;
    let nova = body["models"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["id"] == "claude-nova-1")
        .unwrap()
        .clone();
    assert_eq!(nova["dispatchable"], false);
}

#[tokio::test]
async fn discovered_model_is_valid_for_agents_settings_and_tiers() {
    let (app, state) = crate::common::test_app_with_config_and_state(Config::default()).await;
    let cookie = crate::common::make_test_cookie(&app, "discovery-validity")
        .await
        .unwrap();
    *state.discovered_models.write().unwrap() = vec![discovered("claude-nova-1", Some(500_000))];

    let resp = post_json(
        app.clone(),
        "/api/v1/agents",
        &cookie,
        serde_json::json!({"title": "Nova agent", "model": "claude-nova-1"}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::CREATED);
    let agent_id = crate::common::body_json(resp).await["id"]
        .as_str()
        .unwrap()
        .to_string();

    // The update path validates against discovered ids too.
    let resp = put_json(
        app.clone(),
        &format!("/api/v1/agents/{agent_id}"),
        &cookie,
        serde_json::json!({"model": "claude-nova-1"}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    let resp = put_json(
        app.clone(),
        &format!("/api/v1/agents/{agent_id}"),
        &cookie,
        serde_json::json!({"model": "claude-nova-9"}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

    let resp = post_json(
        app.clone(),
        "/api/v1/settings/model-context",
        &cookie,
        serde_json::json!({"model": "claude-nova-1", "max_tokens": 400_000}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);

    let resp = post_json(
        app.clone(),
        "/api/v1/settings/tier-models",
        &cookie,
        serde_json::json!({"powerful": "claude-nova-1"}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    // The tier reload path must also accept the discovered id (no fallback).
    let body =
        crate::common::body_json(get(app.clone(), "/api/v1/settings/tier-models", &cookie).await)
            .await;
    assert_eq!(body["powerful"], "claude-nova-1");

    // Unknown ids still 400 — discovery must not disable typo-catching.
    let resp = post_json(
        app,
        "/api/v1/agents",
        &cookie,
        serde_json::json!({"title": "Typo agent", "model": "claude-nova-9"}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn get_model_context_exposes_discovered_defaults() {
    let (app, state) = crate::common::test_app_with_config_and_state(Config::default()).await;
    let cookie = crate::common::make_test_cookie(&app, "discovery-context")
        .await
        .unwrap();
    *state.discovered_models.write().unwrap() = vec![
        discovered("claude-nova-1", Some(500_000)),
        discovered("claude-mystery", None),
    ];

    let body =
        crate::common::body_json(get(app, "/api/v1/settings/model-context", &cookie).await).await;
    let seeded = &body["discovered"]["claude-nova-1"];
    assert_eq!(seeded["max_tokens"], 500_000);
    assert_eq!(seeded["compact_threshold"], 400_000);
    // No window → no seeded defaults (global placeholders apply).
    assert!(body["discovered"].get("claude-mystery").is_none());
}

#[tokio::test]
async fn post_anthropic_key_triggers_background_refresh() {
    let (url, hits, _) = spawn_mock(vec![page(
        &[("claude-nova-1", "Claude Nova 1", 500_000)],
        false,
        "claude-nova-1",
    )])
    .await;
    let mut cfg = Config::default();
    cfg.discovery.anthropic_models_url = url;
    let (app, state) = crate::common::test_app_with_config_and_state(cfg).await;
    let cookie = crate::common::make_test_cookie(&app, "discovery-trigger")
        .await
        .unwrap();

    let resp = post_json(
        app.clone(),
        "/api/v1/provider-keys",
        &cookie,
        serde_json::json!({"provider": "anthropic", "value": "sk-ant-test"}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);

    // The refresh is fire-and-forget; poll until it lands in GET /models.
    let mut found = false;
    for _ in 0..50 {
        let body =
            crate::common::body_json(get(app.clone(), "/api/v1/models", &cookie).await).await;
        let models = body["models"].as_array().unwrap().clone();
        if let Some(nova) = models.iter().find(|m| m["id"] == "claude-nova-1") {
            assert_eq!(nova["source"], "discovered");
            assert_eq!(nova["dispatchable"], true);
            found = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert!(
        found,
        "anthropic key POST must schedule a discovery refresh"
    );
    assert!(hits.load(Ordering::SeqCst) >= 1);
    // Refresh persisted the blob for the next process start.
    assert_eq!(
        saturn::db::get_discovered_models(&state.pool)
            .await
            .unwrap()[0]
            .id,
        "claude-nova-1"
    );
}

#[tokio::test]
async fn post_non_anthropic_key_does_not_trigger_refresh() {
    let (url, hits, _) = spawn_mock(vec![page(&[], false, "")]).await;
    let mut cfg = Config::default();
    cfg.discovery.anthropic_models_url = url;
    let (app, _state) = crate::common::test_app_with_config_and_state(cfg).await;
    let cookie = crate::common::make_test_cookie(&app, "discovery-no-trigger")
        .await
        .unwrap();

    let resp = post_json(
        app,
        "/api/v1/provider-keys",
        &cookie,
        serde_json::json!({"provider": "openai", "value": "sk-oa-test"}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert_eq!(hits.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn reordered_identical_set_is_not_a_change() {
    let (url, _, _) = spawn_mock(vec![page(
        &[
            ("claude-nova-1", "Claude Nova 1", 500_000),
            ("claude-nova-2", "Claude Nova 2", 200_000),
        ],
        false,
        "claude-nova-2",
    )])
    .await;

    let pool = crate::common::test_pool().await;
    // Same set as the mock serves, opposite order (fields must match).
    let previous = vec![
        DiscoveredModel {
            id: "claude-nova-2".to_string(),
            display_name: "Claude Nova 2".to_string(),
            max_input_tokens: Some(200_000),
            max_output_tokens: Some(64_000),
        },
        DiscoveredModel {
            id: "claude-nova-1".to_string(),
            display_name: "Claude Nova 1".to_string(),
            max_input_tokens: Some(500_000),
            max_output_tokens: Some(64_000),
        },
    ];
    saturn::db::set_discovered_models(&pool, &previous)
        .await
        .unwrap();
    let store = Arc::new(std::sync::RwLock::new(previous.clone()));
    let (events, _) = tokio::sync::broadcast::channel::<SystemEvent>(16);
    let mut rx = events.subscribe();

    let changed = refresh_anthropic_models(&pool, &url, "sk-ant-test", &store, &events).await;
    assert!(!changed, "an API-side reorder is not a change");
    assert_eq!(*store.read().unwrap(), previous);
    assert!(rx.try_recv().is_err(), "no models.updated on a reorder");
}

#[tokio::test]
async fn concurrent_refreshes_keep_store_and_blob_consistent() {
    // Two refreshes with genuinely different sets racing on one store/pool:
    // whatever order they land in, the persisted blob and the in-memory store
    // must agree afterwards.
    let (url_a, _, _) = spawn_mock(vec![page(
        &[("claude-set-a", "Set A", 300_000)],
        false,
        "claude-set-a",
    )])
    .await;
    let (url_b, _, _) = spawn_mock(vec![page(
        &[("claude-set-b", "Set B", 400_000)],
        false,
        "claude-set-b",
    )])
    .await;

    let pool = crate::common::test_pool().await;
    let store = Arc::new(std::sync::RwLock::new(Vec::new()));
    let (events, _) = tokio::sync::broadcast::channel::<SystemEvent>(64);

    for _ in 0..8 {
        let (p1, s1, e1, u1) = (pool.clone(), store.clone(), events.clone(), url_a.clone());
        let (p2, s2, e2, u2) = (pool.clone(), store.clone(), events.clone(), url_b.clone());
        let t1 = tokio::spawn(async move {
            refresh_anthropic_models(&p1, &u1, "sk-ant-test", &s1, &e1).await
        });
        let t2 = tokio::spawn(async move {
            refresh_anthropic_models(&p2, &u2, "sk-ant-test", &s2, &e2).await
        });
        let _ = (t1.await.unwrap(), t2.await.unwrap());

        let persisted = saturn::db::get_discovered_models(&pool).await.unwrap();
        let in_memory = store.read().unwrap().clone();
        assert_eq!(persisted, in_memory, "blob and store diverged");
    }
}

#[tokio::test]
async fn stale_in_flight_fetch_cannot_clobber_fresher_refresh() {
    // A slow refresh that starts first must serialize the whole fetch→swap
    // section: a refresh started while it is in flight fetches after it and
    // lands last, so the slow (stale) set can never overwrite the fresher one.
    let slow_hits = Arc::new(AtomicUsize::new(0));
    let slow_body = page(&[("claude-stale", "Stale", 300_000)], false, "claude-stale");
    let hits_handle = slow_hits.clone();
    let app = axum::Router::new().route(
        "/v1/models",
        axum::routing::get(move || {
            let body = slow_body.clone();
            let hits = hits_handle.clone();
            async move {
                hits.fetch_add(1, Ordering::SeqCst);
                tokio::time::sleep(std::time::Duration::from_millis(600)).await;
                ([(header::CONTENT_TYPE, "application/json")], body)
            }
        }),
    );
    let stale_url = serve_mock(app).await;
    let (fresh_url, _, _) = spawn_mock(vec![page(
        &[("claude-fresh", "Fresh", 400_000)],
        false,
        "claude-fresh",
    )])
    .await;

    let pool = crate::common::test_pool().await;
    let store = Arc::new(std::sync::RwLock::new(Vec::new()));
    let (events, _) = tokio::sync::broadcast::channel::<SystemEvent>(16);

    let (p1, s1, e1) = (pool.clone(), store.clone(), events.clone());
    let stale_task = tokio::spawn(async move {
        refresh_anthropic_models(&p1, &stale_url, "sk-ant-test", &s1, &e1).await
    });
    // Wait until the stale fetch is in flight before starting the fresh one.
    for _ in 0..100 {
        if slow_hits.load(Ordering::SeqCst) > 0 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(
        slow_hits.load(Ordering::SeqCst) > 0,
        "stale fetch never started"
    );

    let fresh_task = {
        let (p2, s2, e2) = (pool.clone(), store.clone(), events.clone());
        tokio::spawn(async move {
            refresh_anthropic_models(&p2, &fresh_url, "sk-ant-test", &s2, &e2).await
        })
    };
    stale_task.await.unwrap();
    fresh_task.await.unwrap();

    let final_set = store.read().unwrap().clone();
    assert_eq!(final_set.len(), 1);
    assert_eq!(
        final_set[0].id, "claude-fresh",
        "the later-started refresh must win"
    );
    assert_eq!(
        saturn::db::get_discovered_models(&pool).await.unwrap(),
        final_set
    );
}

#[test]
fn id_matches_model_rejects_non_dated_suffixes() {
    assert!(id_matches_model("claude-opus-4-8", "claude-opus-4-8"));
    assert!(id_matches_model(
        "claude-opus-4-8-20260115",
        "claude-opus-4-8"
    ));
    // Bare-prefix shapes must not attach a variant's metadata to the builtin.
    assert!(!id_matches_model(
        "claude-opus-4-8-1m-20260115",
        "claude-opus-4-8"
    ));
    assert!(!id_matches_model("claude-opus-4-8-fast", "claude-opus-4-8"));
    assert!(!id_matches_model(
        "claude-opus-4-8-2026011",
        "claude-opus-4-8"
    ));
    assert!(!id_matches_model(
        "claude-opus-4-8-202601150",
        "claude-opus-4-8"
    ));
    assert!(!id_matches_model(
        "claude-opus-4-8-2026a115",
        "claude-opus-4-8"
    ));
    assert!(!id_matches_model(
        "claude-opus-4-80-20260115",
        "claude-opus-4-8"
    ));
    assert!(!id_matches_model(
        "claude-opus-4-820260115",
        "claude-opus-4-8"
    ));
}

#[test]
fn newest_dated_snapshot_wins_regardless_of_api_order() {
    let models = vec![
        discovered("claude-opus-4-8-20250101", Some(500_000)),
        discovered("claude-opus-4-8-20260115", Some(900_000)),
    ];
    assert_eq!(
        find_discovered_for_model(&models, "claude-opus-4-8")
            .unwrap()
            .id,
        "claude-opus-4-8-20260115"
    );
    let reversed: Vec<_> = models.into_iter().rev().collect();
    assert_eq!(
        find_discovered_for_model(&reversed, "claude-opus-4-8")
            .unwrap()
            .id,
        "claude-opus-4-8-20260115"
    );
}

#[tokio::test]
async fn startup_init_seeds_from_blob_and_skips_refresh_without_key() {
    let (url, hits, _) = spawn_mock(vec![page(
        &[("claude-new", "Claude New", 300_000)],
        false,
        "claude-new",
    )])
    .await;
    let pool = crate::common::test_pool().await;
    let persisted = vec![discovered("claude-old", Some(200_000))];
    saturn::db::set_discovered_models(&pool, &persisted)
        .await
        .unwrap();
    let keys = Arc::new(std::sync::RwLock::new(
        saturn::provider_keys::ProviderKeys::empty(),
    ));
    let (events, _) = tokio::sync::broadcast::channel::<SystemEvent>(16);

    let store = saturn::model_discovery::init_discovered_models(&pool, &url, &keys, &events)
        .await
        .unwrap();
    assert_eq!(
        *store.read().unwrap(),
        persisted,
        "store must seed from the persisted blob"
    );
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert_eq!(hits.load(Ordering::SeqCst), 0, "no refresh without a key");
}

#[tokio::test]
async fn startup_init_with_key_spawns_refresh_that_lands() {
    let (url, _, _) = spawn_mock(vec![page(
        &[("claude-new", "Claude New", 300_000)],
        false,
        "claude-new",
    )])
    .await;
    let pool = crate::common::test_pool().await;
    saturn::db::set_discovered_models(&pool, &vec![discovered("claude-old", Some(200_000))])
        .await
        .unwrap();
    let mut keys = saturn::provider_keys::ProviderKeys::empty();
    keys.set(
        saturn::provider_keys::ProviderName::Anthropic,
        "sk-ant-test".to_string(),
    );
    let keys = Arc::new(std::sync::RwLock::new(keys));
    let (events, _) = tokio::sync::broadcast::channel::<SystemEvent>(16);
    let mut rx = events.subscribe();

    let store = saturn::model_discovery::init_discovered_models(&pool, &url, &keys, &events)
        .await
        .unwrap();

    // The refresh is fire-and-forget; poll until the new set replaces the blob-seeded one.
    let mut landed = false;
    for _ in 0..50 {
        if store.read().unwrap().first().map(|m| m.id.as_str()) == Some("claude-new") {
            landed = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert!(
        landed,
        "startup init must spawn a refresh when a key exists"
    );
    assert_eq!(
        saturn::db::get_discovered_models(&pool).await.unwrap()[0].id,
        "claude-new",
        "refresh must persist the new blob"
    );
    match rx.recv().await {
        Ok(SystemEvent::ModelsUpdated { provider }) => assert_eq!(provider, "anthropic"),
        other => panic!("expected ModelsUpdated, got {other:?}"),
    }
}

#[tokio::test]
async fn dated_snapshot_ids_attach_to_builtins_without_duplicate_rows() {
    let (app, state) = crate::common::test_app_with_config_and_state(Config::default()).await;
    let cookie = crate::common::make_test_cookie(&app, "discovery-dated")
        .await
        .unwrap();
    state.provider_keys.write().unwrap().set(
        saturn::provider_keys::ProviderName::Anthropic,
        "sk-ant-test".to_string(),
    );
    // The live API lists a dated snapshot, not the undated builtin name.
    *state.discovered_models.write().unwrap() =
        vec![discovered("claude-opus-4-8-20260115", Some(900_000))];

    let body = crate::common::body_json(get(app.clone(), "/api/v1/models", &cookie).await).await;
    let models = body["models"].as_array().unwrap();

    let opus_rows: Vec<_> = models
        .iter()
        .filter(|m| m["id"] == "claude-opus-4-8")
        .collect();
    assert_eq!(opus_rows.len(), 1);
    assert_eq!(opus_rows[0]["source"], "builtin");
    assert_eq!(
        opus_rows[0]["max_input_tokens"], 900_000,
        "builtin must gain the dated snapshot's metadata"
    );
    assert!(
        !models.iter().any(|m| m["id"] == "claude-opus-4-8-20260115"),
        "dated snapshot of a builtin must not render as a duplicate row"
    );
    // A dated id with no builtin family still appears as discovered.
    *state.discovered_models.write().unwrap() =
        vec![discovered("claude-nova-1-20260115", Some(500_000))];
    let body = crate::common::body_json(get(app.clone(), "/api/v1/models", &cookie).await).await;
    assert!(body["models"]
        .as_array()
        .unwrap()
        .iter()
        .any(|m| m["id"] == "claude-nova-1-20260115" && m["source"] == "discovered"));

    // Exact id wins over a dated snapshot when both are listed.
    *state.discovered_models.write().unwrap() = vec![
        discovered("claude-opus-4-8-20260115", Some(900_000)),
        discovered("claude-opus-4-8", Some(800_000)),
    ];
    let body = crate::common::body_json(get(app.clone(), "/api/v1/models", &cookie).await).await;
    let opus = body["models"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["id"] == "claude-opus-4-8")
        .unwrap()
        .clone();
    assert_eq!(opus["max_input_tokens"], 800_000);
}

#[tokio::test]
async fn dated_snapshot_seeds_context_for_builtin_genai_name() {
    let (app, state) = crate::common::test_app_with_config_and_state(Config::default()).await;
    let cookie = crate::common::make_test_cookie(&app, "discovery-dated-ctx")
        .await
        .unwrap();
    *state.discovered_models.write().unwrap() =
        vec![discovered("claude-opus-4-8-20260115", Some(900_000))];

    // The settings placeholder map must key the seed under the canonical
    // genai name the client rows use.
    let body =
        crate::common::body_json(get(app, "/api/v1/settings/model-context", &cookie).await).await;
    let seeded = &body["discovered"]["claude-opus-4-8"];
    assert_eq!(seeded["max_tokens"], 900_000);
    assert_eq!(seeded["compact_threshold"], 720_000);

    // The dispatcher's per-turn config seeds off the dated snapshot too.
    let global = saturn::config::ContextConfig {
        max_tokens: 200_000,
        compact_threshold: 160_000,
        compact_tail_tokens: 30_000,
    };
    let eff = saturn::dispatcher::resolve_agent_context_config(
        "claude-opus-4-8",
        &std::collections::HashMap::new(),
        &state.discovered_models.read().unwrap().clone(),
        &global,
    );
    assert_eq!(eff.max_tokens, 900_000);
    assert_eq!(eff.compact_threshold, 720_000);
}

#[tokio::test]
async fn threshold_only_override_validates_against_discovered_window() {
    // Dispatch pairs a blank-max threshold with the discovered window, so
    // POST must accept up to it — and reject past it — not gate on global.
    let (app, state) = crate::common::test_app_with_config_and_state(Config::default()).await;
    let cookie = crate::common::make_test_cookie(&app, "discovery-threshold")
        .await
        .unwrap();
    *state.discovered_models.write().unwrap() = vec![discovered("claude-nova-1", Some(400_000))];

    // Above the 200k global but inside the 400k discovered window: accepted.
    let resp = post_json(
        app.clone(),
        "/api/v1/settings/model-context",
        &cookie,
        serde_json::json!({"model": "claude-nova-1", "compact_threshold": 250_000}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);

    // Past the discovered window: rejected.
    let resp = post_json(
        app.clone(),
        "/api/v1/settings/model-context",
        &cookie,
        serde_json::json!({"model": "claude-nova-1", "compact_threshold": 400_000}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let body = crate::common::body_json(resp).await;
    assert_eq!(body["code"], "contradictory_override");

    // Undiscovered models keep the global gate.
    let resp = post_json(
        app,
        "/api/v1/settings/model-context",
        &cookie,
        serde_json::json!({"model": "opus", "compact_threshold": 250_000}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}
