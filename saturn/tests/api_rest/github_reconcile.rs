//! Reconcile-on-read: `GET /auth/github/status` converges local App +
//! installation rows to GitHub's authoritative state.

use crate::common::*;
use crate::github_auth::{
    config_with_github, github_config_for_mock, mount_installation_mocks, TEST_KEY,
};
use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use saturn::db;
use saturn::events::SystemEvent;
use saturn::github_app::CapturedApp;
use tower::ServiceExt;
use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// Mount `GET /app` (App probe) answering with the given owner.
async fn mount_app_probe(mock: &MockServer, owner: &str) {
    Mock::given(method("GET"))
        .and(path("/app"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "slug": "saturn-app",
            "owner": {"login": owner}
        })))
        .mount(mock)
        .await;
}

/// Mount `GET /app/installations` answering with the given entries.
async fn mount_installation_list(mock: &MockServer, entries: serde_json::Value) {
    Mock::given(method("GET"))
        .and(path("/app/installations"))
        .respond_with(ResponseTemplate::new(200).set_body_json(entries))
        .mount(mock)
        .await;
}

/// Seed a manifest-provisioned App row decryptable with the test key.
async fn seed_manifest_app(pool: &sqlx::SqlitePool, owner: Option<&str>) {
    saturn::github_app::store_captured_app(
        pool,
        &test_credential_key(),
        &CapturedApp {
            app_id: 123456,
            slug: "saturn-app".into(),
            client_id: None,
            private_key_pem: TEST_KEY.into(),
            client_secret: None,
            webhook_secret: None,
            owner_login: owner.map(String::from),
        },
        "manifest",
        None,
    )
    .await
    .unwrap();
}

async fn seed_installation(pool: &sqlx::SqlitePool, installation_id: i64) {
    db::save_github_installation(
        pool,
        installation_id,
        "acme-org",
        Some("Organization"),
        "saturn-app",
        "saturn-app[bot]",
        Some(99887766),
        Some("selected"),
        None,
    )
    .await
    .unwrap();
}

async fn get_status(app: &axum::Router, cookie: &str, refresh: bool) -> serde_json::Value {
    let uri = if refresh {
        "/api/v1/auth/github/status?refresh=1"
    } else {
        "/api/v1/auth/github/status"
    };
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri(uri)
                .header("Cookie", cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    body_json(resp).await
}

#[tokio::test]
async fn status_reconcile_refreshes_owner_login_on_transfer() {
    let mock = MockServer::start().await;
    mount_app_probe(&mock, "acme-org").await;
    mount_installation_list(&mock, serde_json::json!([])).await;
    let (app, pool) =
        test_app_with_config(config_with_github(github_config_for_mock(&mock.uri()))).await;
    let cookie = make_test_cookie(&app, "alice").await.unwrap();
    // Provisioned under octocat, since transferred to acme-org on GitHub.
    seed_manifest_app(&pool, Some("octocat")).await;

    let body = get_status(&app, &cookie, false).await;
    assert_eq!(body["owner_login"], "acme-org");
    assert_eq!(body["stale"], serde_json::Value::Bool(false));
    let row = db::get_github_app(&pool).await.unwrap().unwrap();
    assert_eq!(row.owner_login.as_deref(), Some("acme-org"));
}

#[tokio::test]
async fn status_reconcile_adopts_single_installation() {
    let mock = MockServer::start().await;
    mount_app_probe(&mock, "octocat").await;
    mount_installation_list(
        &mock,
        serde_json::json!([{
            "id": 42,
            "account": {"login": "acme-org", "type": "Organization"},
            "repository_selection": "selected"
        }]),
    )
    .await;
    mount_installation_mocks(&mock, 42).await;
    let (app, pool, events_tx) =
        test_app_with_config_and_events(config_with_github(github_config_for_mock(&mock.uri())))
            .await;
    let cookie = make_test_cookie(&app, "alice").await.unwrap();
    let mut rx = events_tx.subscribe();

    let body = get_status(&app, &cookie, false).await;
    assert_eq!(body["connected"], serde_json::Value::Bool(true));
    assert_eq!(body["account_login"], "acme-org");

    // Adopted with no acting user: connected_by stays NULL end to end.
    let row = db::get_github_installation(&pool).await.unwrap().unwrap();
    assert_eq!(row.installation_id, 42);
    assert!(row.connected_by_user_id.is_none());
    match rx.try_recv().expect("event emitted") {
        SystemEvent::GithubConnected {
            github_login,
            by_user_id,
        } => {
            assert_eq!(github_login, "acme-org");
            assert!(by_user_id.is_none());
        }
        other => panic!("unexpected event: {other:?}"),
    }
}

/// An installation adopted for a stored App is managed by whoever set it up.
#[tokio::test]
async fn adopted_installation_inherits_the_app_connector() {
    let mock = MockServer::start().await;
    mount_app_probe(&mock, "octocat").await;
    mount_installation_list(
        &mock,
        serde_json::json!([{
            "id": 42,
            "account": {"login": "acme-org", "type": "Organization"},
            "repository_selection": "selected"
        }]),
    )
    .await;
    mount_installation_mocks(&mock, 42).await;
    let (app, pool) =
        test_app_with_config(config_with_github(github_config_for_mock(&mock.uri()))).await;
    let cookie = make_test_cookie(&app, "alice").await.unwrap();
    let alice = db::get_user_by_name(&pool, "alice").await.unwrap().unwrap();
    seed_manifest_app(&pool, Some("octocat")).await;
    sqlx::query("UPDATE github_app SET connected_by_user_id = ?")
        .bind(&alice.id)
        .execute(&pool)
        .await
        .unwrap();

    let body = get_status(&app, &cookie, false).await;
    assert_eq!(body["connected"], serde_json::Value::Bool(true));
    let row = db::get_github_installation(&pool).await.unwrap().unwrap();
    assert_eq!(row.connected_by_user_id.as_deref(), Some(alice.id.as_str()));
}

#[tokio::test]
async fn status_reconcile_reports_candidates_on_multiple_installations() {
    let mock = MockServer::start().await;
    mount_app_probe(&mock, "octocat").await;
    mount_installation_list(
        &mock,
        serde_json::json!([
            {"id": 1, "account": {"login": "octocat", "type": "User"}},
            {"id": 2, "account": {"login": "acme-org", "type": "Organization"},
             "suspended_at": "2026-07-01T00:00:00Z"}
        ]),
    )
    .await;
    let (app, pool, events_tx) =
        test_app_with_config_and_events(config_with_github(github_config_for_mock(&mock.uri())))
            .await;
    let cookie = make_test_cookie(&app, "alice").await.unwrap();
    let mut rx = events_tx.subscribe();

    let body = get_status(&app, &cookie, false).await;
    assert_eq!(body["connected"], serde_json::Value::Bool(false));
    let candidates = body["candidates"].as_array().expect("candidates array");
    assert_eq!(candidates.len(), 2);
    assert_eq!(candidates[0]["installation_id"], 1);
    assert_eq!(candidates[1]["account_login"], "acme-org");
    assert_eq!(candidates[1]["suspended"], serde_json::Value::Bool(true));
    // A pick is required — nothing adopted, nothing emitted.
    assert!(db::get_github_installation(&pool).await.unwrap().is_none());
    assert!(rx.try_recv().is_err());
}

#[tokio::test]
async fn status_reconcile_clears_vanished_installation() {
    let mock = MockServer::start().await;
    mount_app_probe(&mock, "octocat").await;
    mount_installation_list(&mock, serde_json::json!([])).await;
    let (app, pool, events_tx) =
        test_app_with_config_and_events(config_with_github(github_config_for_mock(&mock.uri())))
            .await;
    let cookie = make_test_cookie(&app, "alice").await.unwrap();
    seed_installation(&pool, 42).await;
    db::set_repo_pool(
        &pool,
        &[db::GithubRepo {
            id: 7,
            full_name: "acme-org/api".into(),
        }],
    )
    .await
    .unwrap();
    let mut rx = events_tx.subscribe();

    let body = get_status(&app, &cookie, false).await;
    // Uninstalled on GitHub (authenticated list) — unambiguous, so clear.
    assert_eq!(body["connected"], serde_json::Value::Bool(false));
    assert!(db::get_github_installation(&pool).await.unwrap().is_none());
    assert!(db::get_repo_pool(&pool).await.unwrap().is_empty());
    match rx.try_recv().expect("event emitted") {
        SystemEvent::GithubDisconnected { by_user_id } => assert!(by_user_id.is_none()),
        other => panic!("unexpected event: {other:?}"),
    }
}

#[tokio::test]
async fn status_reconcile_marks_suspended_installation() {
    let mock = MockServer::start().await;
    mount_app_probe(&mock, "octocat").await;
    mount_installation_list(
        &mock,
        serde_json::json!([{
            "id": 42,
            "account": {"login": "acme-org", "type": "Organization"},
            "repository_selection": "selected",
            "suspended_at": "2026-07-01T00:00:00Z"
        }]),
    )
    .await;
    let (app, pool) =
        test_app_with_config(config_with_github(github_config_for_mock(&mock.uri()))).await;
    let cookie = make_test_cookie(&app, "alice").await.unwrap();
    seed_installation(&pool, 42).await;

    let body = get_status(&app, &cookie, false).await;
    assert_eq!(body["connected"], serde_json::Value::Bool(true));
    assert_eq!(body["suspended"], serde_json::Value::Bool(true));
    // Suspension is surfaced, not treated as an uninstall.
    assert!(db::get_github_installation(&pool).await.unwrap().is_some());
}

#[tokio::test]
async fn status_flags_app_unreachable_on_definitive_401() {
    let mock = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/app"))
        .respond_with(ResponseTemplate::new(401))
        .mount(&mock)
        .await;
    let (app, pool, events_tx) =
        test_app_with_config_and_events(config_with_github(github_config_for_mock(&mock.uri())))
            .await;
    let cookie = make_test_cookie(&app, "alice").await.unwrap();
    seed_manifest_app(&pool, Some("octocat")).await;
    seed_installation(&pool, 42).await;
    let mut rx = events_tx.subscribe();

    let body = get_status(&app, &cookie, false).await;
    assert_eq!(body["app_unreachable"], serde_json::Value::Bool(true));
    assert_eq!(body["stale"], serde_json::Value::Bool(false));
    // Ambiguous 401 (deleted vs bad key): serve last-known, mutate nothing.
    assert_eq!(body["connected"], serde_json::Value::Bool(true));
    assert!(db::get_github_app(&pool).await.unwrap().is_some());
    assert!(db::get_github_installation(&pool).await.unwrap().is_some());
    assert!(rx.try_recv().is_err());
}

#[tokio::test]
async fn status_serves_stale_state_on_network_error() {
    // Unroutable API base: transport error, not a GitHub answer.
    let (app, pool) = test_app_with_config(config_with_github(github_config_for_mock(
        "http://127.0.0.1:1",
    )))
    .await;
    let cookie = make_test_cookie(&app, "alice").await.unwrap();
    seed_installation(&pool, 42).await;

    let body = get_status(&app, &cookie, false).await;
    assert_eq!(body["stale"], serde_json::Value::Bool(true));
    assert_eq!(body["app_unreachable"], serde_json::Value::Bool(false));
    assert_eq!(body["connected"], serde_json::Value::Bool(true));
    assert!(db::get_github_installation(&pool).await.unwrap().is_some());
}

#[tokio::test]
async fn status_caches_within_ttl() {
    let mock = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/app"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "slug": "saturn-app",
            "owner": {"login": "octocat"}
        })))
        .expect(1)
        .mount(&mock)
        .await;
    Mock::given(method("GET"))
        .and(path("/app/installations"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
        .expect(1)
        .mount(&mock)
        .await;
    let (app, _) =
        test_app_with_config(config_with_github(github_config_for_mock(&mock.uri()))).await;
    let cookie = make_test_cookie(&app, "alice").await.unwrap();

    get_status(&app, &cookie, false).await;
    // Second fetch inside the TTL: served from the snapshot, zero GitHub calls.
    get_status(&app, &cookie, false).await;
}

#[tokio::test]
async fn status_refresh_param_bypasses_cache() {
    let mock = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/app"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "slug": "saturn-app",
            "owner": {"login": "octocat"}
        })))
        .expect(2)
        .mount(&mock)
        .await;
    Mock::given(method("GET"))
        .and(path("/app/installations"))
        .and(query_param("page", "1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
        .expect(2)
        .mount(&mock)
        .await;
    let (app, _) =
        test_app_with_config(config_with_github(github_config_for_mock(&mock.uri()))).await;
    let cookie = make_test_cookie(&app, "alice").await.unwrap();

    get_status(&app, &cookie, false).await;
    get_status(&app, &cookie, true).await;
}

async fn post_select(
    app: &axum::Router,
    cookie: &str,
    installation_id: i64,
) -> axum::response::Response {
    app.clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/v1/auth/github/installation")
                .header("Cookie", cookie)
                .header("Content-Type", "application/json")
                .body(Body::from(
                    serde_json::json!({ "installation_id": installation_id }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap()
}

#[tokio::test]
async fn installation_select_saves_candidate_and_drops_old_pool() {
    let mock = MockServer::start().await;
    mount_installation_list(
        &mock,
        serde_json::json!([
            {"id": 42, "account": {"login": "acme-org", "type": "Organization"}},
            {"id": 43, "account": {"login": "octocat", "type": "User"}}
        ]),
    )
    .await;
    mount_installation_mocks(&mock, 42).await;
    let (app, pool, events_tx) =
        test_app_with_config_and_events(config_with_github(github_config_for_mock(&mock.uri())))
            .await;
    let cookie = make_test_cookie(&app, "alice").await.unwrap();
    let user = db::get_user_by_name(&pool, "alice").await.unwrap().unwrap();
    // A previous installation's pool must not survive into the new scope.
    seed_installation(&pool, 7).await;
    db::set_repo_pool(
        &pool,
        &[db::GithubRepo {
            id: 9,
            full_name: "old/repo".into(),
        }],
    )
    .await
    .unwrap();
    let mut rx = events_tx.subscribe();

    let resp = post_select(&app, &cookie, 42).await;
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp).await;
    assert_eq!(body["account_login"], "acme-org");

    let row = db::get_github_installation(&pool).await.unwrap().unwrap();
    assert_eq!(row.installation_id, 42);
    assert_eq!(row.connected_by_user_id.as_deref(), Some(user.id.as_str()));
    assert!(db::get_repo_pool(&pool).await.unwrap().is_empty());
    match rx.try_recv().expect("event emitted") {
        SystemEvent::GithubConnected {
            github_login,
            by_user_id,
        } => {
            assert_eq!(github_login, "acme-org");
            assert_eq!(by_user_id.as_deref(), Some(user.id.as_str()));
        }
        other => panic!("unexpected event: {other:?}"),
    }
}

/// Picking an installation with none connected clears first; an
/// unreadable pool record must survive that as `none`, not read as a first
/// connection that opens the default canvas to every repository.
#[tokio::test]
async fn installation_select_from_the_pick_state_keeps_an_unreadable_pool_closed() {
    let mock = MockServer::start().await;
    mount_installation_list(
        &mock,
        serde_json::json!([
            {"id": 42, "account": {"login": "acme-org", "type": "Organization"}},
            {"id": 43, "account": {"login": "octocat", "type": "User"}}
        ]),
    )
    .await;
    mount_installation_mocks(&mock, 42).await;
    let (app, pool) =
        test_app_with_config(config_with_github(github_config_for_mock(&mock.uri()))).await;
    let cookie = make_test_cookie(&app, "alice").await.unwrap();
    assert!(db::get_github_installation(&pool).await.unwrap().is_none());
    db::set_setting(&pool, db::REPO_SCOPE_KEY, "{unreadable")
        .await
        .unwrap();

    let resp = post_select(&app, &cookie, 42).await;
    assert_eq!(resp.status(), StatusCode::OK);

    let scope = db::get_repo_scope(&pool, 42, true).await.unwrap();
    assert_eq!(scope.mode, db::RepoPoolMode::None);
    assert!(scope.repos.is_empty());
}

#[tokio::test]
async fn installation_select_rejects_unknown_id() {
    let mock = MockServer::start().await;
    mount_installation_list(
        &mock,
        serde_json::json!([
            {"id": 42, "account": {"login": "acme-org", "type": "Organization"}}
        ]),
    )
    .await;
    let (app, pool) =
        test_app_with_config(config_with_github(github_config_for_mock(&mock.uri()))).await;
    let cookie = make_test_cookie(&app, "alice").await.unwrap();

    let resp = post_select(&app, &cookie, 999).await;
    // Not in GitHub's authenticated list — cannot be grafted onto this canvas.
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    assert_eq!(body_json(resp).await["code"], "installation_not_found");
    assert!(db::get_github_installation(&pool).await.unwrap().is_none());
}

#[tokio::test]
async fn installation_select_requires_auth() {
    let mock = MockServer::start().await;
    let (app, _) =
        test_app_with_config(config_with_github(github_config_for_mock(&mock.uri()))).await;
    let resp = app
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/v1/auth/github/installation")
                .header("Content-Type", "application/json")
                .body(Body::from(r#"{"installation_id": 1}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
}
