//! Web-search provider settings behavioral tests: encrypted `web_search.`-
//! prefixed keys disjoint from BYOK, session-gated no-echo API, selection
//! precedence (stored → config `provider` → first keyed, each gated on a
//! key, so deletes fall back), and DB-key-over-config-key precedence.

use crate::common::{
    drain, exec, exec_tool, scalar, test_app, test_app_with_config, test_app_with_events,
    test_credential_key, test_pool, Api, Reply, ToolResultExt,
};
use axum::http::{Method, StatusCode};
use saturn::config::Config;
use saturn::db::{self, StoredWebSearchKey, SYSTEM_USER_ID};
use saturn::events::SystemEvent;
use saturn::provider_keys::ProviderName;
use saturn::tools::web_search::resolve::resolve;
use saturn::tools::web_search::types::SearchProvider;
use serde_json::json;
use sqlx::SqlitePool;

const STATUS: &str = "/api/v1/web-search";

async fn post_key(api: &Api, provider: &str, value: &str) -> Reply {
    let body = json!({"provider": provider, "value": value});
    api.post("/api/v1/web-search/keys", body).await
}

async fn select(api: &Api, provider: &str) -> Reply {
    let body = json!({"provider": provider});
    api.post("/api/v1/web-search/provider", body).await
}

async fn delete_key(api: &Api, provider: &str) -> Reply {
    api.delete(&format!("/api/v1/web-search/keys/{provider}"))
        .await
}

async fn stored_rows(pool: &SqlitePool, name: &str) -> i64 {
    let sql = "SELECT COUNT(*) FROM user_credentials WHERE owner_user_id = ? AND name = ?";
    scalar(pool, sql, &[SYSTEM_USER_ID, name]).await
}

fn stored(
    keys: &[(SearchProvider, StoredWebSearchKey)],
    wanted: SearchProvider,
) -> &StoredWebSearchKey {
    &keys.iter().find(|(p, _)| *p == wanted).unwrap().1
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
    let pool = test_pool().await;
    let key = test_credential_key();
    for value in ["tvly-1", "tvly-2"] {
        db::upsert_system_web_search_key(&pool, &key, SearchProvider::Tavily, value)
            .await
            .unwrap();
    }
    let keys = db::get_system_web_search_keys(&pool, &key).await.unwrap();
    assert_eq!(
        stored(&keys, SearchProvider::Tavily).plaintext.as_deref(),
        Some("tvly-2"),
        "upsert must replace, not duplicate"
    );
    assert_eq!(stored_rows(&pool, "web_search.tavily").await, 1);

    let delete = || db::delete_system_web_search_key(&pool, SearchProvider::Tavily);
    assert!(delete().await.unwrap());
    assert!(
        !delete().await.unwrap(),
        "second delete must be an idempotent miss"
    );
}

#[tokio::test]
async fn key_namespaces_are_disjoint() {
    let pool = test_pool().await;
    let key = test_credential_key();
    db::upsert_system_web_search_key(&pool, &key, SearchProvider::Exa, "exa-k")
        .await
        .unwrap();
    db::upsert_system_provider_key(&pool, &key, ProviderName::Anthropic, "sk-ant")
        .await
        .unwrap();

    let llm = db::get_system_provider_keys(&pool, &key).await.unwrap();
    assert!(
        llm.get(ProviderName::Anthropic) == Some("sk-ant"),
        "LLM loader must still see its own keys"
    );
    // The web_search.exa row must not surface anywhere in the LLM summary.
    assert!(llm.status_summary().values().filter(|set| **set).count() == 1);

    let search = db::get_system_web_search_keys(&pool, &key).await.unwrap();
    let exa = stored(&search, SearchProvider::Exa);
    assert_eq!(exa.plaintext.as_deref(), Some("exa-k"));
    let tavily = stored(&search, SearchProvider::Tavily);
    assert!(
        tavily.plaintext.is_none() && !tavily.present,
        "LLM rows must not bleed into the web-search loader"
    );
}

#[tokio::test]
async fn post_key_stores_encrypted_and_selected_defaults_to_it() {
    let (api, pool) = Api::authed().await;
    post_key(&api, "exa", "exa-secret-xyz")
        .await
        .is(StatusCode::NO_CONTENT);

    let sql = "SELECT encrypted_value FROM user_credentials WHERE owner_user_id = ? AND name = ?";
    let blob: Vec<u8> = scalar(&pool, sql, &[SYSTEM_USER_ID, "web_search.exa"]).await;
    assert!(!blob.is_empty());
    assert_ne!(blob, b"exa-secret-xyz".to_vec());

    let body = api.get(STATUS).await.ok();
    assert_eq!(body["providers"]["exa"]["set"], true);
    assert_eq!(body["providers"]["exa"]["removable"], true);
    assert_eq!(body["providers"]["tavily"]["set"], false);
    // No selection stored; first (and only) keyed provider wins.
    assert_eq!(body["selected"], "exa");
    assert!(
        !body.to_string().contains("exa-secret-xyz"),
        "GET response leaked the value: {body}"
    );
}

#[tokio::test]
async fn selector_persists_and_rejects_keyless_or_unknown() {
    let (api, _pool) = Api::authed().await;
    for (p, v) in [("tavily", "t-k"), ("exa", "e-k")] {
        post_key(&api, p, v).await.is(StatusCode::NO_CONTENT);
    }

    select(&api, "exa").await.is(StatusCode::NO_CONTENT);
    assert_eq!(api.get(STATUS).await.ok()["selected"], "exa");

    // Keyless provider is not selectable.
    delete_key(&api, "tavily").await.is(StatusCode::NO_CONTENT);
    select(&api, "tavily").await.is(StatusCode::BAD_REQUEST);
    select(&api, "bing").await.is(StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn deleting_selected_key_falls_back_then_empties() {
    let (api, _pool) = Api::authed().await;
    for (p, v) in [("tavily", "t-k"), ("exa", "e-k")] {
        post_key(&api, p, v).await;
    }
    select(&api, "exa").await;

    delete_key(&api, "exa").await.is(StatusCode::NO_CONTENT);
    assert_eq!(
        api.get(STATUS).await.ok()["selected"],
        "tavily",
        "selection must fall back to the remaining keyed provider"
    );

    delete_key(&api, "tavily").await;
    assert_eq!(api.get(STATUS).await.ok()["selected"], json!(null));

    // Nothing stored → 404, and unknown names are 400 not 404.
    delete_key(&api, "exa").await.is(StatusCode::NOT_FOUND);
    delete_key(&api, "bing").await.is(StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn post_rejects_empty_value_and_unknown_provider() {
    let (api, _pool) = Api::authed().await;
    post_key(&api, "tavily", "   ")
        .await
        .is(StatusCode::BAD_REQUEST);
    post_key(&api, "bing", "k")
        .await
        .is(StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn config_keys_are_fallback_not_removable_and_db_wins() {
    let mut cfg = Config::default();
    cfg.tools
        .web_search
        .keys
        .insert("tavily".into(), "cfg-key".into());
    let (app, pool) = test_app_with_config(cfg.clone()).await;
    let api = Api::login(&app, "alice").await;

    let body = api.get(STATUS).await.ok();
    assert_eq!(body["providers"]["tavily"]["set"], true);
    assert_eq!(
        body["providers"]["tavily"]["removable"], false,
        "config/env keys must not present as API-removable"
    );
    assert_eq!(body["selected"], "tavily");

    // Config-only key → nothing to DELETE.
    delete_key(&api, "tavily").await.is(StatusCode::NOT_FOUND);

    // A DB key for the same provider wins over the config key at exec time.
    let credential_key = test_credential_key();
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
    let pool = test_pool().await;
    let credential_key = test_credential_key();
    let mut cfg = Config::default();
    cfg.tools.web_search.provider = "exa".into();
    cfg.tools
        .web_search
        .keys
        .extend([("tavily".into(), "t".into()), ("exa".into(), "e".into())]);
    let selected = || async {
        resolve(&pool, &credential_key, &cfg.tools.web_search)
            .await
            .unwrap()
            .selected
    };

    assert_eq!(
        selected().await,
        Some(SearchProvider::Exa),
        "config provider beats first-keyed order when it has a key"
    );

    // Stored selection beats the config provider.
    db::set_setting(&pool, db::WEB_SEARCH_PROVIDER_KEY, "tavily")
        .await
        .unwrap();
    assert_eq!(selected().await, Some(SearchProvider::Tavily));

    // A stale stored value degrades to the config provider, not an error.
    db::set_setting(&pool, db::WEB_SEARCH_PROVIDER_KEY, "bing")
        .await
        .unwrap();
    assert_eq!(selected().await, Some(SearchProvider::Exa));
}

#[tokio::test]
async fn resolve_with_nothing_configured_has_no_active_provider() {
    let pool = test_pool().await;
    let credential_key = test_credential_key();
    let ws = resolve(&pool, &credential_key, &Config::default().tools.web_search)
        .await
        .unwrap();
    assert_eq!(ws.selected, None);
    assert!(ws.active().is_none());
}

#[tokio::test]
async fn endpoints_require_session_cookie() {
    let (app, _pool) = test_app().await;
    let anon = Api::anon(&app);
    for (method, uri) in [
        (Method::GET, STATUS),
        (Method::POST, "/api/v1/web-search/keys"),
        (Method::DELETE, "/api/v1/web-search/keys/tavily"),
        (Method::POST, "/api/v1/web-search/provider"),
    ] {
        let body = (method == Method::POST).then(|| json!({"provider": "tavily", "value": "k"}));
        let reply = anon.call(method.clone(), uri, body).await;
        assert_eq!(reply.status, StatusCode::UNAUTHORIZED, "{method} {uri}");
    }
}

const SENTINEL: &str = "tvly-ZZ-DO-NOT-LEAK-THIS-SEARCH-KEY-SENTINEL-9c1a";

#[tokio::test]
async fn web_search_updated_event_fires_per_mutation_and_never_leaks() {
    let (app, _pool, events) = test_app_with_events().await;
    let mut rx = events.subscribe();
    let api = Api::login(&app, "alice").await;

    post_key(&api, "tavily", SENTINEL).await;
    post_key(&api, "exa", "e-k").await;
    select(&api, "exa").await;
    delete_key(&api, "exa").await;

    let mut kinds = Vec::new();
    for event in drain(&mut rx) {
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
        assert!(!json.contains(SENTINEL), "event leaked the key: {json}");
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
    let parsed = serde_json::to_value(&event).unwrap();
    assert_eq!(parsed["type"], "web_search_updated");
    assert_eq!(parsed["selected"], json!(null));
    let mut actual: Vec<&str> = parsed
        .as_object()
        .unwrap()
        .keys()
        .map(|k| k.as_str())
        .collect();
    actual.sort();
    assert_eq!(
        actual,
        ["kind", "provider", "selected", "set_by_user_id", "type"],
        "WebSearchUpdated JSON key set drifted"
    );
}

#[tokio::test]
async fn undecryptable_row_reports_removable_and_deletes() {
    // A row that fails decryption (e.g. rotated SATURN_CREDENTIALS__KEY) must
    // stay removable so the operator can clear it, while `set` stays false.
    let (api, pool) = Api::authed().await;
    sqlx::query(
        "INSERT INTO user_credentials (id, owner_user_id, name, encrypted_value, created_at)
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

    let body = api.get(STATUS).await.ok();
    assert_eq!(body["providers"]["tavily"]["set"], false);
    assert_eq!(body["providers"]["tavily"]["removable"], true);
    assert_eq!(body["selected"], json!(null));

    delete_key(&api, "tavily").await.is(StatusCode::NO_CONTENT);
    let body = api.get(STATUS).await.ok();
    assert_eq!(body["providers"]["tavily"]["removable"], false);
}

#[tokio::test]
async fn post_key_returns_204_even_when_post_write_resolve_fails() {
    // The mutation commits before the event's re-resolve; a failed re-read
    // must not surface as an error response — it only skips the SSE ping.
    let (app, pool, events) = test_app_with_events().await;
    let mut rx = events.subscribe();
    let api = Api::login(&app, "alice").await;

    // Break the selection read (settings table) but not the key write.
    exec(&pool, "DROP TABLE settings", &[]).await;

    post_key(&api, "tavily", "tvly-x")
        .await
        .is(StatusCode::NO_CONTENT);
    assert_eq!(
        stored_rows(&pool, "web_search.tavily").await,
        1,
        "key write must have committed"
    );
    for event in drain(&mut rx) {
        assert!(
            !matches!(event, SystemEvent::WebSearchUpdated { .. }),
            "event must be skipped when the post-write resolve fails"
        );
    }
}

#[tokio::test]
async fn exec_reports_unconfigured_when_no_provider_has_a_key() {
    let pool = test_pool().await;
    let msg = exec_tool(&pool, "agent-1", "search_web", json!({"query": "q"}))
        .await
        .err();
    assert!(
        msg.contains("not configured") && msg.contains("Settings"),
        "error must point at Settings: {msg}"
    );
}
