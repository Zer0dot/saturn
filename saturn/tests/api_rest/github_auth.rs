//! GitHub App install flow: start/callback state binding, status, the repo
//! pool, disconnect, and the manifest create/deprovision flow.

use super::github_kit::*;
use crate::common::*;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use saturn::config::GithubConfig;
use saturn::db;
use saturn::events::SystemEvent;
use serde_json::{json, Value};
use sha2::Digest;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const START: &str = "/api/v1/auth/github/start";
const STATUS: &str = "/api/v1/auth/github/status";
const REPOS: &str = "/api/v1/auth/github/repositories";
const POOL: &str = "/api/v1/auth/github/pool";
const DISCONNECT: &str = "/api/v1/auth/github/disconnect";
const APP_NEW: &str = "/api/v1/auth/github/app/new";
const DEPROVISION: &str = "/api/v1/auth/github/app/deprovision";

fn callback_uri(state: &str) -> String {
    format!("/api/v1/auth/github/callback?installation_id=42&state={state}")
}

#[tokio::test]
async fn github_routes_require_auth() {
    type Github = fn(&str) -> GithubConfig;
    let rows: [(Github, Method, &str, Option<Value>); 9] = [
        (app_config, Method::GET, START, None),
        (unconfigured, Method::GET, STATUS, None),
        (unconfigured, Method::POST, DISCONNECT, None),
        (url_only_offline, Method::GET, APP_NEW, None),
        (url_only_offline, Method::POST, DEPROVISION, None),
        (
            app_config,
            Method::POST,
            "/api/v1/auth/github/installation",
            Some(json!({ "installation_id": 1 })),
        ),
        (
            pat_only,
            Method::PUT,
            "/api/v1/auth/github/pat",
            Some(json!({ "token": "ghp_x" })),
        ),
        (pat_only, Method::DELETE, "/api/v1/auth/github/pat", None),
        (
            pat_only,
            Method::POST,
            "/api/v1/auth/github/mode",
            Some(json!({ "mode": "pat" })),
        ),
    ];
    for (github, method, uri, body) in rows {
        let gh = Gh::new(github).await;
        let reply = Api::anon(&gh.app).call(method.clone(), uri, body).await;
        assert_eq!(reply.status, StatusCode::UNAUTHORIZED, "{method} {uri}");
    }
}

#[tokio::test]
async fn start_returns_503_when_not_configured() {
    let gh = Gh::new(unconfigured).await;
    gh.alice
        .get(START)
        .await
        .is(StatusCode::SERVICE_UNAVAILABLE);
}

/// The state cookie carries the JSON `{nonce, uid}` payload; a bare nonce
/// reopens the cross-session graft.
#[tokio::test]
async fn start_redirects_to_the_install_page_with_a_uid_bound_state_cookie() {
    let gh = Gh::new(app_config).await;
    let start = gh.alice.get(START).await;
    assert!(start.status.is_redirection(), "{}", start.status);
    let loc = start.header("location");
    let install_page = format!("{}/apps/saturn-app/installations/new", gh.mock.uri());
    assert!(loc.starts_with(&install_page), "{loc}");
    assert!(!loc.contains("client_id="), "no OAuth client_id: {loc}");
    assert!(!state_param(loc).expect("state in URL").is_empty());

    let cookie = state_cookie(&start).expect("state cookie must be set");
    let value = cookie.strip_prefix("saturn_github_oauth_state=").unwrap();
    for field in ["\"nonce\"", "\"uid\""] {
        let encoded = field.replace('"', "%22");
        assert!(
            value.contains(field) || value.contains(&encoded),
            "state cookie value missing {field}: {value}"
        );
    }
}

/// Callbacks refused before any GitHub call write nothing and emit nothing.
#[tokio::test]
async fn callback_rejections_write_nothing() {
    for (query, with_state, status, code) in [
        // github.com-initiated installs carry no state cookie: land neutrally.
        ("installation_id=42&state=xyz", false, "pending", None),
        // A missing echoed state finishes only through reconciliation.
        (
            "installation_id=42&setup_action=install",
            true,
            "pending",
            None,
        ),
        (
            "installation_id=42&state=DIFFERENT",
            true,
            "error",
            Some("code=invalid_state"),
        ),
        (
            "error=access_denied&error_description=user+cancelled",
            false,
            "error",
            Some("code=install_denied"),
        ),
        (
            "state=xyz",
            false,
            "error",
            Some("code=missing_installation"),
        ),
        (
            "installation_id=not-a-number&state=xyz",
            false,
            "error",
            Some("code=bad_installation"),
        ),
    ] {
        let gh = Gh::new(app_config).await;
        mount_installation_mocks(&gh.mock, 42).await;
        let mut events = gh.events.subscribe();
        let who = if with_state {
            with_cookie(&gh.alice, &gh.begin_install(&gh.alice).await.0)
        } else {
            gh.alice.clone()
        };
        let reply = who
            .get(&format!("/api/v1/auth/github/callback?{query}"))
            .await;
        assert_callback_redirect(query, &reply, status, code);
        assert!(gh.installation().await.is_none(), "{query}");
        assert!(drain(&mut events).is_empty(), "{query}");
        let calls = gh.mock.received_requests().await.unwrap();
        assert!(calls.is_empty(), "{query}: no GitHub call");
    }
}

/// A state minted in alice's session is refused in bob's, so bob cannot
/// graft his installation onto the canvas-shared row.
#[tokio::test]
async fn callback_session_mismatch_redirects_with_error() {
    let gh = Gh::new(app_config).await;
    let bob = Api::login(&gh.app, "bob").await;
    let (state_cookie, state) = gh.begin_install(&gh.alice).await;
    let reply = with_cookie(&bob, &state_cookie)
        .get(&callback_uri(&state))
        .await;
    assert_callback_redirect("bob", &reply, "error", Some("code=session_mismatch"));
    assert!(gh.installation().await.is_none());
}

/// A deleted user's still-signed session redirects with `session_lost`,
/// not raw 401 JSON: the callback is a public route.
#[tokio::test]
async fn callback_stale_session_redirects_with_session_lost() {
    let gh = Gh::new(app_config).await;
    let (state_cookie, state) = gh.begin_install(&gh.alice).await;
    exec(&gh.pool, "DELETE FROM users", &[]).await;
    let reply = with_cookie(&gh.alice, &state_cookie)
        .get(&callback_uri(&state))
        .await;
    assert_callback_redirect("deleted", &reply, "error", Some("code=session_lost"));
}

#[tokio::test]
async fn callback_without_session_is_forbidden() {
    let gh = Gh::new(app_config).await;
    let (state_cookie, state) = gh.begin_install(&gh.alice).await;
    let reply = Api::new(&gh.app, &state_cookie)
        .get(&callback_uri(&state))
        .await;
    reply.is(StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn callback_success_writes_row_and_emits_event() {
    let gh = Gh::new(app_config).await;
    mount_installation_mocks(&gh.mock, 42).await;
    let mut events = gh.events.subscribe();
    let (state_cookie, state) = gh.begin_install(&gh.alice).await;
    let uri = format!(
        "/api/v1/auth/github/callback?installation_id=42&setup_action=install&state={state}"
    );
    let reply = with_cookie(&gh.alice, &state_cookie).get(&uri).await;
    assert_callback_redirect("install", &reply, "success", None);
    let loc = reply.header("location");
    assert!(loc.starts_with(&format!("{TEST_ORIGIN}/")), "{loc}");

    let inst = gh.installation().await.expect("installation saved");
    assert_eq!(inst.installation_id, 42);
    assert_eq!(inst.account_login, "acme-org");
    assert_eq!(inst.account_type.as_deref(), Some("Organization"));
    assert_eq!(inst.app_slug, "saturn-app");
    assert_eq!(inst.bot_login, "saturn-app[bot]");
    assert_eq!(inst.bot_user_id, Some(99887766));
    assert_eq!(inst.repository_selection.as_deref(), Some("selected"));
    assert!(inst.connected_by_user_id.is_some());
    match events.try_recv().expect("event emitted") {
        SystemEvent::GithubConnected {
            github_login,
            by_user_id,
        } => {
            assert_eq!(github_login, "acme-org");
            assert!(by_user_id.is_some(), "a user connect carries the user");
        }
        other => panic!("unexpected event: {other:?}"),
    }
}

#[tokio::test]
async fn status_reports_whether_an_app_is_provisioned() {
    type Github = fn(&str) -> GithubConfig;
    let rows: [(Github, bool, &str); 3] = [
        (unconfigured, false, "no GitHub config"),
        (app_config, true, "config App, not installed"),
        (url_only_offline, false, "URLs only"),
    ];
    for (github, provisioned, why) in rows {
        let gh = Gh::new(github).await;
        let body = gh.status(false).await;
        assert_eq!(body["provisioned"], provisioned, "{why}");
        assert_eq!(body["connected"], false, "{why}");
        assert!(body.get("account_login").is_none(), "{why}");
        assert!(body.get("url_configured").is_none(), "{why}");
    }
}

#[tokio::test]
async fn status_connected_reports_installation() {
    let gh = Gh::new(unconfigured).await;
    seed_installation(&gh.pool, 42, "selected", Some(&gh.alice_id)).await;
    let body = gh.status(false).await;
    assert_eq!(body["connected"], true);
    assert_eq!(body["account_login"], "acme-org");
    assert_eq!(body["bot_login"], "saturn-app[bot]");
    assert_eq!(body["repository_selection"], "selected");
    assert_eq!(body["connected_by"]["display_name"], "alice");
}

/// A stored App key that won't decrypt hard-stops, even with valid config
/// credentials present: never a silent fallback to the config App.
#[tokio::test]
async fn an_unreadable_stored_key_hard_stops_repositories_and_status() {
    let gh = Gh::new(app_config).await;
    seed_app(&gh.pool, 4082501, b"not-real-ciphertext-blob", None, None).await;
    let reply = gh.alice.get(REPOS).await;
    reply.code(StatusCode::SERVICE_UNAVAILABLE, "github_key_error");
    let calls = gh.mock.received_requests().await.unwrap();
    assert!(calls.is_empty(), "no token minted via the config App");

    let body = gh.status(false).await;
    assert_eq!(body["key_error"], true);
    assert_eq!(body["provisioned"], false);
}

#[tokio::test]
async fn repositories_requires_connection() {
    let gh = Gh::new(app_config).await;
    gh.alice.get(REPOS).await.is(StatusCode::CONFLICT);
}

async fn connected() -> Gh {
    let gh = Gh::new(app_config).await;
    mount_repos(&gh.mock, 42, &[(11, "acme/alpha"), (22, "acme/beta")]).await;
    seed_installation(&gh.pool, 42, "selected", Some(&gh.alice_id)).await;
    gh
}

#[tokio::test]
async fn repositories_lists_universe_with_pool_flags() {
    let gh = connected().await;
    db::set_repo_pool(&gh.pool, &[repo(11, "acme/alpha")])
        .await
        .unwrap();
    let body = gh.alice.get(REPOS).await.ok();
    assert_eq!(body["selection_active"], true);
    let repos = body["repositories"].as_array().unwrap();
    let flags: Vec<_> = repos.iter().map(|r| (&r["id"], &r["in_pool"])).collect();
    assert_eq!(
        flags,
        [(&json!(11), &json!(true)), (&json!(22), &json!(false))]
    );
}

/// Only an empty list means all; naming every repository is a selection.
#[tokio::test]
async fn set_pool_stores_the_deduped_selection() {
    let alpha = (11, "acme/alpha");
    let beta = (22, "acme/beta");
    for (ids, stored) in [
        (json!([22]), vec![beta]),
        (json!([11, 22]), vec![alpha, beta]),
        (json!([11, 11, 22, 22]), vec![alpha, beta]),
    ] {
        let gh = connected().await;
        let body = gh.alice.put(POOL, json!({ "repo_ids": ids })).await.ok();
        assert_eq!(body["selection_active"], true, "{ids}");
        let pool = db::get_repo_pool(&gh.pool).await.unwrap();
        let pool: Vec<_> = pool.iter().map(|r| (r.id, r.full_name.as_str())).collect();
        assert_eq!(pool, stored, "{ids}");
    }
}

/// Repositories that left the installation are pruned from the pool and
/// from agent extras on both reads and writes; a stale extra strands the
/// agent's scoped-token mint even on a canvas that never stored a pool.
#[tokio::test]
async fn stale_pool_ids_and_agent_extras_self_heal() {
    for (method, uri, body, seed_pool, pool_after) in [
        (Method::GET, REPOS, None, true, vec![11]),
        (Method::GET, REPOS, None, false, vec![]),
        (
            Method::PUT,
            POOL,
            Some(json!({ "repo_ids": [22] })),
            true,
            vec![22],
        ),
        (
            Method::PUT,
            POOL,
            Some(json!({ "repo_ids": [11] })),
            false,
            vec![11],
        ),
    ] {
        let gh = connected().await;
        let agent = create_test_agent(&gh.pool, "Worker", None).await;
        let stale = [repo(11, "acme/alpha"), repo(99, "acme/ghost")];
        if seed_pool {
            db::set_repo_pool(&gh.pool, &stale).await.unwrap();
        }
        for extra in &stale {
            db::add_agent_repo_extra(&gh.pool, &agent.id, extra)
                .await
                .unwrap();
        }
        let label = format!("{method} {uri} {body:?} seed_pool={seed_pool}");
        gh.alice.call(method, uri, body).await.ok();
        assert_eq!(pool_ids(&gh.pool).await, pool_after, "{label}");
        assert_eq!(extra_ids(&gh.pool, &agent.id).await, vec![11], "{label}");
    }
}

#[tokio::test]
async fn set_pool_rejects_repo_outside_installation() {
    let gh = Gh::new(app_config).await;
    mount_repos(&gh.mock, 42, &[(11, "acme/alpha")]).await;
    seed_installation(&gh.pool, 42, "selected", Some(&gh.alice_id)).await;
    let reply = gh.alice.put(POOL, json!({ "repo_ids": [999] })).await;
    reply.code(StatusCode::BAD_REQUEST, "repo_not_installed");
    assert!(pool_ids(&gh.pool).await.is_empty());
}

/// GitHub's 404 on uninstall counts as uninstalled; any other failure keeps
/// every local record and emits nothing.
#[tokio::test]
async fn disconnect_follows_the_github_uninstall() {
    for (uninstall, cleared) in [(204, true), (404, true), (500, false)] {
        let gh = Gh::new(app_config).await;
        Mock::given(method("DELETE"))
            .and(path("/app/installations/42"))
            .respond_with(ResponseTemplate::new(uninstall))
            .mount(&gh.mock)
            .await;
        seed_installation(&gh.pool, 42, "selected", Some(&gh.alice_id)).await;
        let alpha = repo(11, "acme/alpha");
        db::set_repo_pool(&gh.pool, std::slice::from_ref(&alpha))
            .await
            .unwrap();
        let agent = create_test_agent(&gh.pool, "Worker", None).await;
        db::add_agent_repo_extra(&gh.pool, &agent.id, &alpha)
            .await
            .unwrap();
        let mut events = gh.events.subscribe();

        let reply = gh.alice.call(Method::POST, DISCONNECT, None).await;
        let events = drain(&mut events);
        let kept: &[i64] = if cleared { &[] } else { &[11] };
        assert_eq!(gh.installation().await.is_none(), cleared, "{uninstall}");
        assert_eq!(pool_ids(&gh.pool).await, kept, "{uninstall}");
        assert_eq!(extra_ids(&gh.pool, &agent.id).await, kept, "{uninstall}");
        let label = format!("uninstall {uninstall}");
        if cleared {
            assert_eq!(reply.status, StatusCode::OK, "{label}: {}", reply.text);
            let by_alice = Some(gh.alice_id.clone());
            assert!(
                matches!(events.first(), Some(SystemEvent::GithubDisconnected { by_user_id }) if *by_user_id == by_alice),
                "{uninstall}: {events:?}"
            );
        } else {
            assert_eq!(reply.status, StatusCode::BAD_GATEWAY, "{label}");
            assert_eq!(reply.body["code"], "github_unreachable", "{label}");
            assert!(events.is_empty(), "{label}: {events:?}");
        }
    }
}

#[tokio::test]
async fn disconnect_without_installation_conflicts() {
    let gh = Gh::new(app_config).await;
    let reply = gh.alice.call(Method::POST, DISCONNECT, None).await;
    reply.code(StatusCode::CONFLICT, "github_not_connected");
}

#[track_caller]
fn html(reply: Reply) -> String {
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text);
    reply.text
}

/// A hidden form field's value: `name="<field>" value="..."`.
fn form_value(html: &str, field: &str) -> Option<String> {
    let needle = format!("name=\"{field}\" value=\"");
    let rest = &html[html.find(&needle)? + needle.len()..];
    Some(rest[..rest.find('"')?].to_string())
}

#[tokio::test]
async fn app_new_returns_autosubmit_manifest_form() {
    let gh = Gh::new(url_only_offline).await;
    let reply = gh.alice.get(APP_NEW).await;
    assert!(state_cookie(&reply).is_some(), "state cookie must be set");
    let html = html(reply);
    let action = "action=\"https://github.test/settings/apps/new\"";
    assert!(html.contains(action), "user account create URL: {html}");
    assert!(html.contains("name=\"manifest\""));
    assert!(html.contains("name=\"state\""));
    assert!(html.contains("&quot;contents&quot;"), "escaped: {html}");
}

/// Origin wins: a stale config pin must not end up registered on the App.
#[tokio::test]
async fn app_new_manifest_urls_follow_request_origin_over_config() {
    let gh = Gh::new(url_only_offline).await;
    let identity = gh.alice.cookie.split(';').next().unwrap();
    let token = json!({ "token": TEST_OPERATOR_TOKEN });
    let mut request = json_req(Method::POST, "/api/v1/operator/session", identity, &token);
    for (name, value) in [
        ("host", "myhost:8080"),
        ("origin", "http://myhost:8080"),
        ("x-forwarded-proto", "https"),
    ] {
        request.headers_mut().insert(name, value.parse().unwrap());
    }
    let authorized = gh.alice.send(request).await;
    let operator = authorized.header("set-cookie").split(';').next().unwrap();
    let cookie = format!("{identity}; {operator}");
    authorized.is(StatusCode::NO_CONTENT);

    let request = Request::builder()
        .uri(APP_NEW)
        .header("Cookie", &cookie)
        .header("Host", "myhost:8080")
        .header("X-Forwarded-Proto", "https")
        .body(Body::empty())
        .unwrap();
    let html = html(gh.alice.send(request).await);
    assert!(
        html.contains("http://myhost:8080/api/v1/auth/github/callback"),
        "callback URL derives from the request origin: {html}"
    );
    assert!(
        !html.contains("saturn.test/api/v1/auth/github/callback"),
        "no config pin when an origin exists: {html}"
    );
}

#[tokio::test]
async fn app_new_requires_derivable_management_origin() {
    let gh = Gh::new(url_only_offline).await;
    let mut request = get_req(APP_NEW, &gh.alice.cookie);
    request.headers_mut().remove("host");
    gh.alice.send(request).await.is(StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn app_new_with_owner_targets_org_create_url() {
    let gh = Gh::new(url_only_offline).await;
    let reply = gh.alice.get(&format!("{APP_NEW}?owner=acme-org")).await;
    let html = html(reply);
    let action = "action=\"https://github.test/organizations/acme-org/settings/apps/new\"";
    assert!(html.contains(action), "org create URL: {html}");
}

#[tokio::test]
async fn app_new_refuses_bad_owners_and_existing_apps() {
    type Github = fn(&str) -> GithubConfig;
    let rows: [(Github, bool, &str, StatusCode, &str); 3] = [
        (
            url_only_offline,
            false,
            "?owner=acme/evil",
            StatusCode::BAD_REQUEST,
            "bad_owner",
        ),
        // A config-key App resolves, so it is already provisioned.
        (
            app_config,
            false,
            "",
            StatusCode::CONFLICT,
            "github_already_provisioned",
        ),
        // Re-provisioning over an undecryptable stored key is not its job.
        (
            url_only_offline,
            true,
            "",
            StatusCode::CONFLICT,
            "github_key_error",
        ),
    ];
    for (github, unreadable_app, query, status, code) in rows {
        let gh = Gh::new(github).await;
        if unreadable_app {
            seed_app(&gh.pool, 1, b"not-decryptable-blob", None, None).await;
        }
        let reply = gh.alice.get(&format!("{APP_NEW}{query}")).await;
        assert_eq!(reply.status, status, "{code}: {}", reply.text);
        assert_eq!(reply.body["code"], code);
    }
}

/// The conversions endpoint returning a created App with its PEM.
async fn mount_conversions(mock: &MockServer, code: &str) {
    let app = json!({
        "id": 4082501,
        "slug": "saturn-acme",
        "client_id": "Iv1.abc",
        "client_secret": "cs_xyz",
        "webhook_secret": "wh_xyz",
        "pem": TEST_KEY,
        "owner": { "login": "acme-org" },
    });
    let at = format!("/app-manifests/{code}/conversions");
    mount(mock, "POST", &at, 201, app).await;
}

/// `/app/new` as `who`: a signed state cookie and the nonce in its form.
async fn provision_state(who: &Api) -> (String, String) {
    let reply = who.get(APP_NEW).await;
    let state_cookie = state_cookie(&reply).expect("state cookie");
    let nonce = form_value(&html(reply), "state").expect("nonce in form");
    (state_cookie, nonce)
}

fn app_callback(query: &str) -> String {
    format!("/api/v1/auth/github/app/callback?{query}")
}

#[tokio::test]
async fn app_callback_provisions_stores_encrypted_app_and_emits() {
    let gh = Gh::new(url_only).await;
    mount_conversions(&gh.mock, "thecode123").await;
    let mut events = gh.events.subscribe();
    let (state_cookie, nonce) = provision_state(&gh.alice).await;
    let uri = app_callback(&format!("code=thecode123&state={nonce}"));
    let reply = with_cookie(&gh.alice, &state_cookie).get(&uri).await;
    assert!(reply.status.is_redirection(), "callback redirects");
    let loc = reply.header("location");
    // Create is not install: success continues into the install flow.
    assert!(loc.ends_with("/auth/github/start"), "{loc}");

    let row = db::get_github_app(&gh.pool)
        .await
        .unwrap()
        .expect("app row");
    assert_eq!(row.app_id, 4082501);
    assert_eq!(row.slug, "saturn-acme");
    assert_eq!(row.source.as_deref(), Some("manifest"));
    assert_eq!(row.owner_login.as_deref(), Some("acme-org"));
    assert_eq!(
        row.connected_by_user_id.as_deref(),
        Some(gh.alice_id.as_str())
    );
    assert_ne!(row.enc_private_key, TEST_KEY.as_bytes(), "stored encrypted");
    let provisioned = drain(&mut events).into_iter().find_map(|e| match e {
        SystemEvent::GithubAppProvisioned {
            owner_login,
            by_user_id,
        } => Some((owner_login, by_user_id)),
        _ => None,
    });
    let expected = (Some("acme-org".to_string()), gh.alice_id.clone());
    assert_eq!(provisioned.expect("GithubAppProvisioned"), expected);
}

/// A refused App callback stores nothing and never leaks the code or
/// GitHub's error body into the redirect.
#[tokio::test]
async fn app_callback_rejections_store_nothing() {
    let gh = Gh::new(url_only).await;
    mount_conversions(&gh.mock, "thecode123").await;
    Mock::given(method("POST"))
        .and(path("/app-manifests/leakycode/conversions"))
        .respond_with(ResponseTemplate::new(422).set_body_string("leakycode pem ghs_secret"))
        .mount(&gh.mock)
        .await;
    let bob = Api::login(&gh.app, "bob").await;
    for (who, with_state, query, err) in [
        (
            &gh.alice,
            true,
            "code=thecode123&state=wrongnonce",
            "invalid_state",
        ),
        (
            &gh.alice,
            true,
            "code=leakycode&state={nonce}",
            "conversion_failed",
        ),
        (&gh.alice, true, "state={nonce}", "missing_code"),
        (
            &gh.alice,
            false,
            "error=access_denied&error_description=nope",
            "provision_denied",
        ),
        // alice's state cookie and nonce, completed in bob's session.
        (
            &bob,
            true,
            "code=thecode123&state={nonce}",
            "session_mismatch",
        ),
    ] {
        let (state_cookie, nonce) = provision_state(&gh.alice).await;
        let who = if with_state {
            with_cookie(who, &state_cookie)
        } else {
            who.clone()
        };
        let query = query.replace("{nonce}", &nonce);
        let reply = who.get(&app_callback(&query)).await;
        let err = format!("err={err}");
        assert_callback_redirect(&query, &reply, "error", Some(&err));
        let loc = reply.header("location");
        assert!(!loc.contains("leakycode"), "code leaked: {loc}");
        assert!(!loc.contains("ghs_secret"), "body leaked: {loc}");
        let app = db::get_github_app(&gh.pool).await.unwrap();
        assert!(app.is_none(), "{query}");
    }
}

/// A registration that lands between `/app/new` and the callback is never
/// overwritten, and the re-check runs before the conversions exchange.
#[tokio::test]
async fn app_callback_already_provisioned_does_not_overwrite() {
    let gh = Gh::new(url_only).await;
    mount_conversions(&gh.mock, "thecode123").await;
    let (state_cookie, nonce) = provision_state(&gh.alice).await;
    seed_app(&gh.pool, 999, b"existing-key-blob", Some("someone"), None).await;

    let uri = app_callback(&format!("code=thecode123&state={nonce}"));
    let reply = with_cookie(&gh.alice, &state_cookie).get(&uri).await;
    assert!(reply.status.is_redirection());
    assert!(reply.header("location").contains("err=already_provisioned"));
    let row = db::get_github_app(&gh.pool).await.unwrap().expect("row");
    assert_eq!(row.app_id, 999, "existing registration kept");
    let calls = gh.mock.received_requests().await.unwrap();
    assert!(calls.is_empty(), "no conversions exchange");
}

#[tokio::test]
async fn app_deprovision_forgets_manifest_app_and_installation() {
    let gh = Gh::new(url_only_offline).await;
    let mut events = gh.events.subscribe();
    seed_app(&gh.pool, 4082501, b"enc-key", Some("octocat"), None).await;
    seed_installation(&gh.pool, 42, "selected", Some(&gh.alice_id)).await;

    gh.alice.call(Method::POST, DEPROVISION, None).await.ok();
    assert!(db::get_github_app(&gh.pool).await.unwrap().is_none());
    assert!(gh.installation().await.is_none());
    let by = drain(&mut events).into_iter().find_map(|e| match e {
        SystemEvent::GithubAppDeprovisioned { by_user_id } => Some(by_user_id),
        _ => None,
    });
    assert_eq!(by.expect("GithubAppDeprovisioned"), gh.alice_id);
}

/// Forgetting the App with no installation connected clears too; an
/// unreadable pool record must survive that as `none`, so the next
/// connection doesn't open the default canvas to every repository.
#[tokio::test]
async fn app_deprovision_while_not_installed_keeps_an_unreadable_pool_closed() {
    let gh = Gh::new(url_only_offline).await;
    seed_app(&gh.pool, 4082501, b"enc-key", Some("octocat"), None).await;
    assert!(gh.installation().await.is_none());
    db::set_setting(&gh.pool, db::REPO_SCOPE_KEY, "{unreadable")
        .await
        .unwrap();

    gh.alice.call(Method::POST, DEPROVISION, None).await.ok();
    seed_installation(&gh.pool, 42, "all", None).await;
    let scope = db::get_repo_scope(&gh.pool, 42, true).await.unwrap();
    assert_eq!(scope.mode, db::RepoPoolMode::None);
    assert!(scope.repos.is_empty());
}

/// A config App has no DB row to clear.
#[tokio::test]
async fn app_deprovision_rejects_config_app() {
    let gh = Gh::new(app_config).await;
    seed_installation(&gh.pool, 42, "all", None).await;
    let reply = gh.alice.call(Method::POST, DEPROVISION, None).await;
    reply.code(StatusCode::CONFLICT, "no_manifest_app");
    assert!(gh.installation().await.is_some());
}

/// `source` gates the client's "Forget App entirely" action.
#[tokio::test]
async fn status_reports_source_provenance() {
    let gh = Gh::new(url_only_offline).await;
    seed_app(&gh.pool, 7, b"enc-key", Some("octocat"), None).await;
    let body = gh.status(false).await;
    assert_eq!(body["source"], "manifest");
    assert_eq!(body["owner_login"], "octocat");

    let body = Gh::new(app_config).await.status(false).await;
    assert_eq!(body["source"], "config");
    assert!(body.get("owner_login").is_none());
}

#[tokio::test]
async fn callback_rejects_agent_login_and_opaque_origin_without_installation_mutation() {
    let gh = Gh::new(app_config).await;
    mount_installation_mocks(&gh.mock, 42).await;
    let (state_cookie, nonce) = gh.begin_install(&gh.alice).await;
    let uri = callback_uri(&nonce);
    let identity = gh.alice.cookie.split(';').next().unwrap();
    let no_authority = Api::new(&gh.app, &format!("{identity}; {state_cookie}"));
    no_authority.get(&uri).await.is(StatusCode::FORBIDDEN);

    let combined = format!("{}; {state_cookie}", gh.alice.cookie);
    let mut opaque = get_req(&uri, &combined);
    opaque
        .headers_mut()
        .insert("origin", "null".parse().unwrap());
    gh.alice.send(opaque).await.is(StatusCode::FORBIDDEN);
    assert!(gh.installation().await.is_none());
    assert!(gh.mock.received_requests().await.unwrap().is_empty());

    let mut navigation = get_req(&uri, &combined);
    let headers = navigation.headers_mut();
    headers.remove("origin");
    headers.insert("sec-fetch-site", "cross-site".parse().unwrap());
    headers.insert("sec-fetch-mode", "navigate".parse().unwrap());
    headers.insert("sec-fetch-dest", "document".parse().unwrap());
    let completed = gh.alice.send(navigation).await;
    assert_callback_redirect("navigation", &completed, "success", None);
    assert!(gh.installation().await.is_some());
}

#[tokio::test]
async fn callback_state_is_bound_to_initiating_browser_session() {
    let gh = Gh::new(app_config).await;
    let (state_cookie, nonce) = gh.begin_install(&gh.alice).await;
    let mut jar = cookie::CookieJar::new();
    let changed = json!({
        "origin": TEST_ORIGIN,
        "expires": chrono::Utc::now().timestamp() + 7200,
        "token_hash": hex::encode(sha2::Sha256::digest(TEST_OPERATOR_TOKEN.as_bytes())),
    });
    jar.signed_mut(&test_session_key())
        .add(cookie::Cookie::new("saturn_operator", changed.to_string()));
    let identity = gh.alice.cookie.split(';').next().unwrap();
    let combined = format!(
        "{identity}; saturn_operator={}; {state_cookie}",
        jar.get("saturn_operator").unwrap().value()
    );
    let reply = Api::new(&gh.app, &combined)
        .get(&callback_uri(&nonce))
        .await;
    let label = "changed operator";
    assert_callback_redirect(label, &reply, "error", Some("code=session_mismatch"));
    assert!(gh.installation().await.is_none());
    assert!(gh.mock.received_requests().await.unwrap().is_empty());
}
