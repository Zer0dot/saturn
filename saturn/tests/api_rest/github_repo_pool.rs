//! The GitHub App repo pool across canvas runtimes sharing one user store.

use super::github_auth::{
    assert_callback_redirect, extract_state_param, github_config_for_mock, location,
    seed_installation, state_cookie_header,
};
use crate::common::*;
use axum::http::{Method, StatusCode};
use axum::Router;
use saturn::api::AppState;
use saturn::config::Config;
use saturn::db;
use saturn::tools::ToolResult;
use serde_json::{json, Value};
use tower::ServiceExt;
use wiremock::matchers::{method, path, path_regex};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// The default canvas and one other over one store, one App installation
/// (id 42, repos 11 and 22) and a member logged in on both.
struct Host {
    _dir: tempfile::TempDir,
    _github: MockServer,
    config: Config,
    default: (Router, AppState),
    other: (Router, AppState),
    user_id: String,
    cookie: String,
}

async fn host() -> Host {
    let github = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path_regex(r"^/app/installations/\d+/access_tokens$"))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({
            "token": "ghs_list",
            "expires_at": "2099-01-01T00:00:00Z",
        })))
        .mount(&github)
        .await;
    Mock::given(method("GET"))
        .and(path("/installation/repositories"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "total_count": 2,
            "repositories": [
                { "id": 11, "full_name": "acme/alpha" },
                { "id": 22, "full_name": "acme/beta" },
            ],
        })))
        .mount(&github)
        .await;
    let dir = tempfile::tempdir().unwrap();
    let store = dir.path().join("user.db");
    let mut config = test_config();
    config.github = github_config_for_mock(&github.uri());
    let default =
        test_app_on_user_store(config.clone(), dir.path(), &store, db::DEFAULT_CANVAS_ID).await;
    let other = test_app_on_user_store(config.clone(), dir.path(), &store, "c-other").await;
    let cookie = make_test_cookie(&default.0, "alice").await.unwrap();
    let user_id = db::get_user_by_name(&default.1.pool, "alice")
        .await
        .unwrap()
        .unwrap()
        .id;
    seed_installation(&default.1.pool, &user_id).await;
    config.github.canvas_id = "c-other".into();
    Host {
        _dir: dir,
        _github: github,
        config,
        default,
        other,
        user_id,
        cookie,
    }
}

impl Host {
    async fn call(
        &self,
        app: &Router,
        req: axum::http::Request<axum::body::Body>,
    ) -> (StatusCode, Value) {
        let response = app.clone().oneshot(req).await.unwrap();
        let status = response.status();
        (status, body_json(response).await)
    }

    async fn put_pool(&self, app: &Router, ids: &[i64]) -> (StatusCode, Value) {
        let body = json!({ "repo_ids": ids });
        let req = json_req(Method::PUT, "/api/v1/auth/github/pool", &self.cookie, &body);
        self.call(app, req).await
    }

    async fn clear_pool(&self, app: &Router) -> (StatusCode, Value) {
        let req = req(Method::DELETE, "/api/v1/auth/github/pool", &self.cookie);
        self.call(app, req).await
    }

    /// The pool's mode and the repositories it covers, from the API.
    async fn listed(&self, app: &Router) -> (String, Vec<i64>) {
        let req = get_req("/api/v1/auth/github/repositories", &self.cookie);
        let (status, body) = self.call(app, req).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["selection_active"], body["mode"] != "all");
        let mut ids: Vec<i64> = body["repositories"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|repo| repo["in_pool"] == true)
            .map(|repo| repo["id"].as_i64().unwrap())
            .collect();
        ids.sort_unstable();
        (body["mode"].as_str().unwrap().to_string(), ids)
    }
}

async fn pool_ids(state: &AppState) -> Vec<i64> {
    db::get_repo_pool(&state.pool)
        .await
        .unwrap()
        .into_iter()
        .map(|repo| repo.id)
        .collect()
}

fn mode(body: &Value) -> &str {
    body["mode"].as_str().unwrap()
}

#[tokio::test]
async fn a_new_canvas_starts_with_no_repositories_and_default_with_all() {
    let host = host().await;
    let all = ("all".to_string(), vec![11, 22]);
    assert_eq!(host.listed(&host.default.0).await, all);
    assert_eq!(
        host.listed(&host.other.0).await,
        ("none".to_string(), vec![])
    );
}

#[tokio::test]
async fn a_pool_saved_on_one_canvas_leaves_the_others_alone() {
    let host = host().await;
    let (status, body) = host.put_pool(&host.default.0, &[22]).await;
    assert_eq!((status, mode(&body)), (StatusCode::OK, "selected"));
    assert_eq!(pool_ids(&host.default.1).await, vec![22]);
    assert_eq!(
        host.listed(&host.other.0).await,
        ("none".to_string(), vec![])
    );

    host.put_pool(&host.other.0, &[11]).await;
    let selected = |ids: Vec<i64>| ("selected".to_string(), ids);
    assert_eq!(host.listed(&host.other.0).await, selected(vec![11]));
    assert_eq!(host.listed(&host.default.0).await, selected(vec![22]));
}

#[tokio::test]
async fn every_canvas_chooses_all_or_none_explicitly() {
    let host = host().await;
    for app in [&host.default.0, &host.other.0] {
        let (status, body) = host.put_pool(app, &[]).await;
        assert_eq!((status, mode(&body)), (StatusCode::OK, "all"));
        assert_eq!(host.listed(app).await, ("all".to_string(), vec![11, 22]));

        let (status, body) = host.clear_pool(app).await;
        assert_eq!((status, mode(&body)), (StatusCode::OK, "none"));
        assert_eq!(host.listed(app).await, ("none".to_string(), vec![]));
    }
}

/// `all` is chosen only explicitly: picking every installed repository is a
/// selection, and a repository installed later joins no canvas's pool.
#[tokio::test]
async fn every_repository_picked_stays_a_selection() {
    let host = host().await;
    let selected = ("selected".to_string(), vec![11, 22]);
    for app in [&host.default.0, &host.other.0] {
        let (status, body) = host.put_pool(app, &[11, 22]).await;
        assert_eq!((status, mode(&body)), (StatusCode::OK, "selected"));
        assert_eq!(host.listed(app).await, selected);
    }

    Mock::given(method("GET"))
        .and(path("/installation/repositories"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "total_count": 3,
            "repositories": [
                { "id": 11, "full_name": "acme/alpha" },
                { "id": 22, "full_name": "acme/beta" },
                { "id": 33, "full_name": "acme/gamma" },
            ],
        })))
        .with_priority(1)
        .mount(&host._github)
        .await;
    for (app, state) in [&host.default, &host.other] {
        assert_eq!(host.listed(app).await, selected);
        let default_canvas = state.config.github.canvas_id == db::DEFAULT_CANVAS_ID;
        let scope = db::get_repo_scope(&state.pool, 42, default_canvas)
            .await
            .unwrap();
        assert_eq!(scope.mode, db::RepoPoolMode::Selected);
        assert_eq!(pool_ids(state).await, vec![11, 22]);

        let agent = create_test_agent(&state.pool, "Asker", None).await;
        let args = json!({ "repo": "acme/gamma" });
        let ToolResult::Success(asked) = exec_tool_with(
            &state.pool,
            &agent.id,
            &state.config,
            "request_github_repo",
            args,
        )
        .await
        else {
            panic!("request_github_repo failed");
        };
        assert_eq!(asked["status"], "approval_requested");
    }
}

#[tokio::test]
async fn an_installation_change_resets_the_pool_of_every_canvas() {
    let host = host().await;
    host.put_pool(&host.default.0, &[11]).await;
    host.put_pool(&host.other.0, &[22]).await;

    db::clear_github_installation(&host.default.1.pool)
        .await
        .unwrap();
    db::save_github_installation(
        &host.default.1.pool,
        43,
        "acme-org",
        Some("Organization"),
        "saturn-app",
        "saturn-app[bot]",
        Some(1),
        Some("all"),
        Some(&host.user_id),
    )
    .await
    .unwrap();
    // A selection made under the old installation covers none, never all.
    for (app, state) in [&host.default, &host.other] {
        assert_eq!(host.listed(app).await, ("none".to_string(), vec![]));
        assert!(pool_ids(state).await.is_empty());
    }
}

/// A selection whose repositories all left the installation covers none,
/// even on the default canvas, where a fresh pool is all.
#[tokio::test]
async fn a_selection_whose_repositories_left_covers_none() {
    let host = host().await;
    let (_, body) = host.put_pool(&host.default.0, &[22]).await;
    assert_eq!(mode(&body), "selected");
    Mock::given(method("GET"))
        .and(path("/installation/repositories"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "total_count": 1,
            "repositories": [{ "id": 11, "full_name": "acme/alpha" }],
        })))
        .with_priority(1)
        .mount(&host._github)
        .await;
    assert_eq!(
        host.listed(&host.default.0).await,
        ("none".to_string(), vec![])
    );
    assert!(pool_ids(&host.default.1).await.is_empty());
}

#[tokio::test]
async fn the_app_is_set_up_and_connected_from_the_default_canvas_only() {
    let host = host().await;
    for uri in ["/api/v1/auth/github/app/new", "/api/v1/auth/github/start"] {
        let (status, body) = host.call(&host.other.0, get_req(uri, &host.cookie)).await;
        assert_eq!(status, StatusCode::CONFLICT, "{uri}");
        assert_eq!(body["code"], "github_default_canvas_only", "{uri}");
    }
    // Control: the default canvas gets past the check (the App is already set up).
    let (status, body) = host
        .call(
            &host.default.0,
            get_req("/api/v1/auth/github/app/new", &host.cookie),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["code"], "github_already_provisioned");
    let response = host
        .default
        .0
        .clone()
        .oneshot(get_req("/api/v1/auth/github/start", &host.cookie))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
}

/// An agent on a canvas with no repositories asks for one; once approved,
/// that agent alone has it.
#[tokio::test]
async fn an_approved_request_grants_one_agent_a_repository_on_an_empty_canvas() {
    let host = host().await;
    let pool = &host.other.1.pool;
    let asker = create_test_agent(pool, "Asker", None).await;
    let bystander = create_test_agent(pool, "Bystander", None).await;

    let (events, mut received) = tokio::sync::broadcast::channel(8);
    let args = json!({ "repo": "acme/beta" });
    let ToolResult::Success(asked) = exec_tool_with_events(
        pool,
        &asker.id,
        &host.config,
        "request_github_repo",
        args,
        &events,
    )
    .await
    else {
        panic!("request_github_repo failed");
    };
    assert_eq!(asked["status"], "approval_requested");
    let persisted = db::get_callback(pool, asked["callback_id"].as_str().unwrap())
        .await
        .unwrap()
        .unwrap();
    let event = std::iter::from_fn(|| received.try_recv().ok())
        .find(|event| event.event_name() == "agent.ask_user")
        .expect("live user ask");
    let wire = serde_json::to_value(event).unwrap();
    assert_eq!(wire["callback_id"], persisted.id);
    assert_eq!(wire["purpose"], "github_repo_grant");
    assert_eq!(wire["purpose"].as_str(), persisted.purpose.as_deref());
    assert!(wire.get("purpose_ref").is_none());

    let answer = json!({ "payload": "Approve", "callback_id": asked["callback_id"] });
    let uri = format!("/api/v1/agents/{}/inbox", asker.id);
    let (status, _) = host
        .call(
            &host.other.0,
            json_req(Method::POST, &uri, &host.cookie, &answer),
        )
        .await;
    assert!(status.is_success(), "{status}");

    let granted = db::get_agent_repo_extras(pool, &asker.id).await.unwrap();
    assert_eq!(
        granted.iter().map(|repo| repo.id).collect::<Vec<_>>(),
        vec![22]
    );
    assert!(db::get_agent_repo_extras(pool, &bystander.id)
        .await
        .unwrap()
        .is_empty());
    assert_eq!(
        host.listed(&host.other.0).await,
        ("none".to_string(), vec![])
    );

    // With the pool open to every repository there is nothing left to ask for.
    host.put_pool(&host.other.0, &[]).await;
    let args = json!({ "repo": "acme/alpha" });
    let ToolResult::Success(asked) = exec_tool_with(
        pool,
        &bystander.id,
        &host.config,
        "request_github_repo",
        args,
    )
    .await
    else {
        panic!("request_github_repo failed");
    };
    assert_eq!(asked["status"], "already_accessible");
}

/// Approving an agent's repository request is a GitHub change like any
/// other. A member who connected nothing gets the refusal as the recorded
/// answer (shown to them and delivered to the agent), and nothing is
/// granted, even on a canvas with no repositories; the connector's
/// approval grants.
#[tokio::test]
async fn only_the_connector_approves_a_repository_request() {
    let host = host().await;
    let bob = bob(&host).await;
    let pool = &host.other.1.pool;
    assert_eq!(
        host.listed(&host.other.0).await,
        ("none".to_string(), vec![])
    );
    let asker = create_test_agent(pool, "Asker", None).await;
    let uri = format!("/api/v1/agents/{}/inbox", asker.id);
    let ask = || async {
        let args = json!({ "repo": "acme/beta" });
        let ToolResult::Success(asked) =
            exec_tool_with(pool, &asker.id, &host.config, "request_github_repo", args).await
        else {
            panic!("request_github_repo failed");
        };
        assert_eq!(asked["status"], "approval_requested");
        asked["callback_id"].as_str().unwrap().to_string()
    };
    let refusal = "Not approved: only the person who connected GitHub can approve repo access.";

    let (status, can) = capabilities(&host, &host.other.0, &bob).await;
    assert_eq!(
        (&status["grant_repo"], &can["grant_repo"]),
        (&json!(false), &json!(false))
    );
    let callback_id = ask().await;
    let answer = json!({ "payload": "Approve", "callback_id": callback_id });
    let (status, message) = host
        .call(&host.other.0, json_req(Method::POST, &uri, &bob, &answer))
        .await;
    assert!(status.is_success(), "{status}");
    let delivered = message["payload"].as_str().unwrap();
    assert!(
        delivered.ends_with(&format!("Answer: {refusal}")),
        "{delivered}"
    );
    let callback = db::get_callback(pool, &callback_id).await.unwrap().unwrap();
    assert_eq!(callback.response_payload.as_deref(), Some(refusal));
    assert!(db::get_agent_repo_extras(pool, &asker.id)
        .await
        .unwrap()
        .is_empty());
    assert!(db::get_repo_pool(pool).await.unwrap().is_empty());

    let callback_id = ask().await;
    let answer = json!({ "payload": "Approve", "callback_id": callback_id });
    let (status, message) = host
        .call(
            &host.other.0,
            json_req(Method::POST, &uri, &host.cookie, &answer),
        )
        .await;
    assert!(status.is_success(), "{status}");
    assert!(message["payload"]
        .as_str()
        .unwrap()
        .ends_with("Answer: Approve"));
    let granted = db::get_agent_repo_extras(pool, &asker.id).await.unwrap();
    assert_eq!(
        granted.iter().map(|repo| repo.id).collect::<Vec<_>>(),
        vec![22]
    );
}

async fn clear_as(host: &Host, cookie: &str) -> (StatusCode, Value) {
    let uri = "/api/v1/auth/github/pool";
    as_user(host, &host.other.0, cookie, Method::DELETE, uri, None).await
}

/// Bob is a member of both canvases but connected nothing.
async fn bob(host: &Host) -> String {
    make_test_cookie(&host.default.0, "bob").await.unwrap()
}

async fn as_user(
    host: &Host,
    app: &Router,
    cookie: &str,
    method: Method,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let request = match body {
        Some(body) => json_req(method, uri, cookie, &body),
        None => req(method, uri, cookie),
    };
    host.call(app, request).await
}

/// The `can` reported by the status and the repository listing.
async fn capabilities(host: &Host, app: &Router, cookie: &str) -> (Value, Value) {
    let status = host.call(app, get_req("/api/v1/auth/github/status", cookie));
    let listing = host.call(app, get_req("/api/v1/auth/github/repositories", cookie));
    (
        status.await.1["can"].clone(),
        listing.await.1["can"].clone(),
    )
}

/// Every capability `allowed`, except those in `flipped`.
fn capabilities_but(allowed: bool, flipped: &[&str]) -> Value {
    let names = [
        "install",
        "pool_edit",
        "select_installation",
        "disconnect",
        "forget_app",
        "pat_save",
        "pat_remove",
        "pat_mode",
        "grant_repo",
        "install_default",
    ];
    names
        .iter()
        .map(|name| (name.to_string(), json!(allowed != flipped.contains(name))))
        .collect::<serde_json::Map<_, _>>()
        .into()
}

fn all() -> Value {
    capabilities_but(true, &[])
}

/// Changes to what every canvas shares, made from the default canvas only.
const DEFAULT_CANVAS_ONLY: [&str; 7] = [
    "install",
    "select_installation",
    "disconnect",
    "forget_app",
    "pat_save",
    "pat_remove",
    "pat_mode",
];

/// What whoever may change everything may change off the default canvas.
fn all_off_default() -> Value {
    capabilities_but(true, &DEFAULT_CANVAS_ONLY)
}

fn default_canvas_only(response: &(StatusCode, Value)) -> bool {
    response.0 == StatusCode::CONFLICT && response.1["code"] == "github_default_canvas_only"
}

fn refused(response: (StatusCode, Value)) -> bool {
    response.0 == StatusCode::FORBIDDEN && response.1["code"] == "github_not_manager"
}

/// Every gated endpoint, called directly as a member who connected
/// nothing, is refused on the default canvas and on another one.
#[tokio::test]
async fn only_the_connector_changes_the_github_setup_on_any_canvas() {
    let host = host().await;
    let bob = bob(&host).await;
    let key = test_credential_key();
    let pat = saturn::credentials::encrypt(&key, "ghp_alice");
    let pool = &host.default.1.pool;
    db::save_github_pat(pool, &pat, "alice-gh", Some(7), Some(&host.user_id))
        .await
        .unwrap();
    let app_key = saturn::credentials::encrypt(&key, super::github_auth::TEST_KEY);
    db::save_github_app(
        pool,
        123456,
        "saturn-app",
        None,
        &app_key,
        None,
        None,
        Some("manifest"),
        None,
        Some(&host.user_id),
    )
    .await
    .unwrap();
    let pool = Some(json!({ "repo_ids": [11] }));
    let changes: [(Method, &str, Option<Value>); 10] = [
        (Method::GET, "/api/v1/auth/github/app/new", None),
        (Method::GET, "/api/v1/auth/github/start", None),
        (Method::PUT, "/api/v1/auth/github/pool", pool),
        (Method::DELETE, "/api/v1/auth/github/pool", None),
        (Method::POST, "/api/v1/auth/github/disconnect", None),
        (Method::POST, "/api/v1/auth/github/app/deprovision", None),
        (
            Method::POST,
            "/api/v1/auth/github/installation",
            Some(json!({ "installation_id": 43 })),
        ),
        (
            Method::PUT,
            "/api/v1/auth/github/pat",
            Some(json!({ "token": "ghp_bob" })),
        ),
        (Method::DELETE, "/api/v1/auth/github/pat", None),
        (
            Method::POST,
            "/api/v1/auth/github/mode",
            Some(json!({ "mode": "app" })),
        ),
    ];
    for app in [&host.default.0, &host.other.0] {
        for (method, uri, body) in changes.clone() {
            let response = as_user(&host, app, &bob, method.clone(), uri, body).await;
            assert!(refused(response.clone()), "{method} {uri}: {response:?}");
        }
        let nothing = capabilities_but(false, &[]);
        assert_eq!(
            capabilities(&host, app, &bob).await,
            (nothing.clone(), nothing)
        );

        let (status, body) = host.put_pool(app, &[11]).await;
        assert_eq!((status, mode(&body)), (StatusCode::OK, "selected"));
        let on_default = std::ptr::eq(app, &host.default.0);
        let switched = as_user(
            &host,
            app,
            &host.cookie,
            Method::POST,
            "/api/v1/auth/github/mode",
            Some(json!({ "mode": "app" })),
        )
        .await;
        assert!(on_default == (switched.0 == StatusCode::OK), "{switched:?}");
        // Shared changes happen on the default canvas only, connector or
        // not; `install_default` still tells the connector elsewhere that
        // they may install from there (bob's is false above).
        let mine = if on_default { all() } else { all_off_default() };
        assert_eq!(
            capabilities(&host, app, &host.cookie).await,
            (mine.clone(), mine)
        );
    }
    assert_eq!(pool_ids(&host.default.1).await, vec![11]);
    assert_eq!(pool_ids(&host.other.1).await, vec![11]);
    let stored = db::get_github_pat(&host.default.1.pool)
        .await
        .unwrap()
        .expect("the connector's PAT survives");
    assert_eq!(
        (
            stored.login.as_str(),
            stored.connected_by_user_id.as_deref()
        ),
        ("alice-gh", Some(host.user_id.as_str()))
    );
}

/// The App, its installation and the PAT serve every canvas, so even whoever
/// connected them changes them from the default canvas only; off it each
/// change is refused before anything is written.
#[tokio::test]
async fn shared_github_changes_are_made_from_the_default_canvas_only() {
    let host = host().await;
    let key = test_credential_key();
    let pool = &host.default.1.pool;
    let pat = saturn::credentials::encrypt(&key, "ghp_alice");
    db::save_github_pat(pool, &pat, "alice-gh", Some(7), Some(&host.user_id))
        .await
        .unwrap();
    let app_key = saturn::credentials::encrypt(&key, super::github_auth::TEST_KEY);
    db::save_github_app(
        pool,
        123456,
        "saturn-app",
        None,
        &app_key,
        None,
        None,
        Some("manifest"),
        None,
        Some(&host.user_id),
    )
    .await
    .unwrap();
    let changes: [(Method, &str, Option<Value>); 6] = [
        (
            Method::PUT,
            "/api/v1/auth/github/pat",
            Some(json!({ "token": "ghp_new" })),
        ),
        (
            Method::POST,
            "/api/v1/auth/github/mode",
            Some(json!({ "mode": "app" })),
        ),
        (
            Method::POST,
            "/api/v1/auth/github/installation",
            Some(json!({ "installation_id": 43 })),
        ),
        (Method::DELETE, "/api/v1/auth/github/pat", None),
        (Method::POST, "/api/v1/auth/github/disconnect", None),
        (Method::POST, "/api/v1/auth/github/app/deprovision", None),
    ];
    let unchanged = || async {
        let pat = db::get_github_pat(pool).await.unwrap().expect("PAT kept");
        let installation = db::get_github_installation(pool).await.unwrap();
        let app = db::get_github_app(pool).await.unwrap();
        (
            pat.login,
            pat.active,
            installation.map(|i| i.installation_id),
            app.is_some(),
        )
    };
    let before = unchanged().await;
    for (method, uri, body) in changes.clone() {
        let response = as_user(
            &host,
            &host.other.0,
            &host.cookie,
            method.clone(),
            uri,
            body,
        )
        .await;
        assert!(
            default_canvas_only(&response),
            "{method} {uri}: {response:?}"
        );
    }
    assert_eq!(unchanged().await, before);

    // On the default canvas the same calls get past the check (they may
    // still fail on GitHub's side, which the fake doesn't serve).
    for (method, uri, body) in changes {
        let response = as_user(
            &host,
            &host.default.0,
            &host.cookie,
            method.clone(),
            uri,
            body,
        )
        .await;
        assert!(
            response.0 != StatusCode::FORBIDDEN && !default_canvas_only(&response),
            "{method} {uri}: {response:?}"
        );
        if uri.ends_with("/mode") || method == Method::DELETE {
            assert_eq!(response.0, StatusCode::OK, "{method} {uri}: {response:?}");
        }
    }
    assert!(db::get_github_pat(pool).await.unwrap().is_none());
}

/// With no connector recorded on the installation, whoever set up the App
/// manages it; with nobody recorded anywhere, every member does.
#[tokio::test]
async fn an_unrecorded_connector_falls_back_to_the_app_then_to_every_member() {
    let host = host().await;
    let bob = bob(&host).await;
    let state = &host.default.1;
    sqlx::query("UPDATE github_installation SET connected_by_user_id = NULL")
        .execute(&state.pool)
        .await
        .unwrap();
    let enc = saturn::credentials::encrypt(&test_credential_key(), super::github_auth::TEST_KEY);
    db::save_github_app(
        &state.pool,
        123456,
        "saturn-app",
        None,
        &enc,
        None,
        None,
        Some("manifest"),
        None,
        Some(&host.user_id),
    )
    .await
    .unwrap();

    assert!(refused(clear_as(&host, &bob).await));
    let forget = as_user(
        &host,
        &host.default.0,
        &bob,
        Method::POST,
        "/api/v1/auth/github/app/deprovision",
        None,
    )
    .await;
    assert!(refused(forget));
    assert_eq!(clear_as(&host, &host.cookie).await.0, StatusCode::OK);

    sqlx::query("UPDATE github_app SET connected_by_user_id = NULL")
        .execute(&state.pool)
        .await
        .unwrap();
    assert_eq!(clear_as(&host, &bob).await.0, StatusCode::OK);
    // No PAT yet either: anyone may save the first one. Install is
    // offered on the default canvas only.
    assert_eq!(
        capabilities(&host, &host.default.0, &bob).await,
        (all(), all())
    );
    let off_default = all_off_default();
    assert_eq!(
        capabilities(&host, &host.other.0, &bob).await,
        (off_default.clone(), off_default)
    );
}

/// GitHub's callback carries the installation id in its query, so a member
/// who started an install while nobody was recorded still cannot finish it
/// once someone else has connected GitHub.
#[tokio::test]
async fn a_member_cannot_complete_an_install_someone_else_now_manages() {
    let host = host().await;
    let bob = bob(&host).await;
    let pool = &host.default.1.pool;
    sqlx::query("UPDATE github_installation SET connected_by_user_id = NULL")
        .execute(pool)
        .await
        .unwrap();
    let start = host
        .default
        .0
        .clone()
        .oneshot(get_req("/api/v1/auth/github/start", &bob))
        .await
        .unwrap();
    assert!(start.status().is_redirection(), "{}", start.status());
    let state = extract_state_param(&location(&start)).unwrap();
    let cookie = format!("{bob}; {}", state_cookie_header(&start).unwrap());

    sqlx::query("UPDATE github_installation SET connected_by_user_id = ?")
        .bind(&host.user_id)
        .execute(pool)
        .await
        .unwrap();
    let uri = format!("/api/v1/auth/github/callback?installation_id=43&state={state}");
    let callback = host
        .default
        .0
        .clone()
        .oneshot(get_req(&uri, &cookie))
        .await
        .unwrap();
    assert_callback_redirect(&callback, "error", Some("github_not_manager"));
    let installation = db::get_github_installation(pool).await.unwrap().unwrap();
    assert_eq!(
        (
            installation.installation_id,
            installation.connected_by_user_id
        ),
        (42, Some(host.user_id.clone()))
    );
}

/// A saved PAT is active at once and wins over the App on every canvas, so
/// a member may not add the first one over someone else's App setup.
#[tokio::test]
async fn a_first_pat_cannot_override_someone_elses_app() {
    let host = host().await;
    let bob = bob(&host).await;
    let pool = &host.default.1.pool;
    for app in [&host.default.0, &host.other.0] {
        let save = as_user(
            &host,
            app,
            &bob,
            Method::PUT,
            "/api/v1/auth/github/pat",
            Some(json!({ "token": "ghp_bob" })),
        )
        .await;
        assert!(refused(save.clone()), "{save:?}");
        let (status, can) = capabilities(&host, app, &bob).await;
        assert_eq!(
            (status["pat_save"].clone(), can["pat_save"].clone()),
            (json!(false), json!(false))
        );
    }
    assert!(db::get_github_pat(pool).await.unwrap().is_none());

    // With no installation connector, whoever set up the App decides.
    sqlx::query("UPDATE github_installation SET connected_by_user_id = NULL")
        .execute(pool)
        .await
        .unwrap();
    let enc = saturn::credentials::encrypt(&test_credential_key(), super::github_auth::TEST_KEY);
    db::save_github_app(
        pool,
        123456,
        "saturn-app",
        None,
        &enc,
        None,
        None,
        Some("manifest"),
        None,
        Some(&host.user_id),
    )
    .await
    .unwrap();
    let save_as_bob = |app| {
        as_user(
            &host,
            app,
            &bob,
            Method::PUT,
            "/api/v1/auth/github/pat",
            Some(json!({ "token": "ghp_bob" })),
        )
    };
    for app in [&host.default.0, &host.other.0] {
        let save = save_as_bob(app).await;
        assert!(refused(save.clone()), "{save:?}");
        let (status, can) = capabilities(&host, app, &bob).await;
        assert_eq!(
            (&status["pat_save"], &can["pat_save"]),
            (&json!(false), &json!(false))
        );
    }
    assert!(db::get_github_pat(pool).await.unwrap().is_none());

    // With nobody recorded for the installation or the App, anyone may.
    sqlx::query("UPDATE github_app SET connected_by_user_id = NULL")
        .execute(pool)
        .await
        .unwrap();
    let (status, _) = capabilities(&host, &host.default.0, &bob).await;
    assert_eq!(status["pat_save"], json!(true));
    // GitHub's token check then decides; the gate does not refuse.
    let save = save_as_bob(&host.default.0).await;
    assert!(
        !refused(save.clone()) && !default_canvas_only(&save),
        "{save:?}"
    );
}
