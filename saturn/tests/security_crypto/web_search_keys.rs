//! Web-search provider settings behavioral tests: encrypted `web_search.`-
//! prefixed keys disjoint from BYOK, session-gated no-echo API, selection
//! precedence (stored → config `provider` → first keyed, each gated on a
//! key, so deletes fall back), and DB-key-over-config-key precedence.

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use saturn::config::Config;
use saturn::db::{self, SYSTEM_USER_ID};
use saturn::events::SystemEvent;
use saturn::tools::web_search::resolve::resolve;
use saturn::tools::web_search::types::SearchProvider;
use tower::ServiceExt;

fn post_key(cookie: &str, provider: &str, value: &str) -> Request<Body> {
    Request::builder()
        .method(Method::POST)
        .uri("/api/v1/web-search/keys")
        .header("Cookie", cookie)
        .header("content-type", "application/json")
        .body(Body::from(format!(
            r#"{{"provider":"{}","value":"{}"}}"#,
            provider, value
        )))
        .unwrap()
}

fn select_provider(cookie: &str, provider: &str) -> Request<Body> {
    Request::builder()
        .method(Method::POST)
        .uri("/api/v1/web-search/provider")
        .header("Cookie", cookie)
        .header("content-type", "application/json")
        .body(Body::from(format!(r#"{{"provider":"{}"}}"#, provider)))
        .unwrap()
}

fn get_status(cookie: &str) -> Request<Body> {
    Request::builder()
        .method(Method::GET)
        .uri("/api/v1/web-search")
        .header("Cookie", cookie)
        .body(Body::empty())
        .unwrap()
}

fn delete_key(cookie: &str, provider: &str) -> Request<Body> {
    Request::builder()
        .method(Method::DELETE)
        .uri(format!("/api/v1/web-search/keys/{}", provider))
        .header("Cookie", cookie)
        .body(Body::empty())
        .unwrap()
}

#[test]
fn search_provider_round_trips_and_rejects_unknown() {
    for p in SearchProvider::all() {
        assert_eq!(p.as_str().parse::<SearchProvider>().unwrap(), *p);
    }
    assert!("bogus".parse::<SearchProvider>().is_err());
    assert!("Tavily".parse::<SearchProvider>().is_err()); // case-sensitive
}

#[tokio::test]
async fn db_round_trip_and_delete() {
    let pool = crate::common::test_pool().await;
    let key = crate::common::test_credential_key();
    db::upsert_system_web_search_key(&pool, &key, SearchProvider::Tavily, "tvly-1")
        .await
        .unwrap();
    db::upsert_system_web_search_key(&pool, &key, SearchProvider::Tavily, "tvly-2")
        .await
        .unwrap();
    let keys = db::get_system_web_search_keys(&pool, &key).await.unwrap();
    assert_eq!(
        keys.iter()
            .find(|(p, _)| *p == SearchProvider::Tavily)
            .and_then(|(_, k)| k.plaintext.as_deref()),
        Some("tvly-2"),
        "upsert must replace, not duplicate"
    );
    let row_count: (i64,) =
        sqlx::query_as("SELECT COUNT(*) FROM credentials WHERE owner_user_id = ? AND name = ?")
            .bind(SYSTEM_USER_ID)
            .bind("web_search.tavily")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(row_count.0, 1);

    assert!(
        db::delete_system_web_search_key(&pool, SearchProvider::Tavily)
            .await
            .unwrap()
    );
    assert!(
        !db::delete_system_web_search_key(&pool, SearchProvider::Tavily)
            .await
            .unwrap(),
        "second delete must be an idempotent miss"
    );
}

#[tokio::test]
async fn key_namespaces_are_disjoint() {
    let pool = crate::common::test_pool().await;
    let key = crate::common::test_credential_key();
    db::upsert_system_web_search_key(&pool, &key, SearchProvider::Exa, "exa-k")
        .await
        .unwrap();
    db::upsert_system_provider_key(
        &pool,
        &key,
        saturn::provider_keys::ProviderName::Anthropic,
        "sk-ant",
    )
    .await
    .unwrap();

    let llm = db::get_system_provider_keys(&pool, &key).await.unwrap();
    assert!(
        llm.get(saturn::provider_keys::ProviderName::Anthropic) == Some("sk-ant"),
        "LLM loader must still see its own keys"
    );
    // The web_search.exa row must not surface anywhere in the LLM summary.
    assert!(llm.status_summary().values().filter(|set| **set).count() == 1);

    let search = db::get_system_web_search_keys(&pool, &key).await.unwrap();
    assert_eq!(
        search
            .iter()
            .find(|(p, _)| *p == SearchProvider::Exa)
            .and_then(|(_, k)| k.plaintext.as_deref()),
        Some("exa-k")
    );
    let tavily = &search
        .iter()
        .find(|(p, _)| *p == SearchProvider::Tavily)
        .unwrap()
        .1;
    assert!(
        tavily.plaintext.is_none() && !tavily.present,
        "LLM rows must not bleed into the web-search loader"
    );
}

#[tokio::test]
async fn post_key_stores_encrypted_and_selected_defaults_to_it() {
    let (app, pool, cookie) = crate::common::test_app_authed().await;
    let resp = app
        .clone()
        .oneshot(post_key(&cookie, "exa", "exa-secret-xyz"))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);

    let (blob,): (Vec<u8>,) = sqlx::query_as(
        "SELECT encrypted_value FROM credentials WHERE owner_user_id = ? AND name = ?",
    )
    .bind(SYSTEM_USER_ID)
    .bind("web_search.exa")
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(!blob.is_empty());
    assert_ne!(blob, b"exa-secret-xyz".to_vec());

    let resp = app.oneshot(get_status(&cookie)).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = crate::common::body_json(resp).await;
    assert_eq!(body["providers"]["exa"]["set"], serde_json::json!(true));
    assert_eq!(
        body["providers"]["exa"]["removable"],
        serde_json::json!(true)
    );
    assert_eq!(body["providers"]["tavily"]["set"], serde_json::json!(false));
    // No selection stored; first (and only) keyed provider wins.
    assert_eq!(body["selected"], serde_json::json!("exa"));
    assert!(
        !body.to_string().contains("exa-secret-xyz"),
        "GET response leaked the value: {}",
        body
    );
}

#[tokio::test]
async fn selector_persists_and_rejects_keyless_or_unknown() {
    let (app, _pool, cookie) = crate::common::test_app_authed().await;
    for (p, v) in [("tavily", "t-k"), ("exa", "e-k")] {
        let resp = app.clone().oneshot(post_key(&cookie, p, v)).await.unwrap();
        assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    }

    let resp = app
        .clone()
        .oneshot(select_provider(&cookie, "exa"))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    let body =
        crate::common::body_json(app.clone().oneshot(get_status(&cookie)).await.unwrap()).await;
    assert_eq!(body["selected"], serde_json::json!("exa"));

    // Keyless provider is not selectable.
    let resp = app
        .clone()
        .oneshot(delete_key(&cookie, "tavily"))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    let resp = app
        .clone()
        .oneshot(select_provider(&cookie, "tavily"))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

    let resp = app
        .clone()
        .oneshot(select_provider(&cookie, "bing"))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn deleting_selected_key_falls_back_then_empties() {
    let (app, _pool, cookie) = crate::common::test_app_authed().await;
    for (p, v) in [("tavily", "t-k"), ("exa", "e-k")] {
        app.clone().oneshot(post_key(&cookie, p, v)).await.unwrap();
    }
    app.clone()
        .oneshot(select_provider(&cookie, "exa"))
        .await
        .unwrap();

    let resp = app
        .clone()
        .oneshot(delete_key(&cookie, "exa"))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    let body =
        crate::common::body_json(app.clone().oneshot(get_status(&cookie)).await.unwrap()).await;
    assert_eq!(
        body["selected"],
        serde_json::json!("tavily"),
        "selection must fall back to the remaining keyed provider"
    );

    app.clone()
        .oneshot(delete_key(&cookie, "tavily"))
        .await
        .unwrap();
    let body =
        crate::common::body_json(app.clone().oneshot(get_status(&cookie)).await.unwrap()).await;
    assert_eq!(body["selected"], serde_json::Value::Null);

    // Nothing stored → 404, and unknown names are 400 not 404.
    let resp = app
        .clone()
        .oneshot(delete_key(&cookie, "exa"))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    let resp = app.oneshot(delete_key(&cookie, "bing")).await.unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn post_rejects_empty_value_and_unknown_provider() {
    let (app, _pool, cookie) = crate::common::test_app_authed().await;
    let resp = app
        .clone()
        .oneshot(post_key(&cookie, "tavily", "   "))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let resp = app.oneshot(post_key(&cookie, "bing", "k")).await.unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn config_keys_are_fallback_not_removable_and_db_wins() {
    let mut cfg = Config::default();
    cfg.tools
        .web_search
        .keys
        .insert("tavily".into(), "cfg-key".into());
    let (app, pool) = crate::common::test_app_with_config(cfg.clone()).await;
    let cookie = crate::common::make_test_cookie(&app, "alice")
        .await
        .unwrap();

    let body =
        crate::common::body_json(app.clone().oneshot(get_status(&cookie)).await.unwrap()).await;
    assert_eq!(body["providers"]["tavily"]["set"], serde_json::json!(true));
    assert_eq!(
        body["providers"]["tavily"]["removable"],
        serde_json::json!(false),
        "config/env keys must not present as API-removable"
    );
    assert_eq!(body["selected"], serde_json::json!("tavily"));

    // Config-only key → nothing to DELETE.
    let resp = app
        .clone()
        .oneshot(delete_key(&cookie, "tavily"))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);

    // A DB key for the same provider wins over the config key at exec time.
    let credential_key = crate::common::test_credential_key();
    db::upsert_system_web_search_key(&pool, &credential_key, SearchProvider::Tavily, "db-key")
        .await
        .unwrap();
    let ws = resolve(&pool, &credential_key, &cfg.tools.web_search)
        .await
        .unwrap();
    assert_eq!(ws.active(), Some((SearchProvider::Tavily, "db-key")));
}

#[tokio::test]
async fn config_provider_preference_applies_when_keyed() {
    let pool = crate::common::test_pool().await;
    let credential_key = crate::common::test_credential_key();
    let mut cfg = Config::default();
    cfg.tools.web_search.provider = "exa".into();
    cfg.tools
        .web_search
        .keys
        .extend([("tavily".into(), "t".into()), ("exa".into(), "e".into())]);

    let ws = resolve(&pool, &credential_key, &cfg.tools.web_search)
        .await
        .unwrap();
    assert_eq!(
        ws.selected,
        Some(SearchProvider::Exa),
        "config provider beats first-keyed order when it has a key"
    );

    // Stored selection beats the config provider.
    db::set_setting(&pool, db::WEB_SEARCH_PROVIDER_KEY, "tavily")
        .await
        .unwrap();
    let ws = resolve(&pool, &credential_key, &cfg.tools.web_search)
        .await
        .unwrap();
    assert_eq!(ws.selected, Some(SearchProvider::Tavily));

    // A stale stored value degrades to the config provider, not an error.
    db::set_setting(&pool, db::WEB_SEARCH_PROVIDER_KEY, "bing")
        .await
        .unwrap();
    let ws = resolve(&pool, &credential_key, &cfg.tools.web_search)
        .await
        .unwrap();
    assert_eq!(ws.selected, Some(SearchProvider::Exa));
}

#[tokio::test]
async fn resolve_with_nothing_configured_has_no_active_provider() {
    let pool = crate::common::test_pool().await;
    let credential_key = crate::common::test_credential_key();
    let ws = resolve(&pool, &credential_key, &Config::default().tools.web_search)
        .await
        .unwrap();
    assert_eq!(ws.selected, None);
    assert!(ws.active().is_none());
}

#[tokio::test]
async fn endpoints_require_session_cookie() {
    let (app, _pool) = crate::common::test_app().await;
    for (method, uri) in [
        (Method::GET, "/api/v1/web-search"),
        (Method::POST, "/api/v1/web-search/keys"),
        (Method::DELETE, "/api/v1/web-search/keys/tavily"),
        (Method::POST, "/api/v1/web-search/provider"),
    ] {
        let body = if method == Method::POST {
            Body::from(r#"{"provider":"tavily","value":"k"}"#)
        } else {
            Body::empty()
        };
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(method.clone())
                    .uri(uri)
                    .header("content-type", "application/json")
                    .body(body)
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::UNAUTHORIZED,
            "{} {}",
            method,
            uri
        );
    }
}

const SENTINEL: &str = "tvly-ZZ-DO-NOT-LEAK-THIS-SEARCH-KEY-SENTINEL-9c1a";

#[tokio::test]
async fn web_search_updated_event_fires_per_mutation_and_never_leaks() {
    let (app, _pool, events_tx) = crate::common::test_app_with_events().await;
    let mut rx = events_tx.subscribe();
    let cookie = crate::common::make_test_cookie(&app, "alice")
        .await
        .unwrap();

    app.clone()
        .oneshot(post_key(&cookie, "tavily", SENTINEL))
        .await
        .unwrap();
    app.clone()
        .oneshot(post_key(&cookie, "exa", "e-k"))
        .await
        .unwrap();
    app.clone()
        .oneshot(select_provider(&cookie, "exa"))
        .await
        .unwrap();
    app.clone()
        .oneshot(delete_key(&cookie, "exa"))
        .await
        .unwrap();

    let mut kinds = Vec::new();
    while let Ok(event) = rx.try_recv() {
        let SystemEvent::WebSearchUpdated {
            provider,
            kind,
            selected,
            set_by_user_id,
        } = &event
        else {
            continue;
        };
        let json = serde_json::to_string(&event).unwrap();
        assert!(!json.contains(SENTINEL), "event leaked the key: {}", json);
        assert!(!set_by_user_id.is_empty(), "event must attribute the actor");
        kinds.push((provider.clone(), kind.clone(), selected.clone()));
    }
    assert_eq!(
        kinds,
        vec![
            ("tavily".into(), "key_set".into(), Some("tavily".into())),
            ("exa".into(), "key_set".into(), Some("tavily".into())),
            ("exa".into(), "provider_selected".into(), Some("exa".into())),
            // Deleting the selected key falls back in the same event.
            ("exa".into(), "key_removed".into(), Some("tavily".into())),
        ]
    );
}

#[test]
fn web_search_updated_event_json_has_exactly_expected_keys() {
    // Locks the wire shape: `type` tag + exactly these fields, so a server
    // rename can't silently break the client's deserialization.
    let event = SystemEvent::WebSearchUpdated {
        provider: "exa".to_string(),
        kind: "key_set".to_string(),
        selected: None,
        set_by_user_id: "user-1".to_string(),
    };
    assert_eq!(event.event_name(), "web_search.updated");
    let parsed: serde_json::Value =
        serde_json::from_str(&serde_json::to_string(&event).unwrap()).unwrap();
    assert_eq!(parsed["type"], "web_search_updated");
    assert_eq!(parsed["selected"], serde_json::Value::Null);
    let mut actual: Vec<String> = parsed.as_object().unwrap().keys().cloned().collect();
    actual.sort();
    let mut expected = vec!["kind", "provider", "selected", "set_by_user_id", "type"];
    expected.sort();
    assert_eq!(actual, expected, "WebSearchUpdated JSON key set drifted");
}

#[tokio::test]
async fn undecryptable_row_reports_removable_and_deletes() {
    // A row that fails decryption (e.g. rotated SATURN_CREDENTIALS__KEY) must
    // stay removable so the operator can clear it, while `set` stays false.
    let (app, pool, cookie) = crate::common::test_app_authed().await;
    sqlx::query(
        "INSERT INTO credentials (id, owner_user_id, name, encrypted_value, created_at)
         VALUES (?, ?, ?, ?, ?)",
    )
    .bind("cred-stale")
    .bind(SYSTEM_USER_ID)
    .bind("web_search.tavily")
    .bind(vec![0xde_u8, 0xad, 0xbe, 0xef])
    .bind(0_i64)
    .execute(&pool)
    .await
    .unwrap();

    let body =
        crate::common::body_json(app.clone().oneshot(get_status(&cookie)).await.unwrap()).await;
    assert_eq!(body["providers"]["tavily"]["set"], serde_json::json!(false));
    assert_eq!(
        body["providers"]["tavily"]["removable"],
        serde_json::json!(true)
    );
    assert_eq!(body["selected"], serde_json::Value::Null);

    let resp = app
        .clone()
        .oneshot(delete_key(&cookie, "tavily"))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    let body = crate::common::body_json(app.oneshot(get_status(&cookie)).await.unwrap()).await;
    assert_eq!(
        body["providers"]["tavily"]["removable"],
        serde_json::json!(false)
    );
}

#[tokio::test]
async fn post_key_returns_204_even_when_post_write_resolve_fails() {
    // The mutation commits before the event's re-resolve; a failed re-read
    // must not surface as an error response — it only skips the SSE ping.
    let (app, pool, events_tx) = crate::common::test_app_with_events().await;
    let mut rx = events_tx.subscribe();
    let cookie = crate::common::make_test_cookie(&app, "alice")
        .await
        .unwrap();

    // Break the selection read (settings table) but not the key write.
    sqlx::query("DROP TABLE settings")
        .execute(&pool)
        .await
        .unwrap();

    let resp = app
        .clone()
        .oneshot(post_key(&cookie, "tavily", "tvly-x"))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);

    let row_count: (i64,) =
        sqlx::query_as("SELECT COUNT(*) FROM credentials WHERE owner_user_id = ? AND name = ?")
            .bind(SYSTEM_USER_ID)
            .bind("web_search.tavily")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(row_count.0, 1, "key write must have committed");

    while let Ok(event) = rx.try_recv() {
        assert!(
            !matches!(event, SystemEvent::WebSearchUpdated { .. }),
            "event must be skipped when the post-write resolve fails"
        );
    }
}

#[tokio::test]
async fn exec_reports_unconfigured_when_no_provider_has_a_key() {
    use saturn::tools::{execute_tool, ToolContext, ToolResult};

    let pool = crate::common::test_pool().await;
    let (tx, _rx) = tokio::sync::broadcast::channel(8);
    let config = Config::default();
    let resolved_tiers = config.resolve_tiers().expect("default tiers resolve");
    let sandbox = saturn::tools::sandbox::SandboxPolicy::default();
    let protected_paths = saturn::tools::protected::ProtectedPaths::default();
    let credential_key = crate::common::test_credential_key();
    let mcp = saturn::mcp::McpSupervisor::new(pool.clone(), Default::default());
    let watcher_runtime = saturn::watcher::WatcherRuntime::new();
    let interrupt_map = saturn::InterruptMap::default();
    let sync_parked = saturn::skills::sync_wait::new_parked();
    let injected_integrations = Vec::new();
    let mcp_namespace_map = std::collections::HashMap::new();
    let ctx = ToolContext {
        pool: &pool,
        agent_id: "agent-1",
        config: &config.tools,
        workspace: &config.workspace,
        limits: &config.limits,
        skills: &config.skills,
        mcp_config: &config.mcp,
        api: &config.api,
        events: &tx,
        sandbox: &sandbox,
        protected_paths: &protected_paths,
        uploads_dir: "data/uploads",
        injected_integrations: &injected_integrations,
        resolved_tiers: &resolved_tiers,
        workspace_dir: None,
        shared_dir: None,
        github: None,
        github_config: &config.github,
        credential_key: &credential_key,
        mcp: &mcp,
        demos: Default::default(),
        mcp_namespace_map: &mcp_namespace_map,
        ephemeral_parent_id: None,
        is_skill_scout: false,
        interrupt_map: &interrupt_map,
        sync_parked: &sync_parked,
        watcher_runtime: &watcher_runtime,
    };

    let result = execute_tool(&ctx, "search_web", &serde_json::json!({"query": "q"})).await;
    let ToolResult::Error(msg) = result else {
        panic!("search_web with no keys anywhere must error");
    };
    assert!(
        msg.contains("not configured") && msg.contains("Settings"),
        "error must point at Settings: {}",
        msg
    );
}
