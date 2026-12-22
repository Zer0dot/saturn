//! Reconcile-on-read: `GET /auth/github/status` converges local App +
//! installation rows to GitHub's authoritative state.

use super::github_kit::*;
use crate::common::*;
use axum::http::StatusCode;
use saturn::db;
use saturn::events::SystemEvent;
use saturn::github_app::CapturedApp;
use serde_json::{json, Value};
use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// `GET /app` (the App probe) answering with `owner`.
async fn mount_app_probe(mock: &MockServer, owner: &str) {
    let app = json!({ "slug": "saturn-app", "owner": { "login": owner } });
    mount(mock, "GET", "/app", 200, app).await;
}

async fn mount_installation_list(mock: &MockServer, entries: Value) {
    mount(mock, "GET", "/app/installations", 200, entries).await;
}

fn acme_42() -> Value {
    json!([{
        "id": 42,
        "account": { "login": "acme-org", "type": "Organization" },
        "repository_selection": "selected"
    }])
}

fn two_candidates() -> Value {
    json!([
        { "id": 42, "account": { "login": "acme-org", "type": "Organization" } },
        { "id": 43, "account": { "login": "octocat", "type": "User" } }
    ])
}

/// A manifest-provisioned App row decryptable with the test key.
async fn seed_manifest_app(pool: &sqlx::SqlitePool, owner: Option<&str>) {
    let app = CapturedApp {
        app_id: 123456,
        slug: "saturn-app".into(),
        client_id: None,
        private_key_pem: TEST_KEY.into(),
        client_secret: None,
        webhook_secret: None,
        owner_login: owner.map(String::from),
    };
    let key = test_credential_key();
    saturn::github_app::store_captured_app(pool, &key, &app, "manifest", None)
        .await
        .unwrap();
}

#[tokio::test]
async fn status_reconcile_refreshes_owner_login_on_transfer() {
    let gh = Gh::new(app_config).await;
    mount_app_probe(&gh.mock, "acme-org").await;
    mount_installation_list(&gh.mock, json!([])).await;
    // Provisioned under octocat, since transferred to acme-org on GitHub.
    seed_manifest_app(&gh.pool, Some("octocat")).await;

    let body = gh.status(false).await;
    assert_eq!(body["owner_login"], "acme-org");
    assert_eq!(body["stale"], false);
    let row = db::get_github_app(&gh.pool).await.unwrap().unwrap();
    assert_eq!(row.owner_login.as_deref(), Some("acme-org"));
}

/// A single installation is adopted; with no acting user its connector is
/// whoever set up the stored App, or nobody end to end.
#[tokio::test]
async fn status_reconcile_adopts_single_installation() {
    for app_connector in [false, true] {
        let gh = Gh::new(app_config).await;
        mount_app_probe(&gh.mock, "octocat").await;
        mount_installation_list(&gh.mock, acme_42()).await;
        mount_installation_mocks(&gh.mock, 42).await;
        if app_connector {
            seed_manifest_app(&gh.pool, Some("octocat")).await;
            let sql = "UPDATE github_app SET connected_by_user_id = ?";
            exec(&gh.pool, sql, &[&gh.alice_id]).await;
        }
        let mut events = gh.events.subscribe();

        let body = gh.status(false).await;
        assert_eq!(body["connected"], true, "{app_connector}");
        let row = gh.installation().await.unwrap();
        assert_eq!(row.installation_id, 42, "{app_connector}");
        let connector = app_connector.then(|| gh.alice_id.clone());
        assert_eq!(row.connected_by_user_id, connector, "{app_connector}");
        if !app_connector {
            assert_eq!(body["account_login"], "acme-org");
            match events.try_recv().expect("event emitted") {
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
    }
}

#[tokio::test]
async fn status_reconcile_reports_candidates_on_multiple_installations() {
    let gh = Gh::new(app_config).await;
    mount_app_probe(&gh.mock, "octocat").await;
    let installations = json!([
        { "id": 1, "account": { "login": "octocat", "type": "User" } },
        { "id": 2, "account": { "login": "acme-org", "type": "Organization" },
          "suspended_at": "2026-07-01T00:00:00Z" }
    ]);
    mount_installation_list(&gh.mock, installations).await;
    let mut events = gh.events.subscribe();

    let body = gh.status(false).await;
    assert_eq!(body["connected"], false);
    let candidates = body["candidates"].as_array().expect("candidates array");
    assert_eq!(candidates.len(), 2);
    assert_eq!(candidates[0]["installation_id"], 1);
    assert_eq!(candidates[1]["account_login"], "acme-org");
    assert_eq!(candidates[1]["suspended"], true);
    // A pick is required: nothing adopted, nothing emitted.
    assert!(gh.installation().await.is_none());
    assert!(events.try_recv().is_err());
}

/// An installation missing from the authenticated list is unambiguously
/// gone: clear the row and its pool.
#[tokio::test]
async fn status_reconcile_clears_vanished_installation() {
    let gh = Gh::new(app_config).await;
    mount_app_probe(&gh.mock, "octocat").await;
    mount_installation_list(&gh.mock, json!([])).await;
    seed_installation(&gh.pool, 42, "selected", None).await;
    db::set_repo_pool(&gh.pool, &[repo(7, "acme-org/api")])
        .await
        .unwrap();
    let mut events = gh.events.subscribe();

    let body = gh.status(false).await;
    assert_eq!(body["connected"], false);
    assert!(gh.installation().await.is_none());
    assert!(pool_ids(&gh.pool).await.is_empty());
    match events.try_recv().expect("event emitted") {
        SystemEvent::GithubDisconnected { by_user_id } => assert!(by_user_id.is_none()),
        other => panic!("unexpected event: {other:?}"),
    }
}

/// Suspension is surfaced, not treated as an uninstall.
#[tokio::test]
async fn status_reconcile_marks_suspended_installation() {
    let gh = Gh::new(app_config).await;
    mount_app_probe(&gh.mock, "octocat").await;
    let mut installations = acme_42();
    installations[0]["suspended_at"] = json!("2026-07-01T00:00:00Z");
    mount_installation_list(&gh.mock, installations).await;
    seed_installation(&gh.pool, 42, "selected", None).await;

    let body = gh.status(false).await;
    assert_eq!(body["connected"], true);
    assert_eq!(body["suspended"], true);
    assert!(gh.installation().await.is_some());
}

/// A 401 is ambiguous (deleted App or bad key): serve last-known state and
/// mutate nothing.
#[tokio::test]
async fn status_flags_app_unreachable_on_definitive_401() {
    let gh = Gh::new(app_config).await;
    Mock::given(method("GET"))
        .and(path("/app"))
        .respond_with(ResponseTemplate::new(401))
        .mount(&gh.mock)
        .await;
    seed_manifest_app(&gh.pool, Some("octocat")).await;
    seed_installation(&gh.pool, 42, "selected", None).await;
    let mut events = gh.events.subscribe();

    let body = gh.status(false).await;
    assert_eq!(body["app_unreachable"], true);
    assert_eq!(body["stale"], false);
    assert_eq!(body["connected"], true);
    assert!(db::get_github_app(&gh.pool).await.unwrap().is_some());
    assert!(gh.installation().await.is_some());
    assert!(events.try_recv().is_err());
}

/// A transport error is not a GitHub answer.
#[tokio::test]
async fn status_serves_stale_state_on_network_error() {
    let gh = Gh::new(|_| app_config("http://127.0.0.1:1")).await;
    seed_installation(&gh.pool, 42, "selected", None).await;

    let body = gh.status(false).await;
    assert_eq!(body["stale"], true);
    assert_eq!(body["app_unreachable"], false);
    assert_eq!(body["connected"], true);
    assert!(gh.installation().await.is_some());
}

/// A second read inside the TTL is served from the snapshot with zero
/// GitHub calls; `?refresh=1` bypasses it.
#[tokio::test]
async fn status_caches_within_ttl_unless_refreshed() {
    for (refresh, probes) in [(false, 1), (true, 2)] {
        let gh = Gh::new(app_config).await;
        let app = json!({ "slug": "saturn-app", "owner": { "login": "octocat" } });
        Mock::given(method("GET"))
            .and(path("/app"))
            .respond_with(ResponseTemplate::new(200).set_body_json(app))
            .expect(probes)
            .named(format!("GET /app, refresh={refresh}"))
            .mount(&gh.mock)
            .await;
        Mock::given(method("GET"))
            .and(path("/app/installations"))
            .and(query_param("page", "1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
            .expect(probes)
            .named(format!("GET /app/installations, refresh={refresh}"))
            .mount(&gh.mock)
            .await;

        gh.status(false).await;
        gh.status(refresh).await;
    }
}

const SELECT: &str = "/api/v1/auth/github/installation";

/// A previous installation's pool must not survive into the new scope.
#[tokio::test]
async fn installation_select_saves_candidate_and_drops_old_pool() {
    let gh = Gh::new(app_config).await;
    mount_installation_list(&gh.mock, two_candidates()).await;
    mount_installation_mocks(&gh.mock, 42).await;
    seed_installation(&gh.pool, 7, "selected", None).await;
    db::set_repo_pool(&gh.pool, &[repo(9, "old/repo")])
        .await
        .unwrap();
    let mut events = gh.events.subscribe();

    let body = gh
        .alice
        .post(SELECT, json!({ "installation_id": 42 }))
        .await
        .ok();
    assert_eq!(body["account_login"], "acme-org");
    let row = gh.installation().await.unwrap();
    assert_eq!(row.installation_id, 42);
    assert_eq!(row.connected_by_user_id, Some(gh.alice_id.clone()));
    assert!(pool_ids(&gh.pool).await.is_empty());
    match events.try_recv().expect("event emitted") {
        SystemEvent::GithubConnected {
            github_login,
            by_user_id,
        } => {
            assert_eq!(github_login, "acme-org");
            assert_eq!(by_user_id, Some(gh.alice_id.clone()));
        }
        other => panic!("unexpected event: {other:?}"),
    }
}

/// Picking an installation with none connected clears first; an
/// unreadable pool record must survive that as `none`, not read as a first
/// connection that opens the default canvas to every repository.
#[tokio::test]
async fn installation_select_from_the_pick_state_keeps_an_unreadable_pool_closed() {
    let gh = Gh::new(app_config).await;
    mount_installation_list(&gh.mock, two_candidates()).await;
    mount_installation_mocks(&gh.mock, 42).await;
    assert!(gh.installation().await.is_none());
    db::set_setting(&gh.pool, db::REPO_SCOPE_KEY, "{unreadable")
        .await
        .unwrap();

    let select = json!({ "installation_id": 42 });
    gh.alice.post(SELECT, select).await.ok();
    let scope = db::get_repo_scope(&gh.pool, 42, true).await.unwrap();
    assert_eq!(scope.mode, db::RepoPoolMode::None);
    assert!(scope.repos.is_empty());
}

/// An id missing from GitHub's authenticated list cannot be grafted on.
#[tokio::test]
async fn installation_select_rejects_unknown_id() {
    let gh = Gh::new(app_config).await;
    mount_installation_list(&gh.mock, acme_42()).await;

    let reply = gh
        .alice
        .post(SELECT, json!({ "installation_id": 999 }))
        .await;
    reply.code(StatusCode::NOT_FOUND, "installation_not_found");
    assert!(gh.installation().await.is_none());
}
