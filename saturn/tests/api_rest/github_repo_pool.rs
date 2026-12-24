//! The GitHub App repo pool across canvas runtimes sharing one user store.

use super::github_kit::*;
use super::support::user_id;
use crate::common::*;
use axum::http::{Method, StatusCode};
use axum::Router;
use saturn::api::AppState;
use saturn::config::Config;
use saturn::db;
use saturn::events::EventBus;
use serde_json::{json, Value};
use wiremock::MockServer;

const POOL: &str = "/api/v1/auth/github/pool";
const PAT: &str = "/api/v1/auth/github/pat";
const MODE: &str = "/api/v1/auth/github/mode";
const DEPROVISION: &str = "/api/v1/auth/github/app/deprovision";
const SELECT: &str = "/api/v1/auth/github/installation";

/// The default canvas and one other over one store, one App installation
/// (id 42, repos 11 and 22) and alice, its connector, logged in on both.
struct Host {
    _dir: tempfile::TempDir,
    github: MockServer,
    /// The other canvas's config.
    config: Config,
    default: (Router, AppState),
    other: (Router, AppState),
    user_id: String,
    cookie: String,
}

async fn host() -> Host {
    let github = MockServer::start().await;
    mount_repos(&github, 42, &[(11, "acme/alpha"), (22, "acme/beta")]).await;
    let dir = tempfile::tempdir().unwrap();
    let store = dir.path().join("user.db");
    let mut config = test_config();
    config.github = app_config(&github.uri());
    let default =
        test_app_on_user_store(config.clone(), dir.path(), &store, db::DEFAULT_CANVAS_ID).await;
    let other = test_app_on_user_store(config.clone(), dir.path(), &store, "c-other").await;
    let cookie = make_test_cookie(&default.0, "alice").await.unwrap();
    let user_id = user_id(&default.1.pool, "alice").await;
    seed_installation(&default.1.pool, 42, "selected", Some(&user_id)).await;
    config.github.canvas_id = "c-other".into();
    Host {
        _dir: dir,
        github,
        config,
        default,
        other,
        user_id,
        cookie,
    }
}

impl Host {
    fn alice(&self, app: &Router) -> Api {
        Api::new(app, &self.cookie)
    }

    /// Bob is a member of both canvases but connected nothing.
    async fn bob(&self) -> String {
        make_test_cookie(&self.default.0, "bob").await.unwrap()
    }

    async fn put_pool(&self, app: &Router, ids: &[i64]) -> Reply {
        let body = json!({ "repo_ids": ids });
        self.alice(app).put(POOL, body).await
    }

    /// The pool's mode and the repositories it covers, from the API.
    async fn listed(&self, app: &Router) -> (String, Vec<i64>) {
        let body = self
            .alice(app)
            .get("/api/v1/auth/github/repositories")
            .await
            .ok();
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

    /// Replaces the installation's repository list.
    async fn installed(&self, repos: &[(i64, &str)]) {
        self.github.reset().await;
        mount_repos(&self.github, 42, repos).await;
    }

    async fn request_repo(&self, pool: &sqlx::SqlitePool, agent_id: &str, repo: &str) -> Value {
        let args = json!({ "repo": repo });
        exec_tool_with(pool, agent_id, &self.config, "request_github_repo", args)
            .await
            .ok()
    }
}

fn none() -> (String, Vec<i64>) {
    ("none".to_string(), vec![])
}

fn selected(ids: &[i64]) -> (String, Vec<i64>) {
    ("selected".to_string(), ids.to_vec())
}

/// The pool's mode after a 200.
#[track_caller]
fn mode(reply: Reply) -> String {
    reply.ok()["mode"].as_str().unwrap().to_string()
}

#[tokio::test]
async fn a_new_canvas_starts_with_no_repositories_and_default_with_all() {
    let host = host().await;
    let all = ("all".to_string(), vec![11, 22]);
    assert_eq!(host.listed(&host.default.0).await, all);
    assert_eq!(host.listed(&host.other.0).await, none());
}

#[tokio::test]
async fn a_pool_saved_on_one_canvas_leaves_the_others_alone() {
    let host = host().await;
    assert_eq!(
        mode(host.put_pool(&host.default.0, &[22]).await),
        "selected"
    );
    assert_eq!(pool_ids(&host.default.1.pool).await, vec![22]);
    assert_eq!(host.listed(&host.other.0).await, none());

    host.put_pool(&host.other.0, &[11]).await;
    assert_eq!(host.listed(&host.other.0).await, selected(&[11]));
    assert_eq!(host.listed(&host.default.0).await, selected(&[22]));
}

#[tokio::test]
async fn every_canvas_chooses_all_or_none_explicitly() {
    let host = host().await;
    for app in [&host.default.0, &host.other.0] {
        assert_eq!(mode(host.put_pool(app, &[]).await), "all");
        assert_eq!(host.listed(app).await, ("all".to_string(), vec![11, 22]));

        assert_eq!(mode(host.alice(app).delete(POOL).await), "none");
        assert_eq!(host.listed(app).await, none());
    }
}

/// `all` is chosen only explicitly: picking every installed repository is a
/// selection, and a repository installed later joins no canvas's pool.
#[tokio::test]
async fn every_repository_picked_stays_a_selection() {
    let host = host().await;
    for app in [&host.default.0, &host.other.0] {
        assert_eq!(mode(host.put_pool(app, &[11, 22]).await), "selected");
        assert_eq!(host.listed(app).await, selected(&[11, 22]));
    }

    let gamma = [(11, "acme/alpha"), (22, "acme/beta"), (33, "acme/gamma")];
    host.installed(&gamma).await;
    for (app, state) in [&host.default, &host.other] {
        assert_eq!(host.listed(app).await, selected(&[11, 22]));
        let default_canvas = state.config.github.canvas_id == db::DEFAULT_CANVAS_ID;
        let scope = db::get_repo_scope(&state.pool, 42, default_canvas)
            .await
            .unwrap();
        assert_eq!(scope.mode, db::RepoPoolMode::Selected);
        assert_eq!(pool_ids(&state.pool).await, vec![11, 22]);

        let agent = create_test_agent(&state.pool, "Asker", None).await;
        let args = json!({ "repo": "acme/gamma" });
        let tool = "request_github_repo";
        let asked = exec_tool_with(&state.pool, &agent.id, &state.config, tool, args).await;
        assert_eq!(asked.ok()["status"], "approval_requested");
    }
}

/// A selection made under the old installation covers none, never all.
#[tokio::test]
async fn an_installation_change_resets_the_pool_of_every_canvas() {
    let host = host().await;
    host.put_pool(&host.default.0, &[11]).await;
    host.put_pool(&host.other.0, &[22]).await;

    let pool = &host.default.1.pool;
    db::clear_github_installation(pool).await.unwrap();
    seed_installation(pool, 43, "all", Some(&host.user_id)).await;
    mount_repos(&host.github, 43, &[(11, "acme/alpha"), (22, "acme/beta")]).await;
    for (app, state) in [&host.default, &host.other] {
        assert_eq!(host.listed(app).await, none());
        assert!(pool_ids(&state.pool).await.is_empty());
    }
}

/// A selection whose repositories all left the installation covers none,
/// even on the default canvas, where a fresh pool is all.
#[tokio::test]
async fn a_selection_whose_repositories_left_covers_none() {
    let host = host().await;
    assert_eq!(
        mode(host.put_pool(&host.default.0, &[22]).await),
        "selected"
    );
    host.installed(&[(11, "acme/alpha")]).await;
    assert_eq!(host.listed(&host.default.0).await, none());
    assert!(pool_ids(&host.default.1.pool).await.is_empty());
}

#[tokio::test]
async fn the_app_is_set_up_and_connected_from_the_default_canvas_only() {
    let host = host().await;
    let other = host.alice(&host.other.0);
    for uri in ["/api/v1/auth/github/app/new", "/api/v1/auth/github/start"] {
        let reply = other.get(uri).await;
        reply.code(StatusCode::CONFLICT, "github_default_canvas_only");
    }
    // Control: the default canvas gets past the check (the App is already set up).
    let default = host.alice(&host.default.0);
    let reply = default.get("/api/v1/auth/github/app/new").await;
    reply.code(StatusCode::CONFLICT, "github_already_provisioned");
    let reply = default.get("/api/v1/auth/github/start").await;
    reply.is(StatusCode::SEE_OTHER);
}

/// An agent on a canvas with no repositories asks for one; once approved,
/// that agent alone has it.
#[tokio::test]
async fn an_approved_request_grants_one_agent_a_repository_on_an_empty_canvas() {
    let host = host().await;
    let pool = &host.other.1.pool;
    let asker = create_test_agent(pool, "Asker", None).await;
    let bystander = create_test_agent(pool, "Bystander", None).await;

    let (events, mut received) = EventBus::channel(8);
    let args = json!({ "repo": "acme/beta" });
    let tool = "request_github_repo";
    let asked = exec_tool_with_events(pool, &asker.id, &host.config, tool, args, &events)
        .await
        .ok();
    assert_eq!(asked["status"], "approval_requested");
    let persisted = callback_row(pool, asked["callback_id"].as_str().unwrap()).await;
    let event = drain(&mut received)
        .into_iter()
        .find(|event| event.event_name() == "agent.ask_user")
        .expect("live user ask");
    let wire = serde_json::to_value(event).unwrap();
    assert_eq!(wire["callback_id"], persisted.id);
    assert_eq!(wire["purpose"], "github_repo_grant");
    assert_eq!(wire["purpose"].as_str(), persisted.purpose.as_deref());
    assert!(wire.get("purpose_ref").is_none());

    let answer = json!({ "payload": "Approve", "callback_id": asked["callback_id"] });
    let uri = format!("/api/v1/agents/{}/inbox", asker.id);
    let reply = host.alice(&host.other.0).post(&uri, answer).await;
    assert!(reply.status.is_success(), "{}", reply.status);

    assert_eq!(extra_ids(pool, &asker.id).await, vec![22]);
    assert!(extra_ids(pool, &bystander.id).await.is_empty());
    assert_eq!(host.listed(&host.other.0).await, none());

    // With the pool open to every repository there is nothing left to ask for.
    host.put_pool(&host.other.0, &[]).await;
    let asked = host.request_repo(pool, &bystander.id, "acme/alpha").await;
    assert_eq!(asked["status"], "already_accessible");
}

/// The `can` reported by the status and the repository listing.
async fn capabilities(app: &Router, cookie: &str) -> (Value, Value) {
    let api = Api::new(app, cookie);
    let status = api.get("/api/v1/auth/github/status").await;
    let listing = api.get("/api/v1/auth/github/repositories").await;
    (status.body["can"].clone(), listing.body["can"].clone())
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

#[track_caller]
fn refused(reply: Reply) {
    reply.code(StatusCode::FORBIDDEN, "github_not_manager");
}

fn default_canvas_only(reply: &Reply) -> bool {
    reply.status == StatusCode::CONFLICT && reply.body["code"] == "github_default_canvas_only"
}

/// Approving an agent's repository request is a GitHub change like any
/// other. A member who connected nothing gets the refusal as the recorded
/// answer (shown to them and delivered to the agent), and nothing is
/// granted, even on a canvas with no repositories; the connector's
/// approval grants.
#[tokio::test]
async fn only_the_connector_approves_a_repository_request() {
    let host = host().await;
    let bob = host.bob().await;
    let pool = &host.other.1.pool;
    assert_eq!(host.listed(&host.other.0).await, none());
    let asker = create_test_agent(pool, "Asker", None).await;
    let uri = format!("/api/v1/agents/{}/inbox", asker.id);
    let ask = || async {
        let asked = host.request_repo(pool, &asker.id, "acme/beta").await;
        assert_eq!(asked["status"], "approval_requested");
        asked["callback_id"].as_str().unwrap().to_string()
    };
    let refusal = "Not approved: only the person who connected GitHub can approve repo access.";

    let (status, can) = capabilities(&host.other.0, &bob).await;
    assert_eq!(
        (&status["grant_repo"], &can["grant_repo"]),
        (&json!(false), &json!(false))
    );
    for (cookie, answer) in [(&bob, refusal), (&host.cookie, "Approve")] {
        let callback_id = ask().await;
        let approve = json!({ "payload": "Approve", "callback_id": callback_id });
        let reply = Api::new(&host.other.0, cookie).post(&uri, approve).await;
        assert!(reply.status.is_success(), "{answer}: {}", reply.status);
        let delivered = reply.body["payload"].as_str().unwrap();
        assert!(
            delivered.ends_with(&format!("Answer: {answer}")),
            "{delivered}"
        );
        if answer == refusal {
            let callback = callback_row(pool, &callback_id).await;
            assert_eq!(callback.response_payload.as_deref(), Some(refusal));
            assert!(extra_ids(pool, &asker.id).await.is_empty());
            assert!(pool_ids(pool).await.is_empty());
        }
    }
    assert_eq!(extra_ids(pool, &asker.id).await, vec![22]);
}

/// Every GitHub change endpoint, with a body where it takes one.
fn changes() -> [(Method, &'static str, Option<Value>); 10] {
    [
        (Method::GET, "/api/v1/auth/github/app/new", None),
        (Method::GET, "/api/v1/auth/github/start", None),
        (Method::PUT, POOL, Some(json!({ "repo_ids": [11] }))),
        (Method::DELETE, POOL, None),
        (Method::POST, "/api/v1/auth/github/disconnect", None),
        (Method::POST, DEPROVISION, None),
        (Method::POST, SELECT, Some(json!({ "installation_id": 43 }))),
        (Method::PUT, PAT, Some(json!({ "token": "ghp_bob" }))),
        (Method::DELETE, PAT, None),
        (Method::POST, MODE, Some(json!({ "mode": "app" }))),
    ]
}

/// alice's PAT plus a manifest App she set up, on the default canvas.
async fn seed_pat_and_app(host: &Host) {
    let pool = &host.default.1.pool;
    let pat = saturn::credentials::encrypt(&test_credential_key(), "ghp_alice");
    db::save_github_pat(pool, &pat, "alice-gh", Some(7), Some(&host.user_id))
        .await
        .unwrap();
    seed_app(pool, 123456, &readable_key(), None, Some(&host.user_id)).await;
}

/// Every gated endpoint, called directly as a member who connected
/// nothing, is refused on the default canvas and on another one.
#[tokio::test]
async fn only_the_connector_changes_the_github_setup_on_any_canvas() {
    let host = host().await;
    let bob = host.bob().await;
    seed_pat_and_app(&host).await;
    for app in [&host.default.0, &host.other.0] {
        for (method, uri, body) in changes() {
            refused(Api::new(app, &bob).call(method, uri, body).await);
        }
        let nothing = capabilities_but(false, &[]);
        assert_eq!(capabilities(app, &bob).await, (nothing.clone(), nothing));

        assert_eq!(mode(host.put_pool(app, &[11]).await), "selected");
        let on_default = std::ptr::eq(app, &host.default.0);
        let switch = json!({ "mode": "app" });
        let switched = host.alice(app).post(MODE, switch).await;
        assert_eq!(
            on_default,
            switched.status == StatusCode::OK,
            "{}",
            switched.text
        );
        // Shared changes happen on the default canvas only, connector or
        // not; `install_default` still tells the connector elsewhere that
        // they may install from there (bob's is false above).
        let mine = if on_default { all() } else { all_off_default() };
        assert_eq!(capabilities(app, &host.cookie).await, (mine.clone(), mine));
    }
    assert_eq!(pool_ids(&host.default.1.pool).await, vec![11]);
    assert_eq!(pool_ids(&host.other.1.pool).await, vec![11]);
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
    seed_pat_and_app(&host).await;
    let pool = &host.default.1.pool;
    let changes = [
        (Method::PUT, PAT, Some(json!({ "token": "ghp_new" }))),
        (Method::POST, MODE, Some(json!({ "mode": "app" }))),
        (Method::POST, SELECT, Some(json!({ "installation_id": 43 }))),
        (Method::DELETE, PAT, None),
        (Method::POST, "/api/v1/auth/github/disconnect", None),
        (Method::POST, DEPROVISION, None),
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
    let other = host.alice(&host.other.0);
    for (method, uri, body) in changes.clone() {
        let reply = other.call(method, uri, body).await;
        reply.code(StatusCode::CONFLICT, "github_default_canvas_only");
    }
    assert_eq!(unchanged().await, before);

    // On the default canvas the same calls get past the check (they may
    // still fail on GitHub's side, which the fake doesn't serve).
    let default = host.alice(&host.default.0);
    for (method, uri, body) in changes {
        let label = format!("{method} {uri}");
        let must_succeed = uri == MODE || method == Method::DELETE;
        let reply = default.call(method, uri, body).await;
        let passed = reply.status != StatusCode::FORBIDDEN && !default_canvas_only(&reply);
        assert!(passed, "{label}: {} {}", reply.status, reply.text);
        if must_succeed {
            assert_eq!(reply.status, StatusCode::OK, "{label}: {}", reply.text);
        }
    }
    assert!(db::get_github_pat(pool).await.unwrap().is_none());
}

/// With no connector recorded on the installation, whoever set up the App
/// manages it; with nobody recorded anywhere, every member does.
#[tokio::test]
async fn an_unrecorded_connector_falls_back_to_the_app_then_to_every_member() {
    let host = host().await;
    let bob = host.bob().await;
    let pool = &host.default.1.pool;
    exec(
        pool,
        "UPDATE github_installation SET connected_by_user_id = NULL",
        &[],
    )
    .await;
    seed_app(pool, 123456, &readable_key(), None, Some(&host.user_id)).await;

    let as_bob = Api::new(&host.other.0, &bob);
    refused(as_bob.delete(POOL).await);
    let forget = Api::new(&host.default.0, &bob);
    refused(forget.call(Method::POST, DEPROVISION, None).await);
    host.alice(&host.other.0).delete(POOL).await.ok();

    exec(
        pool,
        "UPDATE github_app SET connected_by_user_id = NULL",
        &[],
    )
    .await;
    as_bob.delete(POOL).await.ok();
    // No PAT yet either: anyone may save the first one. Install is
    // offered on the default canvas only.
    assert_eq!(capabilities(&host.default.0, &bob).await, (all(), all()));
    let off_default = all_off_default();
    assert_eq!(
        capabilities(&host.other.0, &bob).await,
        (off_default.clone(), off_default)
    );
}

/// GitHub's callback carries the installation id in its query, so a member
/// who started an install while nobody was recorded still cannot finish it
/// once someone else has connected GitHub.
#[tokio::test]
async fn a_member_cannot_complete_an_install_someone_else_now_manages() {
    let host = host().await;
    let bob = Api::new(&host.default.0, &host.bob().await);
    let pool = &host.default.1.pool;
    let unrecorded = "UPDATE github_installation SET connected_by_user_id = NULL";
    exec(pool, unrecorded, &[]).await;
    let start = bob.get("/api/v1/auth/github/start").await;
    assert!(start.status.is_redirection(), "{}", start.status);
    let state = state_param(start.header("location")).unwrap();
    let with_state = with_cookie(&bob, &state_cookie(&start).unwrap());

    let sql = "UPDATE github_installation SET connected_by_user_id = ?";
    exec(pool, sql, &[&host.user_id]).await;
    let uri = format!("/api/v1/auth/github/callback?installation_id=43&state={state}");
    let callback = with_state.get(&uri).await;
    let refusal = Some("code=github_not_manager");
    assert_callback_redirect("bob", &callback, "error", refusal);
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
    let bob = host.bob().await;
    let pool = &host.default.1.pool;
    let save_as_bob = |app: &Router| {
        let bob = Api::new(app, &bob);
        async move { bob.put(PAT, json!({ "token": "ghp_bob" })).await }
    };
    for app_connector in [false, true] {
        if app_connector {
            // With no installation connector, whoever set up the App decides.
            let sql = "UPDATE github_installation SET connected_by_user_id = NULL";
            exec(pool, sql, &[]).await;
            seed_app(pool, 123456, &readable_key(), None, Some(&host.user_id)).await;
        }
        let label = format!("app connector recorded: {app_connector}");
        for app in [&host.default.0, &host.other.0] {
            let save = save_as_bob(app).await;
            assert_eq!(save.status, StatusCode::FORBIDDEN, "{label}");
            refused(save);
            let (status, can) = capabilities(app, &bob).await;
            assert_eq!(
                (&status["pat_save"], &can["pat_save"]),
                (&json!(false), &json!(false)),
                "{label}"
            );
        }
        assert!(db::get_github_pat(pool).await.unwrap().is_none());
    }

    // With nobody recorded for the installation or the App, anyone may.
    exec(
        pool,
        "UPDATE github_app SET connected_by_user_id = NULL",
        &[],
    )
    .await;
    let (status, _) = capabilities(&host.default.0, &bob).await;
    assert_eq!(status["pat_save"], json!(true));
    // GitHub's token check then decides; the gate does not refuse.
    let save = save_as_bob(&host.default.0).await;
    let gated = save.status == StatusCode::FORBIDDEN && save.body["code"] == "github_not_manager";
    assert!(!gated && !default_canvas_only(&save), "{}", save.text);
}
