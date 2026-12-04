//! Anthropic model discovery: paginated fetch, settings-blob persistence,
//! registry merge in `GET /models`, context seeding, and the provider-key
//! refresh trigger — all against a local mock Models API (no network).

use axum::http::{header, Method, StatusCode};
use saturn::config::Config;
use saturn::events::SystemEvent;
use saturn::model_discovery::{
    fetch_anthropic_models, fetch_deepseek_models, fetch_gemini_models, fetch_openai_models,
    find_discovered_for_model, id_matches_model, refresh_provider_models, DiscoveredModel,
};
use saturn::provider_keys::ProviderName;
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
        provider: ProviderName::Anthropic,
        max_input_tokens: max_input,
        max_output_tokens: Some(64_000),
        supports_thinking: None,
    }
}

/// Config whose Anthropic discovery endpoint is the mock.
fn cfg_with_anthropic_url(url: &str) -> Config {
    let mut cfg = Config::default();
    cfg.discovery.anthropic_models_url = url.to_string();
    cfg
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
    app.oneshot(crate::common::json_req(Method::POST, uri, cookie, &body))
        .await
        .unwrap()
}

async fn put_json(
    app: axum::Router,
    uri: &str,
    cookie: &str,
    body: serde_json::Value,
) -> axum::response::Response {
    app.oneshot(crate::common::json_req(Method::PUT, uri, cookie, &body))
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

    let changed = refresh_provider_models(
        &pool,
        ProviderName::Anthropic,
        &url,
        "sk-ant-test",
        &store,
        &events,
    )
    .await;
    assert!(changed.is_err(), "a failed fetch must surface as an error");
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

    let changed = refresh_provider_models(
        &pool,
        ProviderName::Anthropic,
        &url,
        "sk-ant-test",
        &store,
        &events,
    )
    .await
    .unwrap();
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
    let changed = refresh_provider_models(
        &pool,
        ProviderName::Anthropic,
        &url,
        "sk-ant-test",
        &store,
        &events,
    )
    .await
    .unwrap();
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
    // Non-discovered builtins expose no metadata fields.
    let kimi = models.iter().find(|m| m["id"] == "kimi-k2.6").unwrap();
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
    // No window: global window defaults, but the reported output limit shows.
    let mystery = &body["discovered"]["claude-mystery"];
    assert_eq!(mystery["max_tokens"], body["global"]["max_tokens"]);
    assert!(mystery["max_output_tokens"].is_u64(), "{mystery}");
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
async fn post_non_discovery_key_does_not_trigger_refresh() {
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
        serde_json::json!({"provider": "groq", "value": "gq-test"}),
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
            provider: ProviderName::Anthropic,
            max_input_tokens: Some(200_000),
            max_output_tokens: Some(64_000),
            supports_thinking: None,
        },
        DiscoveredModel {
            id: "claude-nova-1".to_string(),
            display_name: "Claude Nova 1".to_string(),
            provider: ProviderName::Anthropic,
            max_input_tokens: Some(500_000),
            max_output_tokens: Some(64_000),
            supports_thinking: None,
        },
    ];
    saturn::db::set_discovered_models(&pool, &previous)
        .await
        .unwrap();
    let store = Arc::new(std::sync::RwLock::new(previous.clone()));
    let (events, _) = tokio::sync::broadcast::channel::<SystemEvent>(16);
    let mut rx = events.subscribe();

    let changed = refresh_provider_models(
        &pool,
        ProviderName::Anthropic,
        &url,
        "sk-ant-test",
        &store,
        &events,
    )
    .await
    .unwrap();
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
            refresh_provider_models(&p1, ProviderName::Anthropic, &u1, "sk-ant-test", &s1, &e1)
                .await
        });
        let t2 = tokio::spawn(async move {
            refresh_provider_models(&p2, ProviderName::Anthropic, &u2, "sk-ant-test", &s2, &e2)
                .await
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
        refresh_provider_models(
            &p1,
            ProviderName::Anthropic,
            &stale_url,
            "sk-ant-test",
            &s1,
            &e1,
        )
        .await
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
            refresh_provider_models(
                &p2,
                ProviderName::Anthropic,
                &fresh_url,
                "sk-ant-test",
                &s2,
                &e2,
            )
            .await
        })
    };
    let _ = stale_task.await.unwrap();
    let _ = fresh_task.await.unwrap();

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

    let store = saturn::model_discovery::init_discovered_models(
        &pool,
        &cfg_with_anthropic_url(&url),
        &keys,
        &events,
    )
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

    let store = saturn::model_discovery::init_discovered_models(
        &pool,
        &cfg_with_anthropic_url(&url),
        &keys,
        &events,
    )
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
    // Claude seeded thresholds cap at 400k (the standard rule gives 720k).
    assert_eq!(seeded["compact_threshold"], 400_000);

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
        &Default::default(),
        &global,
    );
    assert_eq!(eff.max_tokens, 900_000);
    assert_eq!(eff.compact_threshold, 400_000);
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

/// Gemini ListModels page; `methods` drives the agent-capability filter.
fn gemini_page(models: &[(&str, &str, usize, &[&str])], next_token: Option<&str>) -> String {
    let listed: Vec<serde_json::Value> = models
        .iter()
        .map(|(name, display, input_limit, methods)| {
            serde_json::json!({
                "name": format!("models/{name}"),
                "displayName": display,
                "inputTokenLimit": input_limit,
                "outputTokenLimit": 64_000,
                "supportedGenerationMethods": methods,
            })
        })
        .collect();
    let mut page = serde_json::json!({ "models": listed });
    if let Some(token) = next_token {
        page["nextPageToken"] = serde_json::json!(token);
    }
    page.to_string()
}

async fn spawn_gemini_mock(pages: Vec<String>) -> (String, Arc<AtomicUsize>) {
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_handle = hits.clone();
    let app = axum::Router::new().route(
        "/v1beta/models",
        axum::routing::get(move || {
            let pages = pages.clone();
            let hits = hits_handle.clone();
            async move {
                let n = hits.fetch_add(1, Ordering::SeqCst);
                let body = pages[n.min(pages.len() - 1)].clone();
                ([(header::CONTENT_TYPE, "application/json")], body)
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (format!("http://{addr}/v1beta/models"), hits)
}

#[tokio::test]
async fn gemini_fetch_namespaces_ids_and_follows_page_token() {
    let (url, hits) = spawn_gemini_mock(vec![
        gemini_page(
            &[(
                "gemini-3.7-flash",
                "Gemini 3.7 Flash",
                1_000_000,
                &["generateContent"],
            )],
            Some("tok-2"),
        ),
        gemini_page(
            &[(
                "gemini-3.5-flash",
                "Gemini 3.5 Flash",
                900_000,
                &["generateContent"],
            )],
            None,
        ),
    ])
    .await;

    let models = fetch_gemini_models(&url, "gk-test").await.unwrap();
    assert_eq!(hits.load(Ordering::SeqCst), 2, "must follow nextPageToken");
    assert_eq!(models.len(), 2);
    // The id must be the dispatchable genai name.
    assert_eq!(models[0].id, "gemini::gemini-3.7-flash");
    assert_eq!(models[0].display_name, "Gemini 3.7 Flash");
    assert_eq!(models[0].provider, ProviderName::Gemini);
    assert_eq!(models[0].max_input_tokens, Some(1_000_000));
    assert_eq!(models[0].max_output_tokens, Some(64_000));
    assert_eq!(models[1].id, "gemini::gemini-3.5-flash");
}

#[tokio::test]
async fn gemini_fetch_sends_key_by_header_never_in_the_query() {
    let seen = Arc::new(std::sync::Mutex::new(Vec::<(String, String)>::new()));
    let handle = seen.clone();
    let body = gemini_page(
        &[(
            "gemini-3.7-flash",
            "Gemini 3.7 Flash",
            1_000_000,
            &["generateContent"],
        )],
        None,
    );
    let app = axum::Router::new().route(
        "/v1beta/models",
        axum::routing::get(
            move |req_headers: axum::http::HeaderMap,
                  axum::extract::RawQuery(q): axum::extract::RawQuery| {
                let body = body.clone();
                let handle = handle.clone();
                async move {
                    let key = req_headers
                        .get("x-goog-api-key")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("")
                        .to_string();
                    handle.lock().unwrap().push((key, q.unwrap_or_default()));
                    ([(header::CONTENT_TYPE, "application/json")], body)
                }
            },
        ),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    fetch_gemini_models(&format!("http://{addr}/v1beta/models"), "gk-secret")
        .await
        .unwrap();
    let seen = seen.lock().unwrap();
    assert_eq!(seen[0].0, "gk-secret", "key must ride the header");
    assert!(
        !seen[0].1.contains("gk-secret"),
        "key must never reach the query string (URLs leak into logs): {}",
        seen[0].1
    );
}

#[tokio::test]
async fn gemini_fetch_keeps_only_agent_capable_models() {
    let (url, _) = spawn_gemini_mock(vec![gemini_page(
        &[
            ("gemini-3.7-flash", "Flash", 1_000_000, &["generateContent"]),
            // Declare generateContent but are not chat models.
            (
                "gemini-3.1-flash-image",
                "Image",
                32_000,
                &["generateContent"],
            ),
            ("gemini-3.1-flash-tts", "TTS", 32_000, &["generateContent"]),
            (
                "gemini-2.5-computer-use-preview",
                "CU",
                32_000,
                &["generateContent"],
            ),
            // Embeddings never declare generateContent.
            ("gemini-embedding-001", "Embed", 32_000, &["embedContent"]),
            // Gemma 4 has native function calling; Gemma 3 does not.
            ("gemma-4-31b-it", "Gemma 4", 256_000, &["generateContent"]),
            ("gemma-3-27b-it", "Gemma 3", 128_000, &["generateContent"]),
            ("codegemma-7b-it", "CodeGemma", 8_000, &["generateContent"]),
            // Video generation — declares generateContent, rejects tools.
            ("gemini-omni-flash", "Omni", 32_000, &["generateContent"]),
        ],
        None,
    )])
    .await;

    let ids: Vec<String> = fetch_gemini_models(&url, "gk-test")
        .await
        .unwrap()
        .into_iter()
        .map(|m| m.id)
        .collect();
    assert_eq!(
        ids,
        vec!["gemini::gemini-3.7-flash", "gemini::gemma-4-31b-it"],
        "only tool-capable chat models survive the filter"
    );
}

#[tokio::test]
async fn gemini_fetch_skips_non_models_collections() {
    // `tunedModels/…` ids aren't dispatchable as plain model names.
    let body = serde_json::json!({
        "models": [
            {
                "name": "tunedModels/my-tune",
                "displayName": "My Tune",
                "inputTokenLimit": 1_000_000,
                "outputTokenLimit": 64_000,
                "supportedGenerationMethods": ["generateContent"],
            },
            {
                "name": "models/gemini-3.7-flash",
                "displayName": "Flash",
                "inputTokenLimit": 1_000_000,
                "outputTokenLimit": 64_000,
                "supportedGenerationMethods": ["generateContent"],
            },
        ]
    })
    .to_string();
    let (url, _) = spawn_gemini_mock(vec![body]).await;

    let ids: Vec<String> = fetch_gemini_models(&url, "gk-test")
        .await
        .unwrap()
        .into_iter()
        .map(|m| m.id)
        .collect();
    assert_eq!(ids, vec!["gemini::gemini-3.7-flash"]);
}

#[tokio::test]
async fn refresh_replaces_only_its_own_provider_slice() {
    let (url, _) = spawn_gemini_mock(vec![gemini_page(
        &[("gemini-3.7-flash", "Flash", 1_000_000, &["generateContent"])],
        None,
    )])
    .await;
    let pool = crate::common::test_pool().await;

    // An Anthropic row already discovered; a Gemini refresh must not evict it.
    let anthropic_row = discovered("claude-nova-1", Some(500_000));
    let store = Arc::new(std::sync::RwLock::new(vec![anthropic_row.clone()]));
    saturn::db::set_discovered_models(&pool, &vec![anthropic_row.clone()])
        .await
        .unwrap();
    let (events, _) = tokio::sync::broadcast::channel::<SystemEvent>(16);

    let changed = refresh_provider_models(
        &pool,
        ProviderName::Gemini,
        &url,
        "gk-test",
        &store,
        &events,
    )
    .await
    .unwrap();
    assert!(changed);

    let after = store.read().unwrap().clone();
    assert!(
        after.contains(&anthropic_row),
        "the sibling provider's rows must survive: {after:?}"
    );
    let fetched_row = after
        .iter()
        .find(|m| m.id == "gemini::gemini-3.7-flash")
        .expect("fetched row must land");
    // A mis-tagged provider makes the next refresh evict the wrong slice.
    assert_eq!(fetched_row.provider, ProviderName::Gemini);
    // Persistence must match the store, or a restart resurrects the old set.
    assert_eq!(
        saturn::db::get_discovered_models(&pool).await.unwrap(),
        after
    );
}

#[test]
fn discovery_covers_every_provider() {
    // A provider missing from any of the three lists is a silent no-op.
    let cfg = Config::default();
    for &p in saturn::model_discovery::DISCOVERY_PROVIDERS {
        assert!(
            saturn::model_discovery::supports_discovery(p),
            "{} must report supports_discovery",
            p.as_str()
        );
        assert!(
            saturn::model_discovery::discovery_url(&cfg, p).is_some(),
            "{} is in DISCOVERY_PROVIDERS but has no endpoint",
            p.as_str()
        );
    }
    // And nothing outside the list claims support.
    for &p in ProviderName::all() {
        assert_eq!(
            saturn::model_discovery::supports_discovery(p),
            saturn::model_discovery::discovery_url(&cfg, p).is_some(),
            "{} disagrees between supports_discovery and discovery_url",
            p.as_str()
        );
    }
}

#[tokio::test]
async fn concurrent_refreshes_of_two_providers_keep_both_slices() {
    // Two providers committing off one snapshot must not drop each other.
    let (a_url, _, _) = spawn_mock(vec![page(
        &[("claude-nova-1", "Claude Nova 1", 500_000)],
        false,
        "claude-nova-1",
    )])
    .await;
    let (g_url, _) = spawn_gemini_mock(vec![gemini_page(
        &[("gemini-3.7-flash", "Flash", 1_000_000, &["generateContent"])],
        None,
    )])
    .await;
    let pool = crate::common::test_pool().await;
    let store = Arc::new(std::sync::RwLock::new(Vec::new()));
    let (events, _) = tokio::sync::broadcast::channel::<SystemEvent>(16);

    let (a_changed, g_changed) = tokio::join!(
        refresh_provider_models(
            &pool,
            ProviderName::Anthropic,
            &a_url,
            "sk-ant-test",
            &store,
            &events
        ),
        refresh_provider_models(
            &pool,
            ProviderName::Gemini,
            &g_url,
            "gk-test",
            &store,
            &events
        ),
    );
    assert!(
        a_changed.unwrap() && g_changed.unwrap(),
        "both refreshes must land"
    );

    let after = store.read().unwrap().clone();
    assert!(
        after.iter().any(|m| m.provider == ProviderName::Anthropic),
        "anthropic slice lost to the concurrent gemini commit: {after:?}"
    );
    assert!(
        after.iter().any(|m| m.provider == ProviderName::Gemini),
        "gemini slice lost to the concurrent anthropic commit: {after:?}"
    );
    assert_eq!(
        saturn::db::get_discovered_models(&pool).await.unwrap(),
        after,
        "blob and store must agree after concurrent commits"
    );
}

#[tokio::test]
async fn empty_response_keeps_the_previous_slice_and_reports_failure() {
    // A 200 omitting `models` parses as an empty success; it must not wipe,
    // and a manual rerun must not read as "up to date".
    let (url, _) = spawn_gemini_mock(vec!["{}".to_string()]).await;
    let pool = crate::common::test_pool().await;
    let existing = DiscoveredModel {
        id: "gemini::gemini-3.7-flash".to_string(),
        display_name: "Flash".to_string(),
        provider: ProviderName::Gemini,
        max_input_tokens: Some(1_000_000),
        max_output_tokens: Some(64_000),
        supports_thinking: None,
    };
    let store = Arc::new(std::sync::RwLock::new(vec![existing.clone()]));
    saturn::db::set_discovered_models(&pool, &vec![existing.clone()])
        .await
        .unwrap();
    let (events, _) = tokio::sync::broadcast::channel::<SystemEvent>(16);

    let changed = refresh_provider_models(
        &pool,
        ProviderName::Gemini,
        &url,
        "gk-test",
        &store,
        &events,
    )
    .await;
    assert!(
        changed.is_err(),
        "an empty fetch over a non-empty slice must surface as a failure"
    );
    assert_eq!(*store.read().unwrap(), vec![existing]);
}

#[tokio::test]
async fn gemini_key_post_triggers_discovery_and_lists_the_models() {
    let (url, hits) = spawn_gemini_mock(vec![gemini_page(
        &[(
            "gemini-9-flash",
            "Gemini 9 Flash",
            1_000_000,
            &["generateContent"],
        )],
        None,
    )])
    .await;
    let mut cfg = Config::default();
    cfg.discovery.gemini_models_url = url.clone();
    let (app, _state) = crate::common::test_app_with_config_and_state(cfg).await;
    let cookie = crate::common::make_test_cookie(&app, "gemini-key-trigger")
        .await
        .unwrap();

    let resp = post_json(
        app.clone(),
        "/api/v1/provider-keys",
        &cookie,
        serde_json::json!({"provider": "gemini", "value": "gk-live"}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);

    // Refresh is fire-and-forget; poll until the discovered row shows up.
    let mut found = false;
    for _ in 0..50 {
        let resp = get(app.clone(), "/api/v1/models", &cookie).await;
        let body = crate::common::body_json(resp).await;
        found = body["models"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["id"] == "gemini::gemini-9-flash" && m["dispatchable"] == true);
        if found {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(40)).await;
    }
    assert!(hits.load(Ordering::SeqCst) >= 1, "key POST must fetch");
    assert!(found, "discovered Gemini model must reach GET /models");
}

fn openai_page(ids: &[&str]) -> String {
    let data: Vec<serde_json::Value> = ids
        .iter()
        .map(|id| serde_json::json!({"id": id, "object": "model", "owned_by": "openai"}))
        .collect();
    serde_json::json!({"object": "list", "data": data}).to_string()
}

/// Serves one OpenAI-shaped body, recording the auth header and raw query.
async fn spawn_openai_mock(
    body: String,
    status: StatusCode,
) -> (
    String,
    Arc<AtomicUsize>,
    Arc<std::sync::Mutex<Vec<(String, String)>>>,
) {
    let hits = Arc::new(AtomicUsize::new(0));
    let seen = Arc::new(std::sync::Mutex::new(Vec::<(String, String)>::new()));
    let hits_handle = hits.clone();
    let seen_handle = seen.clone();
    let app = axum::Router::new().route(
        "/v1/models",
        axum::routing::get(
            move |req_headers: axum::http::HeaderMap,
                  axum::extract::RawQuery(q): axum::extract::RawQuery| {
                let body = body.clone();
                let hits = hits_handle.clone();
                let seen = seen_handle.clone();
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    let auth = req_headers
                        .get(header::AUTHORIZATION)
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("")
                        .to_string();
                    seen.lock().unwrap().push((auth, q.unwrap_or_default()));
                    (status, [(header::CONTENT_TYPE, "application/json")], body)
                }
            },
        ),
    );
    (serve_mock(app).await, hits, seen)
}

#[tokio::test]
async fn openai_fetch_namespaces_ids_and_sends_bearer_auth_off_the_url() {
    // The duplicate id pins the in-fetch dedup guard.
    let (url, _, seen) =
        spawn_openai_mock(openai_page(&["gpt-5.2", "o3", "gpt-5.2"]), StatusCode::OK).await;

    let models = fetch_openai_models(&url, "sk-oa-secret").await.unwrap();
    assert_eq!(models.len(), 4, "each id gets one row per supported wire");
    // The id must be the dispatchable genai name; the endpoint returns bare
    // ids only, so no context metadata is seeded.
    assert_eq!(models[0].id, "openai::gpt-5.2");
    assert_eq!(models[0].display_name, "gpt-5.2");
    assert_eq!(models[0].provider, ProviderName::OpenAI);
    assert_eq!(models[0].max_input_tokens, None);
    assert_eq!(models[0].max_output_tokens, None);
    assert_eq!(models[1].id, "openai_resp::gpt-5.2");
    assert_eq!(models[2].id, "openai::o3");
    assert_eq!(models[3].id, "openai_resp::o3");

    let seen = seen.lock().unwrap();
    assert_eq!(seen[0].0, "Bearer sk-oa-secret", "key must ride the header");
    assert!(
        !seen[0].1.contains("sk-oa-secret"),
        "key must never reach the query string (URLs leak into logs): {}",
        seen[0].1
    );
}

#[tokio::test]
async fn openai_fetch_keeps_only_agent_capable_models() {
    let (url, _, _) = spawn_openai_mock(
        openai_page(&[
            "gpt-5.2",
            "gpt-4o-mini",
            "o3",
            // Non-chat lines that still appear in the list.
            "whisper-1",
            "tts-1-hd",
            "gpt-4o-mini-tts",
            "dall-e-3",
            "gpt-image-1",
            "text-embedding-3-large",
            "omni-moderation-latest",
            "gpt-4o-audio-preview",
            "gpt-4o-realtime-preview",
            "gpt-4o-transcribe",
            "gpt-4o-search-preview",
            "gpt-3.5-turbo-instruct",
            "davinci-002",
            "babbage-002",
            "computer-use-preview",
            "sora-2",
            // Chat wire unsupported: no tool calls / Responses-API-only.
            "chatgpt-4o-latest",
            "gpt-5-chat-latest",
            "codex-mini-latest",
            "gpt-5.1-codex",
            "o1-mini",
            "o1-preview",
            "o1-pro",
            "gpt-5-pro",
            "o3-deep-research",
        ]),
        StatusCode::OK,
    )
    .await;

    let ids: Vec<String> = fetch_openai_models(&url, "sk-oa-test")
        .await
        .unwrap()
        .into_iter()
        .map(|m| m.id)
        .collect();
    assert_eq!(
        ids,
        vec![
            "openai::gpt-5.2",
            "openai_resp::gpt-5.2",
            "openai::gpt-4o-mini",
            "openai_resp::gpt-4o-mini",
            "openai::o3",
            "openai_resp::o3",
            "openai_resp::gpt-5.1-codex",
        ],
        "Chat rows stay compatible while only documented families gain Responses rows"
    );
}

#[tokio::test]
async fn openai_responses_allowlist_has_conservative_family_boundaries() {
    let (url, _, _) = spawn_openai_mock(
        openai_page(&[
            "gpt-4.1-2025-04-14",
            "gpt-4o-2024-11-20",
            "o3-mini-2025-01-31",
            "o4-mini-2025-04-16",
            "gpt-5.3-codex",
            "gpt-3.5-turbo",
            "gpt-4-turbo",
            "o1",
            "o1-2024-12-17",
            "unknown-model",
            "ft:gpt-4o:org:model:id",
            "gpt-5-chat-latest",
            "codex-mini-latest",
        ]),
        StatusCode::OK,
    )
    .await;

    let ids: Vec<String> = fetch_openai_models(&url, "sk-oa-test")
        .await
        .unwrap()
        .into_iter()
        .map(|m| m.id)
        .collect();
    for eligible in [
        "openai_resp::gpt-4.1-2025-04-14",
        "openai_resp::gpt-4o-2024-11-20",
        "openai_resp::o3-mini-2025-01-31",
        "openai_resp::o4-mini-2025-04-16",
        "openai_resp::gpt-5.3-codex",
    ] {
        assert!(ids.iter().any(|id| id == eligible), "missing {eligible}");
    }
    for unproven in [
        "openai_resp::gpt-3.5-turbo",
        "openai_resp::gpt-4-turbo",
        "openai_resp::gpt-5-pro",
        "openai_resp::o1",
        "openai_resp::o1-2024-12-17",
        "openai_resp::unknown-model",
        "openai_resp::ft:gpt-4o:org:model:id",
        "openai_resp::gpt-5-chat-latest",
        "openai_resp::codex-mini-latest",
    ] {
        assert!(!ids.iter().any(|id| id == unproven), "admitted {unproven}");
    }
    for compatible in [
        "openai::gpt-3.5-turbo",
        "openai::gpt-4-turbo",
        "openai::o1",
        "openai::unknown-model",
        "openai::ft:gpt-4o:org:model:id",
    ] {
        assert!(
            ids.iter().any(|id| id == compatible),
            "dropped {compatible}"
        );
    }
}

#[tokio::test]
async fn discovered_openai_names_select_the_real_genai_wire_path() {
    use genai::resolver::{AuthData, Endpoint, ServiceTargetResolver};
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/responses"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": "resp_1",
            "status": "completed",
            "model": "gpt-5.2",
            "output": [{
                "type": "message",
                "role": "assistant",
                "content": [{"type": "output_text", "text": "ok"}],
            }],
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": "chatcmpl_1",
            "object": "chat.completion",
            "created": 1,
            "model": "gpt-5.2",
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": "ok"},
                "finish_reason": "stop",
            }],
        })))
        .mount(&server)
        .await;

    let endpoint = format!("{}/", server.uri());
    let resolver =
        ServiceTargetResolver::from_resolver_fn(move |mut target: genai::ServiceTarget| {
            target.endpoint = Endpoint::from_owned(endpoint.clone());
            target.auth = AuthData::from_single("test-key");
            Ok(target)
        });
    let client = genai::Client::builder()
        .with_service_target_resolver(resolver)
        .build()
        .expect("genai client builds");

    let (models_url, _, _) = spawn_openai_mock(openai_page(&["gpt-5.2"]), StatusCode::OK).await;
    let discovered = fetch_openai_models(&models_url, "sk-oa-test")
        .await
        .unwrap();
    for model in [
        discovered
            .iter()
            .find(|m| m.id == "openai_resp::gpt-5.2")
            .unwrap()
            .id
            .as_str(),
        discovered
            .iter()
            .find(|m| m.id == "openai::gpt-5.2")
            .unwrap()
            .id
            .as_str(),
        "openai::kimi-k3",
    ] {
        client
            .exec_chat(model, genai::chat::ChatRequest::from_user("hi"), None)
            .await
            .expect("mock OpenAI request should succeed");
    }

    let paths: Vec<String> = server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .map(|r| r.url.path().to_string())
        .collect();
    assert_eq!(
        paths,
        vec!["/responses", "/chat/completions", "/chat/completions"]
    );
}

#[tokio::test]
async fn openai_refresh_preserves_chat_pins_and_adds_responses_selection() {
    let (url, _, _) = spawn_openai_mock(openai_page(&["gpt-5.2"]), StatusCode::OK).await;
    let mut cfg = Config::default();
    cfg.discovery.openai_models_url = url;
    let (app, state) = crate::common::test_app_with_config_and_state(cfg).await;
    state
        .provider_keys
        .write()
        .unwrap()
        .set(ProviderName::OpenAI, "sk-oa-live".to_string());
    state
        .discovered_models
        .write()
        .unwrap()
        .push(DiscoveredModel {
            id: "openai::gpt-5.2".to_string(),
            display_name: "gpt-5.2".to_string(),
            provider: ProviderName::OpenAI,
            max_input_tokens: None,
            max_output_tokens: None,
            supports_thinking: None,
        });
    let cookie = crate::common::make_test_cookie(&app, "openai-pin-refresh")
        .await
        .unwrap();

    let created = post_json(
        app.clone(),
        "/api/v1/agents",
        &cookie,
        serde_json::json!({"title": "Pinned Chat", "model": "openai::gpt-5.2"}),
    )
    .await;
    assert_eq!(created.status(), StatusCode::CREATED);
    let agent_id = crate::common::body_json(created).await["id"]
        .as_str()
        .unwrap()
        .to_string();
    let tier = post_json(
        app.clone(),
        "/api/v1/settings/tier-models",
        &cookie,
        serde_json::json!({"normal": "openai::gpt-5.2"}),
    )
    .await;
    assert_eq!(tier.status(), StatusCode::NO_CONTENT);

    let refreshed = post_json(
        app.clone(),
        "/api/v1/provider-keys/openai/discover",
        &cookie,
        serde_json::json!({}),
    )
    .await;
    assert_eq!(refreshed.status(), StatusCode::OK);

    let models = crate::common::body_json(get(app.clone(), "/api/v1/models", &cookie).await).await;
    for id in ["openai::gpt-5.2", "openai_resp::gpt-5.2"] {
        let row = models["models"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["id"] == id)
            .unwrap_or_else(|| panic!("missing {id}"));
        assert_eq!(row["dispatchable"], true, "{id} must remain selectable");
        assert_eq!(row["provider"], "openai");
    }
    let agent = crate::common::body_json(
        get(app.clone(), &format!("/api/v1/agents/{agent_id}"), &cookie).await,
    )
    .await;
    assert_eq!(agent["model"], "openai::gpt-5.2");
    let tiers =
        crate::common::body_json(get(app, "/api/v1/settings/tier-models", &cookie).await).await;
    assert_eq!(tiers["normal"], "openai::gpt-5.2");
}

#[tokio::test]
async fn custom_responses_owner_suppresses_native_row_and_keeps_endpoint_and_auth() {
    use wiremock::matchers::{header as match_header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/responses"))
        .and(match_header("authorization", "Bearer sk-custom"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": "resp_custom",
            "status": "completed",
            "model": "gpt-5.3-codex",
            "output": [{
                "type": "message",
                "role": "assistant",
                "content": [{"type": "output_text", "text": "custom"}],
            }],
        })))
        .mount(&server)
        .await;

    let (app, state) = crate::common::test_app_with_config_and_state(Config::default()).await;
    state
        .provider_keys
        .write()
        .unwrap()
        .set(ProviderName::OpenAI, "sk-native".to_string());
    let provider_id = saturn::db::insert_custom_provider(
        &state.pool,
        &state.credential_key,
        "Custom Responses",
        &server.uri(),
        "openai_resp",
        Some("sk-custom"),
    )
    .await
    .unwrap();
    saturn::db::insert_custom_model(
        &state.pool,
        &provider_id,
        "gpt-5.3-codex",
        "Custom Codex",
        None,
    )
    .await
    .unwrap();
    let custom = saturn::db::list_custom_model_overrides(
        &state.pool,
        &state.credential_key,
        state.config.selfhost.codex_oauth,
    )
    .await
    .unwrap();
    saturn::config::overlay_custom_models(&mut state.models_overrides.write().unwrap(), custom);
    *state.discovered_models.write().unwrap() = vec![DiscoveredModel {
        id: "openai_resp::gpt-5.3-codex".to_string(),
        display_name: "gpt-5.3-codex".to_string(),
        provider: ProviderName::OpenAI,
        max_input_tokens: None,
        max_output_tokens: None,
        supports_thinking: None,
    }];
    let cookie = crate::common::make_test_cookie(&app, "custom-responses-owner")
        .await
        .unwrap();

    let created = post_json(
        app.clone(),
        "/api/v1/agents",
        &cookie,
        serde_json::json!({
            "title": "Custom-owned pin",
            "model": "openai_resp::gpt-5.3-codex"
        }),
    )
    .await;
    assert_eq!(created.status(), StatusCode::CREATED);
    let agent_id = crate::common::body_json(created).await["id"]
        .as_str()
        .unwrap()
        .to_string();

    let body = crate::common::body_json(get(app.clone(), "/api/v1/models", &cookie).await).await;
    let matching: Vec<_> = body["models"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["genai_name"] == "openai_resp::gpt-5.3-codex")
        .collect();
    assert_eq!(matching.len(), 1);
    assert_eq!(matching[0]["source"], "custom");
    assert_eq!(matching[0]["provider"], "custom");
    assert_eq!(matching[0]["dispatchable"], true);

    let client =
        saturn::config::build_client(state.models_overrides.clone(), state.provider_keys.clone());
    let response = client
        .exec_chat(
            "openai_resp::gpt-5.3-codex",
            genai::chat::ChatRequest::from_user("hi"),
            None,
        )
        .await
        .expect("the custom owner must keep endpoint and auth");
    assert_eq!(response.first_text(), Some("custom"));
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].url.path(), "/responses");

    let agent =
        crate::common::body_json(get(app, &format!("/api/v1/agents/{agent_id}"), &cookie).await)
            .await;
    assert_eq!(agent["model"], "openai_resp::gpt-5.3-codex");
}

#[tokio::test]
async fn disabled_managed_owner_suppresses_native_row_and_keeps_deny() {
    let mut cfg = Config::default();
    cfg.selfhost.codex_oauth = false;
    let (app, state) = crate::common::test_app_with_config_and_state(cfg).await;
    state
        .provider_keys
        .write()
        .unwrap()
        .set(ProviderName::OpenAI, "sk-native".to_string());
    let provider_id = saturn::db::insert_custom_provider(
        &state.pool,
        &state.credential_key,
        "Managed Codex",
        "https://managed.example/backend/",
        "openai_resp",
        Some("oauth-token"),
    )
    .await
    .unwrap();
    sqlx::query("UPDATE custom_providers SET managed_by = 'codex' WHERE id = ?")
        .bind(&provider_id)
        .execute(&state.pool)
        .await
        .unwrap();
    saturn::db::insert_custom_model(
        &state.pool,
        &provider_id,
        "gpt-5.3-codex",
        "Managed Codex",
        None,
    )
    .await
    .unwrap();
    let withheld = saturn::db::list_custom_model_overrides(
        &state.pool,
        &state.credential_key,
        state.config.selfhost.codex_oauth,
    )
    .await
    .unwrap();
    saturn::config::overlay_custom_models(&mut state.models_overrides.write().unwrap(), withheld);
    *state.discovered_models.write().unwrap() = vec![DiscoveredModel {
        id: "openai_resp::gpt-5.3-codex".to_string(),
        display_name: "gpt-5.3-codex".to_string(),
        provider: ProviderName::OpenAI,
        max_input_tokens: None,
        max_output_tokens: None,
        supports_thinking: None,
    }];
    let cookie = crate::common::make_test_cookie(&app, "managed-responses-owner")
        .await
        .unwrap();

    let body = crate::common::body_json(get(app, "/api/v1/models", &cookie).await).await;
    assert!(
        body["models"]
            .as_array()
            .unwrap()
            .iter()
            .all(|m| m["genai_name"] != "openai_resp::gpt-5.3-codex"),
        "a withheld owner must not become a native, dispatchable model"
    );
    let resolver = saturn::config::build_service_target_resolver(
        state.models_overrides.clone(),
        state.provider_keys.clone(),
    );
    let original_endpoint = "https://api.openai.example/v1/";
    let target = genai::ServiceTarget {
        endpoint: genai::resolver::Endpoint::from_static(original_endpoint),
        auth: genai::resolver::AuthData::from_single("genai-default"),
        model: genai::ModelIden::new(
            genai::adapter::AdapterKind::OpenAIResp,
            "openai_resp::gpt-5.3-codex",
        ),
    };
    let resolved = match resolver {
        genai::resolver::ServiceTargetResolver::ResolverFn(fun) => fun.exec_fn(target).unwrap(),
        genai::resolver::ServiceTargetResolver::ResolverAsyncFn(_) => {
            panic!("Saturn installs the synchronous resolver")
        }
    };
    assert_eq!(resolved.endpoint.base_url(), original_endpoint);
    assert!(matches!(resolved.auth, genai::resolver::AuthData::None));
}

#[tokio::test]
async fn openai_fetch_fails_on_malformed_body() {
    let (url, _, _) = spawn_openai_mock("{ not json".to_string(), StatusCode::OK).await;
    assert!(fetch_openai_models(&url, "sk-oa-test").await.is_err());
}

#[tokio::test]
async fn openai_key_post_triggers_discovery_and_lists_the_models() {
    let (url, hits, _) = spawn_openai_mock(openai_page(&["gpt-5.2"]), StatusCode::OK).await;
    let mut cfg = Config::default();
    cfg.discovery.openai_models_url = url;
    let (app, _state) = crate::common::test_app_with_config_and_state(cfg).await;
    let cookie = crate::common::make_test_cookie(&app, "openai-key-trigger")
        .await
        .unwrap();

    let resp = post_json(
        app.clone(),
        "/api/v1/provider-keys",
        &cookie,
        serde_json::json!({"provider": "openai", "value": "sk-oa-live"}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);

    // Refresh is fire-and-forget; poll until the discovered row shows up.
    let mut found = false;
    for _ in 0..50 {
        let resp = get(app.clone(), "/api/v1/models", &cookie).await;
        let body = crate::common::body_json(resp).await;
        found = body["models"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["id"] == "openai::gpt-5.2" && m["dispatchable"] == true);
        if found {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(40)).await;
    }
    assert!(hits.load(Ordering::SeqCst) >= 1, "key POST must fetch");
    assert!(found, "discovered OpenAI model must reach GET /models");
}

#[tokio::test]
async fn discover_endpoint_refreshes_synchronously_and_reports_change() {
    let (url, hits, _) = spawn_openai_mock(openai_page(&["gpt-5.2"]), StatusCode::OK).await;
    let mut cfg = Config::default();
    cfg.discovery.openai_models_url = url;
    let (app, state) = crate::common::test_app_with_config_and_state(cfg).await;
    let cookie = crate::common::make_test_cookie(&app, "discover-endpoint")
        .await
        .unwrap();
    // Key set directly in state, so no background refresh races the endpoint.
    state
        .provider_keys
        .write()
        .unwrap()
        .set(ProviderName::OpenAI, "sk-oa-live".to_string());

    let resp = post_json(
        app.clone(),
        "/api/v1/provider-keys/openai/discover",
        &cookie,
        serde_json::json!({}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    let body = crate::common::body_json(resp).await;
    assert_eq!(body["changed"], true);
    assert_eq!(hits.load(Ordering::SeqCst), 1);

    // Synchronous: the discovered row is visible immediately, no polling.
    let body = crate::common::body_json(get(app.clone(), "/api/v1/models", &cookie).await).await;
    assert!(body["models"]
        .as_array()
        .unwrap()
        .iter()
        .any(|m| m["id"] == "openai::gpt-5.2"
            && m["source"] == "discovered"
            && m["dispatchable"] == true));

    // Identical rerun reports no change.
    let resp = post_json(
        app,
        "/api/v1/provider-keys/openai/discover",
        &cookie,
        serde_json::json!({}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    let body = crate::common::body_json(resp).await;
    assert_eq!(body["changed"], false);
}

#[tokio::test]
async fn discover_endpoint_rejects_non_discovery_and_unknown_providers() {
    let (app, state) = crate::common::test_app_with_config_and_state(Config::default()).await;
    let cookie = crate::common::make_test_cookie(&app, "discover-reject")
        .await
        .unwrap();
    state
        .provider_keys
        .write()
        .unwrap()
        .set(ProviderName::Groq, "gq-test".to_string());

    let resp = post_json(
        app.clone(),
        "/api/v1/provider-keys/groq/discover",
        &cookie,
        serde_json::json!({}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let body = crate::common::body_json(resp).await;
    assert_eq!(body["code"], "discovery_unsupported");

    let resp = post_json(
        app,
        "/api/v1/provider-keys/frobnicator/discover",
        &cookie,
        serde_json::json!({}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let body = crate::common::body_json(resp).await;
    assert_eq!(body["code"], "invalid_provider");
}

#[tokio::test]
async fn discover_endpoint_requires_a_stored_key() {
    let (app, _state) = crate::common::test_app_with_config_and_state(Config::default()).await;
    let cookie = crate::common::make_test_cookie(&app, "discover-no-key")
        .await
        .unwrap();

    // 404 (not 400) for every discovery provider pins their eligibility too.
    for provider in ["anthropic", "gemini", "openai", "deepseek"] {
        let resp = post_json(
            app.clone(),
            &format!("/api/v1/provider-keys/{provider}/discover"),
            &cookie,
            serde_json::json!({}),
        )
        .await;
        assert_eq!(
            resp.status(),
            StatusCode::NOT_FOUND,
            "{provider} without a key must 404"
        );
    }
}

#[tokio::test]
async fn discover_endpoint_surfaces_upstream_failure() {
    let (url, _, _) = spawn_openai_mock("{}".to_string(), StatusCode::INTERNAL_SERVER_ERROR).await;
    let mut cfg = Config::default();
    cfg.discovery.openai_models_url = url;
    let (app, state) = crate::common::test_app_with_config_and_state(cfg).await;
    let cookie = crate::common::make_test_cookie(&app, "discover-upstream-fail")
        .await
        .unwrap();
    state
        .provider_keys
        .write()
        .unwrap()
        .set(ProviderName::OpenAI, "sk-oa-bad".to_string());

    let resp = post_json(
        app,
        "/api/v1/provider-keys/openai/discover",
        &cookie,
        serde_json::json!({}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::BAD_GATEWAY);
    let body = crate::common::body_json(resp).await;
    assert_eq!(body["code"], "discovery_failed");
}

#[tokio::test]
async fn legacy_blob_without_provider_reads_back_as_anthropic() {
    let pool = crate::common::test_pool().await;
    // Exactly what pre-multi-provider Saturn persisted: no `provider` field.
    let legacy = serde_json::json!([{
        "id": "claude-nova-1",
        "display_name": "Claude Nova 1",
        "max_input_tokens": 500_000,
    }])
    .to_string();
    saturn::db::set_setting(&pool, saturn::db::DISCOVERED_MODELS_KEY, &legacy)
        .await
        .unwrap();

    let models = saturn::db::get_discovered_models(&pool).await.unwrap();
    assert_eq!(models.len(), 1, "legacy blob must still deserialize");
    assert_eq!(models[0].provider, ProviderName::Anthropic);
}

/// DeepSeek Models API page: OpenAI-shaped (`object: "list"`), unpaginated.
fn deepseek_page(ids: &[&str]) -> String {
    let data: Vec<serde_json::Value> = ids
        .iter()
        .map(|id| {
            serde_json::json!({
                "id": id,
                "object": "model",
                "created": 1_700_000_000,
                "owned_by": "deepseek",
            })
        })
        .collect();
    serde_json::json!({ "object": "list", "data": data }).to_string()
}

#[tokio::test]
async fn deepseek_fetch_namespaces_ids_in_a_single_request() {
    // `spawn_mock` serves `/v1/models`, the same path the default URL uses.
    let (url, hits, _) =
        spawn_mock(vec![deepseek_page(&["deepseek-chat", "deepseek-reasoner"])]).await;

    let models = fetch_deepseek_models(&url, "sk-ds-test").await.unwrap();
    assert_eq!(
        hits.load(Ordering::SeqCst),
        1,
        "OpenAI-shaped list is unpaginated — one request is the whole list"
    );
    assert_eq!(models.len(), 2);
    // The id must be the dispatchable genai name.
    assert_eq!(models[0].id, "deepseek::deepseek-chat");
    assert_eq!(models[0].display_name, "deepseek-chat");
    assert_eq!(models[0].provider, ProviderName::DeepSeek);
    // DeepSeek's list exposes no token limits; context config falls back to
    // the global `[context]` section rather than a fabricated window.
    assert_eq!(models[0].max_input_tokens, None);
    assert_eq!(models[0].max_output_tokens, None);
    assert_eq!(models[1].id, "deepseek::deepseek-reasoner");
}

#[tokio::test]
async fn deepseek_fetch_sends_bearer_token_never_in_the_query() {
    let seen = Arc::new(std::sync::Mutex::new(Vec::<(String, String)>::new()));
    let handle = seen.clone();
    let body = deepseek_page(&["deepseek-chat"]);
    let app = axum::Router::new().route(
        "/v1/models",
        axum::routing::get(
            move |req_headers: axum::http::HeaderMap,
                  axum::extract::RawQuery(q): axum::extract::RawQuery| {
                let body = body.clone();
                let handle = handle.clone();
                async move {
                    let auth = req_headers
                        .get(header::AUTHORIZATION)
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("")
                        .to_string();
                    handle.lock().unwrap().push((auth, q.unwrap_or_default()));
                    ([(header::CONTENT_TYPE, "application/json")], body)
                }
            },
        ),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    fetch_deepseek_models(&format!("http://{addr}/v1/models"), "sk-ds-secret")
        .await
        .unwrap();
    let seen = seen.lock().unwrap();
    assert_eq!(
        seen[0].0, "Bearer sk-ds-secret",
        "key must ride the Authorization header"
    );
    assert!(
        !seen[0].1.contains("sk-ds-secret"),
        "key must never reach the query string (URLs leak into logs): {}",
        seen[0].1
    );
}

#[tokio::test]
async fn deepseek_failure_is_single_request_secret_safe_and_keeps_previous_catalog() {
    let api_key = "sk-ds-must-not-leak";
    // DeepSeek is OpenAI-shaped, so the current-main helper is the exact wire
    // fixture we need. Include the key in the body to prove status errors do
    // not reflect an upstream body into logs or the public error.
    let (url, hits, seen) = spawn_openai_mock(
        serde_json::json!({"error": api_key}).to_string(),
        StatusCode::BAD_GATEWAY,
    )
    .await;
    let pool = crate::common::test_pool().await;
    let previous = vec![DiscoveredModel {
        id: "deepseek::deepseek-old".to_string(),
        display_name: "deepseek-old".to_string(),
        provider: ProviderName::DeepSeek,
        max_input_tokens: None,
        max_output_tokens: None,
        supports_thinking: None,
    }];
    saturn::db::set_discovered_models(&pool, &previous)
        .await
        .unwrap();
    let store = Arc::new(std::sync::RwLock::new(previous.clone()));
    let (events, _) = tokio::sync::broadcast::channel::<SystemEvent>(16);
    let mut rx = events.subscribe();

    let error = refresh_provider_models(
        &pool,
        ProviderName::DeepSeek,
        &url,
        api_key,
        &store,
        &events,
    )
    .await
    .expect_err("upstream failure must surface");

    assert_eq!(hits.load(Ordering::SeqCst), 1, "failure is not retried");
    assert_eq!(error, "models API returned 502 Bad Gateway");
    assert!(!error.contains(api_key), "API key leaked in error: {error}");
    {
        let seen = seen.lock().unwrap();
        assert_eq!(seen[0].0, format!("Bearer {api_key}"));
        assert!(!seen[0].1.contains(api_key), "API key leaked in URL query");
    }
    assert_eq!(*store.read().unwrap(), previous);
    assert_eq!(
        saturn::db::get_discovered_models(&pool).await.unwrap(),
        previous
    );
    assert!(rx.try_recv().is_err(), "failed refresh must not emit");
}

#[tokio::test]
async fn post_deepseek_key_triggers_background_refresh() {
    let (url, hits, _) =
        spawn_mock(vec![deepseek_page(&["deepseek-nova", "deepseek-flash"])]).await;
    let mut cfg = Config::default();
    cfg.discovery.deepseek_models_url = url;
    let (app, state) = crate::common::test_app_with_config_and_state(cfg).await;
    let cookie = crate::common::make_test_cookie(&app, "deepseek-key-trigger")
        .await
        .unwrap();

    let resp = post_json(
        app.clone(),
        "/api/v1/provider-keys",
        &cookie,
        serde_json::json!({"provider": "deepseek", "value": "sk-ds-live"}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);

    // Refresh is fire-and-forget; poll until the discovered row shows up.
    let mut found = false;
    for _ in 0..50 {
        let resp = get(app.clone(), "/api/v1/models", &cookie).await;
        let body = crate::common::body_json(resp).await;
        found = body["models"].as_array().unwrap().iter().any(|m| {
            m["id"] == "deepseek::deepseek-nova"
                && m["source"] == "discovered"
                && m["dispatchable"] == true
        });
        if found {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(40)).await;
    }
    assert!(hits.load(Ordering::SeqCst) >= 1, "key POST must fetch");
    assert!(found, "discovered DeepSeek model must reach GET /models");

    // A discovered id that is already represented by a builtin genai name
    // enriches that row rather than adding a second picker entry.
    let body = crate::common::body_json(get(app, "/api/v1/models", &cookie).await).await;
    let models = body["models"].as_array().unwrap();
    let builtin_rows: Vec<_> = models
        .iter()
        .filter(|m| m["id"] == "deepseek-flash")
        .collect();
    assert_eq!(builtin_rows.len(), 1);
    assert_eq!(builtin_rows[0]["source"], "builtin");
    assert!(!models.iter().any(|m| m["id"] == "deepseek::deepseek-flash"));

    // Refresh persisted both wire rows for the next process start.
    let persisted = saturn::db::get_discovered_models(&state.pool)
        .await
        .unwrap();
    assert!(persisted.iter().any(|m| m.id == "deepseek::deepseek-nova"));
    assert!(persisted.iter().any(|m| m.id == "deepseek::deepseek-flash"));
}

#[tokio::test]
async fn refresh_records_discovery_time_new_marks_and_seen_ids() {
    let (url, _, _) = spawn_mock(vec![page(
        &[
            ("claude-nova-1", "Claude Nova 1", 500_000),
            ("claude-old", "Claude Old", 200_000),
        ],
        false,
        "claude-old",
    )])
    .await;
    let pool = crate::common::test_pool().await;
    let previous = vec![
        discovered("claude-old", Some(200_000)),
        discovered("claude-gone", Some(100_000)),
        discovered("claude-haiku-4-5-20251001", Some(200_000)),
    ];
    let store = Arc::new(std::sync::RwLock::new(previous));
    let (events, _) = tokio::sync::broadcast::channel::<SystemEvent>(16);
    for _ in 0..2 {
        refresh_provider_models(
            &pool,
            ProviderName::Anthropic,
            &url,
            "sk-ant-test",
            &store,
            &events,
        )
        .await
        .unwrap();
    }
    let meta = saturn::db::get_discovery_meta(&pool).await.unwrap();
    let meta = &meta["anthropic"];
    assert!(meta.discovered_at > 0);
    assert_eq!(
        meta.new_models,
        ["claude-nova-1"],
        "unchanged rerun keeps marks"
    );
    assert_eq!(
        meta.retired(&["claude-nova-1".into(), "claude-old".into()]),
        ["claude-haiku-4-5-20251001"],
        "only unlisted ids a built-in row names stay remembered"
    );
}

#[tokio::test]
async fn provider_catalog_flags_models_and_hiding_filters_get_models() {
    let (app, state) = crate::common::test_app_with_config_and_state(Config::default()).await;
    let cookie = crate::common::make_test_cookie(&app, "catalog")
        .await
        .unwrap();
    state
        .provider_keys
        .write()
        .unwrap()
        .set(ProviderName::Anthropic, "sk-ant-test".to_string());
    *state.discovered_models.write().unwrap() = vec![
        discovered("claude-nova-1", Some(500_000)),
        discovered("claude-opus-4-8", Some(300_000)),
    ];
    let unlisted = saturn::config::BUILTIN_MODELS
        .iter()
        .find(|m| m.provider == ProviderName::Anthropic && m.id != "claude-opus-4-8")
        .unwrap()
        .id;
    let mut meta = saturn::db::DiscoveryMetaMap::new();
    meta.insert(
        "anthropic".into(),
        saturn::model_discovery::DiscoveryMeta {
            discovered_at: 1_700_000_000,
            new_models: vec!["claude-nova-1".into()],
            seen: vec!["claude-nova-1".into(), unlisted.into()],
            ..Default::default()
        },
    );
    saturn::db::set_discovery_meta(&state.pool, &meta)
        .await
        .unwrap();
    const CATALOG: &str = "/api/v1/provider-keys/anthropic/models";

    let body = crate::common::body_json(get(app.clone(), CATALOG, &cookie).await).await;
    assert_eq!(body["discovered_at"], 1_700_000_000);
    assert_eq!(body["discovery"], true);
    let row = |body: &serde_json::Value, id: &str| {
        body["models"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["id"] == id)
            .cloned()
            .unwrap_or_else(|| panic!("{id} missing"))
    };
    let nova = row(&body, "claude-nova-1");
    assert_eq!(
        (
            nova["listed"].clone(),
            nova["new"].clone(),
            nova["hidden"].clone()
        ),
        (true.into(), true.into(), false.into())
    );
    let opus = row(&body, "claude-opus-4-8");
    assert_eq!(
        (opus["listed"].clone(), opus["new"].clone()),
        (true.into(), false.into())
    );
    let old = row(&body, unlisted);
    assert_eq!(
        (old["listed"].clone(), old["retired"].clone()),
        (false.into(), true.into())
    );
    assert!(body["models"]
        .as_array()
        .unwrap()
        .iter()
        .all(|m| m["id"] != "kimi-k2.6"));

    let resp = put_json(
        app.clone(),
        CATALOG,
        &cookie,
        serde_json::json!({"hide": ["claude-nova-1", "claude-opus-4-8"]}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        row(&crate::common::body_json(resp).await, "claude-nova-1")["hidden"],
        true
    );
    state.tiers.write().unwrap().cheap_alias = "claude-opus-4-8".into();
    let listed = crate::common::body_json(get(app.clone(), "/api/v1/models", &cookie).await).await;
    let ids: Vec<&str> = listed["models"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|m| m["id"].as_str())
        .collect();
    assert!(
        !ids.contains(&"claude-nova-1"),
        "hidden model must leave pickers"
    );
    assert!(
        ids.contains(&"claude-opus-4-8"),
        "a tier's hidden model stays listed"
    );

    let resp = put_json(
        app.clone(),
        CATALOG,
        &cookie,
        serde_json::json!({"hide": ["kimi-k2.6"]}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let resp = put_json(
        app.clone(),
        CATALOG,
        &cookie,
        serde_json::json!({"hide": ["claude-nova-1"], "show": ["claude-nova-1"]}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

    put_json(
        app.clone(),
        CATALOG,
        &cookie,
        serde_json::json!({"show": ["claude-nova-1"]}),
    )
    .await;
    let listed = crate::common::body_json(get(app, "/api/v1/models", &cookie).await).await;
    assert!(listed["models"]
        .as_array()
        .unwrap()
        .iter()
        .any(|m| m["id"] == "claude-nova-1"));
}

#[tokio::test]
async fn hiding_keeps_unlisted_hidden_ids_caps_edits_and_stays_dispatchable() {
    let (app, state) = crate::common::test_app_with_config_and_state(Config::default()).await;
    let cookie = crate::common::make_test_cookie(&app, "hide").await.unwrap();
    state
        .provider_keys
        .write()
        .unwrap()
        .set(ProviderName::Anthropic, "sk-ant-test".to_string());
    let mut hidden = saturn::db::HiddenModels::new();
    hidden.insert("anthropic".into(), vec!["claude-stale".into()]);
    saturn::db::set_hidden_models(&state.pool, &hidden)
        .await
        .unwrap();
    const CATALOG: &str = "/api/v1/provider-keys/anthropic/models";

    let resp = put_json(
        app.clone(),
        CATALOG,
        &cookie,
        serde_json::json!({"hide": ["claude-opus-4-8", "claude-opus-4-8"]}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    let stored = saturn::db::get_hidden_models(&state.pool).await.unwrap();
    assert_eq!(
        stored["anthropic"],
        ["claude-stale", "claude-opus-4-8"],
        "a save keeps hidden ids the catalog no longer lists, deduplicated"
    );

    let resolved = state.config.resolve_model("claude-opus-4-8");
    let overrides = state.models_overrides.read().unwrap().clone();
    assert!(
        saturn::executor::check_provider_key_required(&resolved, &state.provider_keys, &overrides)
            .is_none(),
        "a hidden model stays dispatchable for pinned agents and tiers"
    );

    let many: Vec<String> = (0..5_001).map(|n| format!("m{n}")).collect();
    let resp = put_json(app, CATALOG, &cookie, serde_json::json!({"show": many})).await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn tier_heal_never_repoints_onto_a_hidden_model() {
    let (_app, state) = crate::common::test_app_with_config_and_state(Config::default()).await;
    state
        .provider_keys
        .write()
        .unwrap()
        .set(ProviderName::Anthropic, "sk-ant-test".to_string());
    saturn::db::set_setting(&state.pool, saturn::db::TIER_KEY_CHEAP, "kimi-k2.6")
        .await
        .unwrap();
    let mut hidden = saturn::db::HiddenModels::new();
    hidden.insert("anthropic".into(), vec!["claude-haiku-4-5".into()]);
    saturn::db::set_hidden_models(&state.pool, &hidden)
        .await
        .unwrap();
    saturn::api::heal_broken_tiers(&state).await;
    let cheap = saturn::db::get_setting(&state.pool, saturn::db::TIER_KEY_CHEAP)
        .await
        .unwrap()
        .unwrap();
    assert_ne!(cheap, "kimi-k2.6", "the broken tier healed");
    assert_ne!(cheap, "claude-haiku-4-5", "but not onto the hidden model");
}

#[tokio::test]
async fn builtin_discovery_reports_reach_media_decisions() {
    // platform.claude.com list-models: capabilities.{image,pdf}_input.supported.
    let anthropic = serde_json::json!({"data": [
        {"id": "claude-opus-4-8", "display_name": "Claude Opus 4.8",
         "capabilities": {"image_input": {"supported": false},
                          "pdf_input": {"supported": true}}},
        {"id": "claude-quiet-1", "display_name": "Claude Quiet 1", "capabilities": null},
    ], "has_more": false, "last_id": "claude-quiet-1"});
    let (url, _, _) = spawn_mock(vec![anthropic.to_string()]).await;
    let pool = crate::common::test_pool().await;
    let store = Arc::new(std::sync::RwLock::new(Vec::new()));
    let (events, _) = tokio::sync::broadcast::channel::<SystemEvent>(16);
    refresh_provider_models(
        &pool,
        ProviderName::Anthropic,
        &url,
        "sk-ant-test",
        &store,
        &events,
    )
    .await
    .unwrap();

    // api-docs.deepseek.com list-models: data[].input_modalities.
    let deepseek = serde_json::json!({"object": "list", "data": [
        {"id": "deepseek-v4-pro", "object": "model", "owned_by": "deepseek",
         "input_modalities": ["text", "image"], "output_modalities": ["text"]},
    ]});
    let (ds_url, _, _) = spawn_mock(vec![deepseek.to_string()]).await;
    refresh_provider_models(
        &pool,
        ProviderName::DeepSeek,
        &ds_url,
        "sk-ds-test",
        &store,
        &events,
    )
    .await
    .unwrap();

    let mut config = Config::default();
    config.discovery.anthropic_models_url = url.clone();
    config.discovery.deepseek_models_url = ds_url.clone();
    let inputs = saturn::config::MediaInputs::load(&pool, &config)
        .await
        .unwrap();
    // The real map: namespaced built-ins such as deepseek::* own entries.
    let map = saturn::config::build_models_overrides(&config.merged_models());
    assert!(map.contains_key("deepseek::deepseek-v4-pro"));
    let opus = inputs.target(&map, "claude-opus-4-8");
    assert!(!saturn::media_capabilities::supports_images(opus));
    assert!(saturn::media_capabilities::supports_native(
        opus,
        "application/pdf"
    ));
    assert!(inputs.target(&map, "claude-quiet-1").reported.is_unset());
    let pro = inputs.target(&map, "deepseek::deepseek-v4-pro");
    assert!(saturn::media_capabilities::supports_images(pro));
    assert_eq!(
        saturn::media_capabilities::effective_modalities(pro)[0].source,
        saturn::media_capabilities::ModalitySource::Discovered
    );
    assert!(
        !saturn::media_capabilities::supports_images("deepseek::deepseek-v4-pro"),
        "the built-in table alone references images for this model"
    );

    config.discovery.deepseek_models_url = "https://elsewhere.invalid/v1/models".into();
    let moved = saturn::config::MediaInputs::load(&pool, &config)
        .await
        .unwrap();
    let pro = moved.target(&map, "deepseek::deepseek-v4-pro");
    assert!(pro.reported.is_unset(), "a report binds to its listing URL");
}
