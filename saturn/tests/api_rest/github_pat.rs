//! PAT auth surface: store/validate, mode toggle, forget, and status fields.

use crate::common::*;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use saturn::config::{Config, GithubConfig};
use saturn::db;
use saturn::events::SystemEvent;
use tower::ServiceExt;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// App-free config whose API base points at the mock: PAT mode must work on
/// an instance that never provisioned a GitHub App.
fn config_pat_only(mock_uri: &str) -> Config {
    Config {
        github: GithubConfig {
            api_base: mock_uri.to_string(),
            ..Default::default()
        },
        ..Default::default()
    }
}

async fn mount_user_probe(mock: &MockServer, status: u16, body: serde_json::Value) {
    Mock::given(method("GET"))
        .and(path("/user"))
        .respond_with(ResponseTemplate::new(status).set_body_json(body))
        .mount(mock)
        .await;
}

async fn seed_pat(pool: &sqlx::SqlitePool, token: &str) {
    let enc = saturn::credentials::encrypt(&test_credential_key(), token);
    db::save_github_pat(pool, &enc, "octocat", Some(7), None)
        .await
        .unwrap();
}

async fn send_json(
    app: &axum::Router,
    cookie: &str,
    method: Method,
    uri: &str,
    body: Option<serde_json::Value>,
) -> axum::response::Response {
    let builder = Request::builder()
        .method(method)
        .uri(uri)
        .header("Cookie", cookie)
        .header("Content-Type", "application/json");
    let body = match body {
        Some(b) => Body::from(b.to_string()),
        None => Body::empty(),
    };
    app.clone()
        .oneshot(builder.body(body).unwrap())
        .await
        .unwrap()
}

async fn get_status(app: &axum::Router, cookie: &str, refresh: bool) -> serde_json::Value {
    let uri = if refresh {
        "/api/v1/auth/github/status?refresh=1"
    } else {
        "/api/v1/auth/github/status"
    };
    let resp = send_json(app, cookie, Method::GET, uri, None).await;
    assert_eq!(resp.status(), StatusCode::OK);
    body_json(resp).await
}

#[tokio::test]
async fn set_pat_validates_stores_encrypted_and_activates() {
    let mock = MockServer::start().await;
    mount_user_probe(&mock, 200, serde_json::json!({"login": "octocat", "id": 7})).await;
    let (app, pool, events_tx) =
        test_app_with_config_and_events(config_pat_only(&mock.uri())).await;
    let mut events_rx = events_tx.subscribe();
    let cookie = make_test_cookie(&app, "alice").await.unwrap();

    let resp = send_json(
        &app,
        &cookie,
        Method::PUT,
        "/api/v1/auth/github/pat",
        Some(serde_json::json!({"token": "ghp_secret_token"})),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp).await;
    assert_eq!(body["login"], "octocat");

    let row = db::get_github_pat(&pool).await.unwrap().unwrap();
    assert!(row.active, "saving a PAT activates PAT auth");
    assert_eq!(row.login, "octocat");
    assert_eq!(row.user_id, Some(7));
    // Token is encrypted at rest, decryptable with the instance key.
    assert_ne!(row.enc_token, b"ghp_secret_token");
    let plain = saturn::credentials::decrypt(&test_credential_key(), &row.enc_token).unwrap();
    assert_eq!(plain, "ghp_secret_token");

    let evt = events_rx.try_recv().expect("pat_updated event emitted");
    match evt {
        SystemEvent::GithubPatUpdated { login, .. } => assert_eq!(login, "octocat"),
        other => panic!("expected GithubPatUpdated, got {other:?}"),
    }

    let status = get_status(&app, &cookie, false).await;
    assert_eq!(status["auth_mode"], "pat");
    assert_eq!(status["pat_configured"], true);
    assert_eq!(status["pat_login"], "octocat");
    assert_eq!(status["pat_invalid"], false);
    assert_eq!(status["pat_key_error"], false);
}

#[tokio::test]
async fn set_pat_rejected_token_stores_nothing() {
    let mock = MockServer::start().await;
    mount_user_probe(
        &mock,
        401,
        serde_json::json!({"message": "Bad credentials"}),
    )
    .await;
    let (app, pool) = test_app_with_config(config_pat_only(&mock.uri())).await;
    let cookie = make_test_cookie(&app, "alice").await.unwrap();

    let resp = send_json(
        &app,
        &cookie,
        Method::PUT,
        "/api/v1/auth/github/pat",
        Some(serde_json::json!({"token": "ghp_expired"})),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let body = body_json(resp).await;
    assert_eq!(body["code"], "pat_invalid");
    assert!(db::get_github_pat(&pool).await.unwrap().is_none());
}

#[tokio::test]
async fn set_pat_github_unreachable_stores_nothing() {
    let mock = MockServer::start().await;
    mount_user_probe(&mock, 500, serde_json::json!({})).await;
    let (app, pool) = test_app_with_config(config_pat_only(&mock.uri())).await;
    let cookie = make_test_cookie(&app, "alice").await.unwrap();

    let resp = send_json(
        &app,
        &cookie,
        Method::PUT,
        "/api/v1/auth/github/pat",
        Some(serde_json::json!({"token": "ghp_whatever"})),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::BAD_GATEWAY);
    assert!(db::get_github_pat(&pool).await.unwrap().is_none());
}

#[tokio::test]
async fn empty_token_is_unprocessable() {
    let mock = MockServer::start().await;
    let (app, _pool) = test_app_with_config(config_pat_only(&mock.uri())).await;
    let cookie = make_test_cookie(&app, "alice").await.unwrap();

    let resp = send_json(
        &app,
        &cookie,
        Method::PUT,
        "/api/v1/auth/github/pat",
        Some(serde_json::json!({"token": "   "})),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let body = body_json(resp).await;
    assert_eq!(body["code"], "pat_empty");
}

#[tokio::test]
async fn mode_toggles_between_app_and_pat_without_losing_the_token() {
    let mock = MockServer::start().await;
    mount_user_probe(&mock, 200, serde_json::json!({"login": "octocat", "id": 7})).await;
    let (app, pool) = test_app_with_config(config_pat_only(&mock.uri())).await;
    let cookie = make_test_cookie(&app, "alice").await.unwrap();
    seed_pat(&pool, "ghp_x").await;

    let resp = send_json(
        &app,
        &cookie,
        Method::POST,
        "/api/v1/auth/github/mode",
        Some(serde_json::json!({"mode": "app"})),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    let row = db::get_github_pat(&pool).await.unwrap().unwrap();
    assert!(!row.active, "app mode deactivates but keeps the PAT");
    let status = get_status(&app, &cookie, false).await;
    assert_eq!(status["auth_mode"], "app");
    assert_eq!(status["pat_configured"], true);
    assert_eq!(status["pat_login"], "octocat");

    let resp = send_json(
        &app,
        &cookie,
        Method::POST,
        "/api/v1/auth/github/mode",
        Some(serde_json::json!({"mode": "pat"})),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(db::get_github_pat(&pool).await.unwrap().unwrap().active);
}

#[tokio::test]
async fn mode_pat_without_stored_token_conflicts() {
    let mock = MockServer::start().await;
    let (app, _pool) = test_app_with_config(config_pat_only(&mock.uri())).await;
    let cookie = make_test_cookie(&app, "alice").await.unwrap();

    let resp = send_json(
        &app,
        &cookie,
        Method::POST,
        "/api/v1/auth/github/mode",
        Some(serde_json::json!({"mode": "pat"})),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::CONFLICT);
    let body = body_json(resp).await;
    assert_eq!(body["code"], "no_pat");
}

#[tokio::test]
async fn invalid_mode_is_unprocessable() {
    let mock = MockServer::start().await;
    let (app, _pool) = test_app_with_config(config_pat_only(&mock.uri())).await;
    let cookie = make_test_cookie(&app, "alice").await.unwrap();

    let resp = send_json(
        &app,
        &cookie,
        Method::POST,
        "/api/v1/auth/github/mode",
        Some(serde_json::json!({"mode": "oauth"})),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn delete_pat_clears_and_falls_back_to_app_mode() {
    let mock = MockServer::start().await;
    let (app, pool) = test_app_with_config(config_pat_only(&mock.uri())).await;
    let cookie = make_test_cookie(&app, "alice").await.unwrap();
    seed_pat(&pool, "ghp_x").await;

    let resp = send_json(
        &app,
        &cookie,
        Method::DELETE,
        "/api/v1/auth/github/pat",
        None,
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(db::get_github_pat(&pool).await.unwrap().is_none());
    let status = get_status(&app, &cookie, false).await;
    assert_eq!(status["auth_mode"], "app");
    assert_eq!(status["pat_configured"], false);

    let resp = send_json(
        &app,
        &cookie,
        Method::DELETE,
        "/api/v1/auth/github/pat",
        None,
    )
    .await;
    assert_eq!(resp.status(), StatusCode::CONFLICT);
}

#[tokio::test]
async fn status_flags_undecryptable_pat_as_key_error() {
    let mock = MockServer::start().await;
    let (app, pool) = test_app_with_config(config_pat_only(&mock.uri())).await;
    let cookie = make_test_cookie(&app, "alice").await.unwrap();
    // Encrypted under a different instance key: decrypt must fail closed.
    let other = saturn::credentials::CredentialKey::from_secret("other-instance");
    let enc = saturn::credentials::encrypt(&other, "ghp_x");
    db::save_github_pat(&pool, &enc, "octocat", Some(7), None)
        .await
        .unwrap();

    let status = get_status(&app, &cookie, false).await;
    assert_eq!(status["auth_mode"], "pat");
    assert_eq!(status["pat_key_error"], true);
    assert_eq!(status["pat_invalid"], false);
}

#[tokio::test]
async fn status_probe_flags_revoked_pat_but_keeps_the_row() {
    let mock = MockServer::start().await;
    mount_user_probe(
        &mock,
        401,
        serde_json::json!({"message": "Bad credentials"}),
    )
    .await;
    let (app, pool) = test_app_with_config(config_pat_only(&mock.uri())).await;
    let cookie = make_test_cookie(&app, "alice").await.unwrap();
    seed_pat(&pool, "ghp_revoked").await;

    let status = get_status(&app, &cookie, true).await;
    assert_eq!(status["auth_mode"], "pat");
    assert_eq!(status["pat_invalid"], true);
    // Definitive 401 flags, never auto-clears — replacement is explicit.
    assert!(db::get_github_pat(&pool).await.unwrap().is_some());
}

#[tokio::test]
async fn status_probe_refreshes_renamed_login() {
    let mock = MockServer::start().await;
    mount_user_probe(
        &mock,
        200,
        serde_json::json!({"login": "renamed-cat", "id": 7}),
    )
    .await;
    let (app, pool) = test_app_with_config(config_pat_only(&mock.uri())).await;
    let cookie = make_test_cookie(&app, "alice").await.unwrap();
    seed_pat(&pool, "ghp_x").await;

    let status = get_status(&app, &cookie, true).await;
    assert_eq!(status["pat_login"], "renamed-cat");
    let row = db::get_github_pat(&pool).await.unwrap().unwrap();
    assert_eq!(row.login, "renamed-cat");
}

#[tokio::test]
async fn status_flags_unreachable_probe_as_stale() {
    let mock = MockServer::start().await;
    mount_user_probe(&mock, 500, serde_json::json!({})).await;
    let (app, pool) = test_app_with_config(config_pat_only(&mock.uri())).await;
    let cookie = make_test_cookie(&app, "alice").await.unwrap();
    seed_pat(&pool, "ghp_x").await;

    let status = get_status(&app, &cookie, true).await;
    assert_eq!(status["auth_mode"], "pat");
    assert_eq!(status["pat_stale"], true);
    assert_eq!(status["pat_invalid"], false);
    // Last-known identity is served while GitHub is unreachable.
    assert_eq!(status["pat_login"], "octocat");
}

#[tokio::test]
async fn pat_routes_require_auth() {
    let mock = MockServer::start().await;
    let (app, _pool) = test_app_with_config(config_pat_only(&mock.uri())).await;

    let calls: [(Method, &str, Option<serde_json::Value>); 3] = [
        (
            Method::PUT,
            "/api/v1/auth/github/pat",
            Some(serde_json::json!({"token": "ghp_x"})),
        ),
        (Method::DELETE, "/api/v1/auth/github/pat", None),
        (
            Method::POST,
            "/api/v1/auth/github/mode",
            Some(serde_json::json!({"mode": "pat"})),
        ),
    ];
    for (method, uri, body) in calls {
        let builder = Request::builder()
            .method(method.clone())
            .uri(uri)
            .header("Content-Type", "application/json");
        let body = match body {
            Some(b) => Body::from(b.to_string()),
            None => Body::empty(),
        };
        let resp = app
            .clone()
            .oneshot(builder.body(body).unwrap())
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::UNAUTHORIZED,
            "{method} {uri} must require a session"
        );
    }
}

/// Runs `request_github_repo` through the real dispatch router.
async fn run_request_github_repo(pool: &sqlx::SqlitePool) -> saturn::tools::ToolResult {
    use saturn::config::Config;
    use saturn::credentials::CredentialKey;
    use saturn::mcp::{McpSpawnConfig, McpSupervisor};
    use saturn::skills::sync_wait;
    use saturn::tools::{execute_tool, ToolContext};
    use saturn::watcher::WatcherRuntime;
    use std::collections::HashMap;
    use tokio::sync::broadcast;

    let (tx, _rx) = broadcast::channel(64);
    let config = Config::default();
    let resolved_tiers = config.resolve_tiers().expect("default tiers resolve");
    let sandbox = saturn::tools::sandbox::SandboxPolicy::default();
    let protected_paths = saturn::tools::protected::ProtectedPaths::default();
    let credential_key = CredentialKey::from_secret("test-credential-key-at-least-32-bytes!");
    let mcp = McpSupervisor::new(pool.clone(), McpSpawnConfig::default());
    let watcher_runtime = WatcherRuntime::new();
    let interrupt_map = saturn::InterruptMap::default();
    let sync_parked = sync_wait::new_parked();
    let injected_integrations = Vec::new();
    let mcp_namespace_map: HashMap<String, (String, String)> = HashMap::new();

    let ctx = ToolContext {
        pool,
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
    execute_tool(
        &ctx,
        "request_github_repo",
        &serde_json::json!({"repo": "acme/x"}),
    )
    .await
}

#[tokio::test]
async fn request_github_repo_short_circuits_under_active_pat() {
    let mock = MockServer::start().await;
    let (_app, pool) = test_app_with_config(config_pat_only(&mock.uri())).await;
    seed_pat(&pool, "ghp_x").await;

    match run_request_github_repo(&pool).await {
        saturn::tools::ToolResult::Success(v) => {
            assert_eq!(v["status"], "already_accessible");
            assert!(v["note"]
                .as_str()
                .unwrap()
                .contains("personal access token"));
        }
        _ => panic!("expected Success(already_accessible)"),
    }
}

#[tokio::test]
async fn request_github_repo_ignores_inactive_pat() {
    let mock = MockServer::start().await;
    let (_app, pool) = test_app_with_config(config_pat_only(&mock.uri())).await;
    seed_pat(&pool, "ghp_x").await;
    db::set_github_pat_active(&pool, false).await.unwrap();

    // Falls through to the App flow — no installation connected → error.
    match run_request_github_repo(&pool).await {
        saturn::tools::ToolResult::Error(msg) => {
            assert!(msg.contains("No GitHub App is connected"), "got: {msg}");
        }
        _ => panic!("expected Error(no App connected)"),
    }
}
