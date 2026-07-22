//! Integration tests for the GitHub App install flow.

use crate::common::*;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use saturn::config::{Config, GithubConfig};
use saturn::db;
use saturn::events::SystemEvent;
use tower::ServiceExt;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

// Throwaway 2048-bit RSA key, generated solely for these tests.
pub(crate) const TEST_KEY: &str = "-----BEGIN PRIVATE KEY-----\n\
MIIEvgIBADANBgkqhkiG9w0BAQEFAASCBKgwggSkAgEAAoIBAQDAN+c2EN/RD7Vg\n\
JTY3bmzDbqPewwYAtQ2WrGIGN3Ie4iucoDaP8U27nrl1xLYyOIcx6DjTMnna0O4R\n\
VZ5eS7dFRHG+z0NPJnLV39XgoiFvbSuUaUOagic7JD4DkGPGFA4Oz9XFyCEDpZlp\n\
ntQJ8KgbPQk0nFZN4r4+oMNnqXbPvjZM7NqTT5h00rAb86/XJJ1NjtRTtZoATd83\n\
4zBGyUsjhcGeaERYywUKvFLb8iEiASTME0f1GYuOiWgQ/xqsqSvVsLnGTHjlifnT\n\
1Myeq0TsK8wm/i3PwMQEuxW5RFJYuQUv6JFXWkyZoYO4rJLH7gSzTt312YGcTxwe\n\
mgSNGsoFAgMBAAECggEALOLhEzcNjPxmFnWaG4elzl1f1v0jwbaF3dGTcnAwLhYS\n\
qRigpSxsQovmMyIkicW5jGX2HxuCaR6w+UtNGCgGPB6nkS9FQI5x8o+6miJCPIr5\n\
ykZqiwIptx3XfW2SXwb/4WWXPgBl9TwOfyOf0FJqbzHpnGeFn9p7IpTYDLT+EbSp\n\
xl65rI6R9VIk7EKV8UEINRQfNOcLUJDWcbtfg9dEhPq7C+LJkTnbhn/npfpLwt7e\n\
VPI19Z4b4/lBi1u5kkNJh2ttuhSloVJ/rwEblCFZhWsB2cCikFIPGy0Ag7XJcRkL\n\
THlvsLzBSBuEVh6pNSxt9ZyhAKiUZLT3RScJ1fQ1YQKBgQDjmQpBd38FeA8ar6qr\n\
36+yd9mAPLljITrSDyqkVq3hVODOkBzqbSmGgf12KZwCySr2GKLqDwA4jJv9bk7t\n\
h0DtXWw0ZKEolLDk0I6R5ouhPFZHxzQ7wwATrS8wuCJdmsBtSgDltv0TfUpTK/y5\n\
MxhjU9PQ5Sfvau5EINcGIXiEPwKBgQDYNJzgYWXPRpCPbX9xosPY7zIcq7CaChhr\n\
ukm4x/soB6orBCkAdfHXYq7Vo7elJwLbzUHh2XOg200BpHk6KRKrOJ6hZE5QFQcZ\n\
iZ4bUUQ2PeBebFOTSdTnykvdxCN5x25IUOH68jA5ss8nJ5oMXorn3NPudyyaIjvX\n\
sCx2PaHQuwKBgQCvJsCIvzBmgg2FqPi8SmmI+8jLcm/tBM6ih392dypbRZm3/Znz\n\
Is0ZMYJgZAcm8a95Ml51p9OwsSz+rNxa2YKy6PlznJmVhFBZ1tJRH84G6Esx8/CT\n\
qS6u9dFiOeJgjM5XjOMB5X//dqUzOp/D2rmC/yj8Es5X5r+0eF1h33JCuwKBgD7w\n\
IfLXp5GNUyvNjloALc8K4qWh/Uj6Q12o3ykhXiWrBYh8L4toyjwPCCI9BIrZLmXZ\n\
/KHIcXaUIHin7npV1o9tbhBBaOK7HFP80b/WCmtX2+bg1ft8dLP9GdS28jTTL3Fx\n\
yjcJJazGNrOJPbj4FKumhzNWEe/Uo2MIcAkDrAVdAoGBANtkjivp8Qq2hlxYumo0\n\
1LgNWdTnc7eROgAJlen/PJGCBHQWJw0GM6AOVMlSP6UN/V9fI7uA1d0zD0PIYXOG\n\
cnkYwYoKT1EJ2jDdBuNm2ZVl7gVYkf1Da4ayo/9U4XGDAmrlrtIZhZxe0QbINosE\n\
X008IIZD51/mmlfr6+6FKQeB\n\
-----END PRIVATE KEY-----";

pub(crate) fn github_config_for_mock(mock_uri: &str) -> GithubConfig {
    GithubConfig {
        app_id: Some("123456".into()),
        app_slug: Some("saturn-app".into()),
        private_key: Some(TEST_KEY.into()),
        callback_url: Some("http://localhost:3000/api/v1/auth/github/callback".into()),
        post_auth_redirect: Some("http://localhost:5173/".into()),
        // Point the install host at the mock too so the redirect URL is assertable.
        github_base: mock_uri.to_string(),
        api_base: mock_uri.to_string(),
    }
}

pub(crate) fn config_with_github(gh: GithubConfig) -> Config {
    Config {
        github: gh,
        ..Default::default()
    }
}

fn unconfigured_github_config() -> Config {
    Config {
        github: GithubConfig::default(),
        ..Default::default()
    }
}

/// Mount the two App-authenticated GET endpoints the callback hits: installation
/// metadata and the `{slug}[bot]` user lookup.
pub(crate) async fn mount_installation_mocks(mock: &MockServer, installation_id: i64) {
    Mock::given(method("GET"))
        .and(path(format!("/app/installations/{installation_id}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "account": { "login": "acme-org", "type": "Organization" },
            "app_slug": "saturn-app",
            "repository_selection": "selected",
        })))
        .mount(mock)
        .await;
    Mock::given(method("GET"))
        .and(path("/users/saturn-app[bot]"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": 99887766,
        })))
        .mount(mock)
        .await;
}

/// Return the raw `name=value` head (pre-semicolon) of the state Set-Cookie,
/// ready to echo back as a `Cookie:` header. The value is signed by
/// SignedCookieJar — we never compare or decode it; we just replay it.
fn state_cookie_header(resp: &axum::response::Response) -> Option<String> {
    for h in resp.headers().get_all("set-cookie").iter() {
        let s = h.to_str().ok()?;
        let head = s.split(';').next()?;
        if head.starts_with("saturn_github_oauth_state=") {
            return Some(head.to_string());
        }
    }
    None
}

/// Extract the Location header value as a `String`.
fn location(resp: &axum::response::Response) -> String {
    resp.headers()
        .get("location")
        .expect("expected Location header")
        .to_str()
        .expect("Location not utf-8")
        .to_string()
}

/// Parse `state=` query param from a URL.
fn extract_state_param(url: &str) -> Option<String> {
    let (_, q) = url.split_once('?')?;
    for pair in q.split('&') {
        if let Some(rest) = pair.strip_prefix("state=") {
            return Some(rest.to_string());
        }
    }
    None
}

#[tokio::test]
async fn start_requires_auth() {
    let mock = MockServer::start().await;
    let (app, _) =
        test_app_with_config(config_with_github(github_config_for_mock(&mock.uri()))).await;

    let resp = app
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/v1/auth/github/start")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn start_returns_503_when_not_configured() {
    let (app, _) = test_app_with_config(unconfigured_github_config()).await;
    let cookie = make_test_cookie(&app, "alice").await.unwrap();

    let resp = app
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/v1/auth/github/start")
                .header("Cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
}

#[tokio::test]
async fn start_redirects_to_install_page_and_sets_state_cookie() {
    let mock = MockServer::start().await;
    let cfg = config_with_github(github_config_for_mock(&mock.uri()));
    let (app, _) = test_app_with_config(cfg).await;
    let cookie = make_test_cookie(&app, "alice").await.unwrap();

    let resp = app
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/v1/auth/github/start")
                .header("Cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert!(
        resp.status().is_redirection(),
        "expected redirect, got {}",
        resp.status()
    );
    let loc = location(&resp);
    assert!(
        loc.starts_with(&format!("{}/apps/saturn-app/installations/new", mock.uri())),
        "expected redirect to App install page, got {loc}"
    );
    // The OAuth-only `client_id`/`scope`/`redirect_uri` params must be gone.
    assert!(
        !loc.contains("client_id="),
        "install URL must not carry client_id: {loc}"
    );
    let url_state = extract_state_param(&loc).expect("state in URL");
    assert!(!url_state.is_empty());
    assert!(
        state_cookie_header(&resp).is_some(),
        "state cookie must be set"
    );
}

/// Assert a callback response redirects back to the visualizer with
/// `github_auth=<status>` and (optionally) `code=<code>` query params appended.
fn assert_callback_redirect(
    resp: &axum::response::Response,
    expected_status: &str,
    expected_code: Option<&str>,
) {
    assert!(
        resp.status().is_redirection(),
        "expected redirect, got {}",
        resp.status()
    );
    let loc = location(resp);
    assert!(
        loc.contains(&format!("github_auth={}", expected_status)),
        "expected github_auth={} in Location, got: {}",
        expected_status,
        loc
    );
    if let Some(code) = expected_code {
        assert!(
            loc.contains(&format!("code={}", code)),
            "expected code={} in Location, got: {}",
            code,
            loc
        );
    }
}

#[tokio::test]
async fn callback_without_state_cookie_lands_pending_and_writes_nothing() {
    // github.com-initiated installs arrive with no state cookie: not CSRF —
    // land neutrally; reconcile adopts from the authenticated list later.
    let mock = MockServer::start().await;
    let (app, pool, events_tx) =
        test_app_with_config_and_events(config_with_github(github_config_for_mock(&mock.uri())))
            .await;
    let cookie = make_test_cookie(&app, "alice").await.unwrap();
    let mut events_rx = events_tx.subscribe();

    let resp = app
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/v1/auth/github/callback?installation_id=42&state=xyz")
                .header("Cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_callback_redirect(&resp, "pending", None);
    assert!(db::get_github_installation(&pool).await.unwrap().is_none());
    assert!(events_rx.try_recv().is_err());
}

#[tokio::test]
async fn callback_state_mismatch_redirects_with_error() {
    let mock = MockServer::start().await;
    let cfg = config_with_github(github_config_for_mock(&mock.uri()));
    let (app, _) = test_app_with_config(cfg).await;
    let cookie = make_test_cookie(&app, "alice").await.unwrap();

    let start_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/v1/auth/github/start")
                .header("Cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    let state_cookie_line = state_cookie_header(&start_resp).expect("state cookie present");
    let combined_cookie = format!("{}; {}", cookie, state_cookie_line);

    let resp = app
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/v1/auth/github/callback?installation_id=42&state=DIFFERENT")
                .header("Cookie", &combined_cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_callback_redirect(&resp, "error", Some("invalid_state"));
}

/// The state cookie value must carry the JSON `{nonce, uid}` payload, not a
/// bare nonce. A revert to bare-nonce (which re-opens the cross-session graft)
/// shows up as the cookie value no longer containing these field markers.
#[tokio::test]
async fn start_state_cookie_value_is_json_with_nonce_and_uid_fields() {
    let mock = MockServer::start().await;
    let cfg = config_with_github(github_config_for_mock(&mock.uri()));
    let (app, _) = test_app_with_config(cfg).await;
    let cookie = make_test_cookie(&app, "alice").await.unwrap();

    let start_resp = app
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/v1/auth/github/start")
                .header("Cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    let cookie_line = state_cookie_header(&start_resp).expect("state cookie should be set");
    let value = cookie_line
        .strip_prefix("saturn_github_oauth_state=")
        .expect("cookie line starts with name=");

    let has_marker = |s: &str| value.contains(s) || value.contains(&s.replace('"', "%22"));
    assert!(
        has_marker("\"nonce\""),
        "state cookie value missing JSON `nonce` field — bare-nonce revert? value: {}",
        value
    );
    assert!(
        has_marker("\"uid\""),
        "state cookie value missing JSON `uid` field — uid binding skipped? value: {}",
        value
    );
}

/// A state cookie minted by user A's session must be rejected if it arrives in
/// user B's session at callback time. Without this binding, attacker B can lure
/// victim A into completing the callback and graft B's installation onto the
/// canvas-shared row that every agent reads.
#[tokio::test]
async fn callback_session_mismatch_redirects_with_error() {
    let mock = MockServer::start().await;
    let cfg = config_with_github(github_config_for_mock(&mock.uri()));
    let (app, pool, _events) = test_app_with_config_and_events(cfg).await;
    let alice_cookie = make_test_cookie(&app, "alice").await.unwrap();
    let bob_cookie = make_test_cookie(&app, "bob").await.unwrap();

    let start_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/v1/auth/github/start")
                .header("Cookie", &alice_cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let alice_state_cookie = state_cookie_header(&start_resp).expect("alice state cookie set");
    let alice_state_param =
        extract_state_param(&location(&start_resp)).expect("state param in URL");

    let combined_cookie = format!("{}; {}", bob_cookie, alice_state_cookie);
    let callback_uri = format!(
        "/api/v1/auth/github/callback?installation_id=42&state={}",
        alice_state_param
    );
    let resp = app
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri(&callback_uri)
                .header("Cookie", &combined_cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_callback_redirect(&resp, "error", Some("session_mismatch"));

    // And critically: no installation row got written.
    let inst = db::get_github_installation(&pool).await.unwrap();
    assert!(
        inst.is_none(),
        "session_mismatch must not write the installation row"
    );
}

#[tokio::test]
async fn callback_install_cancelled_redirects_with_error() {
    let mock = MockServer::start().await;
    let (app, _) =
        test_app_with_config(config_with_github(github_config_for_mock(&mock.uri()))).await;
    let cookie = make_test_cookie(&app, "alice").await.unwrap();

    let resp = app
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/v1/auth/github/callback?error=access_denied&error_description=user+cancelled")
                .header("Cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_callback_redirect(&resp, "error", Some("install_denied"));
}

#[tokio::test]
async fn callback_missing_installation_redirects_with_error() {
    let mock = MockServer::start().await;
    let (app, _) =
        test_app_with_config(config_with_github(github_config_for_mock(&mock.uri()))).await;
    let cookie = make_test_cookie(&app, "alice").await.unwrap();

    // No `installation_id` param — just `state`.
    let resp = app
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/v1/auth/github/callback?state=xyz")
                .header("Cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_callback_redirect(&resp, "error", Some("missing_installation"));
}

#[tokio::test]
async fn callback_non_integer_installation_redirects_with_error() {
    let mock = MockServer::start().await;
    let (app, _) =
        test_app_with_config(config_with_github(github_config_for_mock(&mock.uri()))).await;
    let cookie = make_test_cookie(&app, "alice").await.unwrap();

    // A non-integer installation_id must be rejected before any GitHub call.
    let resp = app
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/v1/auth/github/callback?installation_id=not-a-number&state=xyz")
                .header("Cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_callback_redirect(&resp, "error", Some("bad_installation"));
}

#[tokio::test]
async fn callback_success_writes_row_and_emits_event() {
    let mock = MockServer::start().await;
    mount_installation_mocks(&mock, 42).await;

    let cfg = config_with_github(github_config_for_mock(&mock.uri()));
    let (app, pool, events_tx) = test_app_with_config_and_events(cfg).await;
    let cookie = make_test_cookie(&app, "alice").await.unwrap();
    let mut events_rx = events_tx.subscribe();

    // Start to get a real state cookie + matching state query param.
    let start_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/v1/auth/github/start")
                .header("Cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let cookie_line = state_cookie_header(&start_resp).expect("state cookie set");
    let raw_state = extract_state_param(&location(&start_resp)).expect("state param in URL");
    let combined_cookie = format!("{}; {}", cookie, cookie_line);

    let callback_uri = format!(
        "/api/v1/auth/github/callback?installation_id=42&setup_action=install&state={}",
        raw_state
    );
    let resp = app
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri(&callback_uri)
                .header("Cookie", &combined_cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_callback_redirect(&resp, "success", None);
    let loc = location(&resp);
    assert!(
        loc.starts_with("http://localhost:5173/"),
        "expected redirect back to visualizer root, got {}",
        loc
    );

    // DB row
    let inst = db::get_github_installation(&pool)
        .await
        .unwrap()
        .expect("installation saved");
    assert_eq!(inst.installation_id, 42);
    assert_eq!(inst.account_login, "acme-org");
    assert_eq!(inst.account_type.as_deref(), Some("Organization"));
    assert_eq!(inst.app_slug, "saturn-app");
    assert_eq!(inst.bot_login, "saturn-app[bot]");
    assert_eq!(inst.bot_user_id, Some(99887766));
    assert_eq!(inst.repository_selection.as_deref(), Some("selected"));
    assert!(inst.connected_by_user_id.is_some());

    // SSE event carries the installed-on account.
    let event = events_rx.try_recv().expect("event emitted");
    match event {
        SystemEvent::GithubConnected {
            github_login,
            by_user_id,
        } => {
            assert_eq!(github_login, "acme-org");
            // User-initiated connect: the acting user is carried, not null.
            assert!(by_user_id.is_some());
        }
        other => panic!("unexpected event: {:?}", other),
    }
}

/// GitHub doesn't reliably echo `state` back to a fresh-install Setup URL;
/// the callback must still succeed via the state cookie (uid binding) alone,
/// without the query param.
#[tokio::test]
async fn callback_succeeds_without_state_param() {
    let mock = MockServer::start().await;
    mount_installation_mocks(&mock, 42).await;
    let cfg = config_with_github(github_config_for_mock(&mock.uri()));
    let (app, pool, _events) = test_app_with_config_and_events(cfg).await;
    let cookie = make_test_cookie(&app, "alice").await.unwrap();

    let start_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/v1/auth/github/start")
                .header("Cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let cookie_line = state_cookie_header(&start_resp).expect("state cookie set");
    let combined_cookie = format!("{}; {}", cookie, cookie_line);

    // Note: no `state` query param — mimics GitHub's Setup-URL redirect.
    let resp = app
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/v1/auth/github/callback?installation_id=42&setup_action=install")
                .header("Cookie", &combined_cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_callback_redirect(&resp, "success", None);
    assert!(
        db::get_github_installation(&pool).await.unwrap().is_some(),
        "install should persist without a state query param"
    );
}

/// A stale session cookie (user row deleted, e.g. DB wipe) must redirect with
/// `code=session_lost`, not raw 401 JSON — the callback is a public route so
/// auth middleware can't short-circuit this UX.
#[tokio::test]
async fn callback_stale_session_redirects_with_session_lost() {
    let mock = MockServer::start().await;
    let cfg = config_with_github(github_config_for_mock(&mock.uri()));
    let (app, pool, _events) = test_app_with_config_and_events(cfg).await;
    let cookie = make_test_cookie(&app, "alice").await.unwrap();

    let start_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/v1/auth/github/start")
                .header("Cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let state_cookie_line = state_cookie_header(&start_resp).expect("state cookie set");
    let raw_state = extract_state_param(&location(&start_resp)).expect("state param in URL");

    // Simulate "DB wiped" by deleting alice directly. Her session cookie is
    // still valid (signed, in-jar) but the user row is gone.
    sqlx::query("DELETE FROM users")
        .execute(&pool)
        .await
        .expect("delete users");

    let combined_cookie = format!("{}; {}", cookie, state_cookie_line);
    let callback_uri = format!(
        "/api/v1/auth/github/callback?installation_id=42&state={}",
        raw_state
    );
    let resp = app
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri(&callback_uri)
                .header("Cookie", &combined_cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_callback_redirect(&resp, "error", Some("session_lost"));
}

/// No session cookie at all — e.g. the browser cleared cookies between /start
/// and the GitHub round-trip, or an attacker is invoking /callback directly.
#[tokio::test]
async fn callback_without_session_redirects_with_session_lost() {
    let mock = MockServer::start().await;
    let cfg = config_with_github(github_config_for_mock(&mock.uri()));
    let (app, _pool, _events) = test_app_with_config_and_events(cfg).await;
    let cookie = make_test_cookie(&app, "alice").await.unwrap();

    let start_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/v1/auth/github/start")
                .header("Cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let state_cookie_line = state_cookie_header(&start_resp).expect("state cookie set");
    let raw_state = extract_state_param(&location(&start_resp)).expect("state param in URL");

    let callback_uri = format!(
        "/api/v1/auth/github/callback?installation_id=42&state={}",
        raw_state
    );
    let resp = app
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri(&callback_uri)
                .header("Cookie", &state_cookie_line)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_callback_redirect(&resp, "error", Some("session_lost"));
}

#[tokio::test]
async fn status_requires_auth() {
    let (app, _) = test_app_with_config(unconfigured_github_config()).await;
    let resp = app
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/v1/auth/github/status")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn status_not_configured_reports_configured_false() {
    let (app, _) = test_app_with_config(unconfigured_github_config()).await;
    let cookie = make_test_cookie(&app, "alice").await.unwrap();

    let resp = app
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/v1/auth/github/status")
                .header("Cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp).await;
    assert_eq!(body["configured"], serde_json::Value::Bool(false));
    assert_eq!(body["connected"], serde_json::Value::Bool(false));
    assert!(body.get("account_login").is_none());
}

#[tokio::test]
async fn status_configured_but_disconnected() {
    let mock = MockServer::start().await;
    let (app, _) =
        test_app_with_config(config_with_github(github_config_for_mock(&mock.uri()))).await;
    let cookie = make_test_cookie(&app, "alice").await.unwrap();

    let resp = app
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/v1/auth/github/status")
                .header("Cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp).await;
    assert_eq!(body["configured"], serde_json::Value::Bool(true));
    assert_eq!(body["connected"], serde_json::Value::Bool(false));
}

#[tokio::test]
async fn status_connected_reports_installation() {
    let (app, pool) = test_app_with_config(unconfigured_github_config()).await;
    let cookie = make_test_cookie(&app, "alice").await.unwrap();
    let user = db::get_user_by_name(&pool, "alice").await.unwrap().unwrap();

    db::save_github_installation(
        &pool,
        42,
        "acme-org",
        Some("Organization"),
        "saturn-app",
        "saturn-app[bot]",
        Some(99887766),
        Some("selected"),
        Some(&user.id),
    )
    .await
    .unwrap();

    let resp = app
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/v1/auth/github/status")
                .header("Cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp).await;

    assert_eq!(body["connected"], serde_json::Value::Bool(true));
    assert_eq!(body["account_login"], "acme-org");
    assert_eq!(body["bot_login"], "saturn-app[bot]");
    assert_eq!(body["repository_selection"], "selected");
    assert_eq!(body["connected_by"]["display_name"], "alice");
}

/// A stored App registration whose key won't decrypt must surface as
/// `key_error`, even with valid config/env credentials also present — it
/// hard-stops rather than silently falling back to the config App.
#[tokio::test]
async fn status_reports_key_error_when_stored_key_unreadable() {
    let mock = MockServer::start().await;
    let (app, pool) =
        test_app_with_config(config_with_github(github_config_for_mock(&mock.uri()))).await;
    let cookie = make_test_cookie(&app, "alice").await.unwrap();
    db::save_github_app(
        &pool,
        4082501,
        "saturn-app",
        None,
        b"not-real-ciphertext-blob",
        None,
        None,
        Some("manifest"),
        Some("octocat"),
        None,
    )
    .await
    .unwrap();

    let resp = app
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/v1/auth/github/status")
                .header("Cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp).await;
    assert_eq!(body["key_error"], serde_json::Value::Bool(true));
    // Hard-stopped: not "provisioned", not "configured" — no config fallback.
    assert_eq!(body["provisioned"], serde_json::Value::Bool(false));
    assert_eq!(body["configured"], serde_json::Value::Bool(false));
}

/// `/repositories` must reject with `github_key_error` (503) when the stored
/// App key is unreadable — fail closed, never minting via the config App.
#[tokio::test]
async fn repositories_returns_key_error_when_stored_key_unreadable() {
    let mock = MockServer::start().await;
    let (app, pool) =
        test_app_with_config(config_with_github(github_config_for_mock(&mock.uri()))).await;
    let cookie = make_test_cookie(&app, "alice").await.unwrap();
    db::save_github_app(
        &pool,
        4082501,
        "saturn-app",
        None,
        b"not-real-ciphertext-blob",
        None,
        None,
        Some("manifest"),
        None,
        None,
    )
    .await
    .unwrap();

    let resp = app
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/v1/auth/github/repositories")
                .header("Cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    let body = body_json(resp).await;
    assert_eq!(body["code"], "github_key_error");
    // The config App must NOT have been used — no GitHub call was made.
    assert!(mock.received_requests().await.unwrap().is_empty());
}

/// Mount the token-mint + installation-repositories endpoints used by the
/// `/repositories` and `/pool` handlers.
async fn mount_repo_universe(mock: &MockServer, repos: &[(i64, &str)]) {
    Mock::given(method("POST"))
        .and(path("/app/installations/42/access_tokens"))
        .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({
            "token": "ghs_list",
            "expires_at": "2099-01-01T00:00:00Z",
        })))
        .mount(mock)
        .await;
    let repos_json: Vec<_> = repos
        .iter()
        .map(|(id, name)| serde_json::json!({ "id": id, "full_name": name }))
        .collect();
    Mock::given(method("GET"))
        .and(path("/installation/repositories"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "total_count": repos.len(),
            "repositories": repos_json,
        })))
        .mount(mock)
        .await;
}

async fn seed_installation(pool: &sqlx::SqlitePool, user_id: &str) {
    db::save_github_installation(
        pool,
        42,
        "acme-org",
        Some("Organization"),
        "saturn-app",
        "saturn-app[bot]",
        Some(99887766),
        Some("selected"),
        Some(user_id),
    )
    .await
    .unwrap();
}

/// Mount the GitHub-side uninstall the disconnect handler performs.
async fn mount_uninstall(mock: &MockServer, installation_id: i64, status: u16) {
    Mock::given(method("DELETE"))
        .and(path(format!("/app/installations/{installation_id}")))
        .respond_with(ResponseTemplate::new(status))
        .mount(mock)
        .await;
}

#[tokio::test]
async fn repositories_requires_connection() {
    let mock = MockServer::start().await;
    let (app, _) =
        test_app_with_config(config_with_github(github_config_for_mock(&mock.uri()))).await;
    let cookie = make_test_cookie(&app, "alice").await.unwrap();

    let resp = app
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/v1/auth/github/repositories")
                .header("Cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CONFLICT);
}

#[tokio::test]
async fn repositories_lists_universe_with_pool_flags() {
    let mock = MockServer::start().await;
    mount_repo_universe(&mock, &[(11, "acme/alpha"), (22, "acme/beta")]).await;
    let (app, pool) =
        test_app_with_config(config_with_github(github_config_for_mock(&mock.uri()))).await;
    let cookie = make_test_cookie(&app, "alice").await.unwrap();
    let user = db::get_user_by_name(&pool, "alice").await.unwrap().unwrap();
    seed_installation(&pool, &user.id).await;

    // Pool restricts to just alpha.
    db::set_repo_pool(
        &pool,
        &[saturn::db::GithubRepo {
            id: 11,
            full_name: "acme/alpha".into(),
        }],
    )
    .await
    .unwrap();

    let resp = app
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/v1/auth/github/repositories")
                .header("Cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp).await;
    assert_eq!(body["selection_active"], serde_json::Value::Bool(true));
    let repos = body["repositories"].as_array().unwrap();
    assert_eq!(repos.len(), 2);
    let alpha = repos.iter().find(|r| r["id"] == 11).unwrap();
    let beta = repos.iter().find(|r| r["id"] == 22).unwrap();
    assert_eq!(alpha["in_pool"], serde_json::Value::Bool(true));
    assert_eq!(beta["in_pool"], serde_json::Value::Bool(false));
}

#[tokio::test]
async fn set_pool_persists_subset() {
    let mock = MockServer::start().await;
    mount_repo_universe(&mock, &[(11, "acme/alpha"), (22, "acme/beta")]).await;
    let (app, pool) =
        test_app_with_config(config_with_github(github_config_for_mock(&mock.uri()))).await;
    let cookie = make_test_cookie(&app, "alice").await.unwrap();
    let user = db::get_user_by_name(&pool, "alice").await.unwrap().unwrap();
    seed_installation(&pool, &user.id).await;

    let resp = app
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri("/api/v1/auth/github/pool")
                .header("Cookie", &cookie)
                .header("Content-Type", "application/json")
                .body(Body::from(r#"{"repo_ids":[22]}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp).await;
    assert_eq!(body["selection_active"], serde_json::Value::Bool(true));

    let stored = db::get_repo_pool(&pool).await.unwrap();
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].id, 22);
    assert_eq!(stored[0].full_name, "acme/beta");
}

#[tokio::test]
async fn set_pool_whole_universe_normalizes_to_empty() {
    let mock = MockServer::start().await;
    mount_repo_universe(&mock, &[(11, "acme/alpha"), (22, "acme/beta")]).await;
    let (app, pool) =
        test_app_with_config(config_with_github(github_config_for_mock(&mock.uri()))).await;
    let cookie = make_test_cookie(&app, "alice").await.unwrap();
    let user = db::get_user_by_name(&pool, "alice").await.unwrap().unwrap();
    seed_installation(&pool, &user.id).await;

    let resp = app
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri("/api/v1/auth/github/pool")
                .header("Cookie", &cookie)
                .header("Content-Type", "application/json")
                .body(Body::from(r#"{"repo_ids":[11,22]}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp).await;
    // Selecting everything is the canonical "all" state — stored as empty pool.
    assert_eq!(body["selection_active"], serde_json::Value::Bool(false));
    assert!(db::get_repo_pool(&pool).await.unwrap().is_empty());
}

#[tokio::test]
async fn set_pool_dedups_duplicates_when_normalizing() {
    let mock = MockServer::start().await;
    mount_repo_universe(&mock, &[(11, "acme/alpha"), (22, "acme/beta")]).await;
    let (app, pool) =
        test_app_with_config(config_with_github(github_config_for_mock(&mock.uri()))).await;
    let cookie = make_test_cookie(&app, "alice").await.unwrap();
    let user = db::get_user_by_name(&pool, "alice").await.unwrap().unwrap();
    seed_installation(&pool, &user.id).await;

    // Duplicate ids covering the whole universe must still normalize to "all".
    let resp = app
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri("/api/v1/auth/github/pool")
                .header("Cookie", &cookie)
                .header("Content-Type", "application/json")
                .body(Body::from(r#"{"repo_ids":[11,11,22,22]}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp).await;
    assert_eq!(body["selection_active"], serde_json::Value::Bool(false));
    assert!(db::get_repo_pool(&pool).await.unwrap().is_empty());
}

#[tokio::test]
async fn repositories_prunes_stale_pool_entries() {
    let mock = MockServer::start().await;
    mount_repo_universe(&mock, &[(11, "acme/alpha"), (22, "acme/beta")]).await;
    let (app, pool) =
        test_app_with_config(config_with_github(github_config_for_mock(&mock.uri()))).await;
    let cookie = make_test_cookie(&app, "alice").await.unwrap();
    let user = db::get_user_by_name(&pool, "alice").await.unwrap().unwrap();
    seed_installation(&pool, &user.id).await;

    // Pool references repo 99, which is no longer in the installation.
    db::set_repo_pool(
        &pool,
        &[
            saturn::db::GithubRepo {
                id: 11,
                full_name: "acme/alpha".into(),
            },
            saturn::db::GithubRepo {
                id: 99,
                full_name: "acme/ghost".into(),
            },
        ],
    )
    .await
    .unwrap();

    let resp = app
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/v1/auth/github/repositories")
                .header("Cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    // The stale entry is pruned from the persisted pool (self-heal), leaving
    // only the still-installed repo.
    let stored = db::get_repo_pool(&pool).await.unwrap();
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].id, 11);
}

#[tokio::test]
async fn repositories_prunes_stale_agent_extras() {
    let mock = MockServer::start().await;
    mount_repo_universe(&mock, &[(11, "acme/alpha"), (22, "acme/beta")]).await;
    let (app, pool) =
        test_app_with_config(config_with_github(github_config_for_mock(&mock.uri()))).await;
    let cookie = make_test_cookie(&app, "alice").await.unwrap();
    let user = db::get_user_by_name(&pool, "alice").await.unwrap().unwrap();
    seed_installation(&pool, &user.id).await;
    let agent = create_test_agent(&pool, "Worker", None).await;

    // One valid extra (11) and one stale (99, no longer installed).
    for repo in [
        saturn::db::GithubRepo {
            id: 11,
            full_name: "acme/alpha".into(),
        },
        saturn::db::GithubRepo {
            id: 99,
            full_name: "acme/ghost".into(),
        },
    ] {
        db::add_agent_repo_extra(&pool, &agent.id, &repo)
            .await
            .unwrap();
    }

    let resp = app
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/v1/auth/github/repositories")
                .header("Cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    let extras = db::get_agent_repo_extras(&pool, &agent.id).await.unwrap();
    assert_eq!(extras.len(), 1, "stale extra must be pruned");
    assert_eq!(extras[0].id, 11);
}

#[tokio::test]
async fn set_pool_rejects_repo_outside_installation() {
    let mock = MockServer::start().await;
    mount_repo_universe(&mock, &[(11, "acme/alpha")]).await;
    let (app, pool) =
        test_app_with_config(config_with_github(github_config_for_mock(&mock.uri()))).await;
    let cookie = make_test_cookie(&app, "alice").await.unwrap();
    let user = db::get_user_by_name(&pool, "alice").await.unwrap().unwrap();
    seed_installation(&pool, &user.id).await;

    let resp = app
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri("/api/v1/auth/github/pool")
                .header("Cookie", &cookie)
                .header("Content-Type", "application/json")
                .body(Body::from(r#"{"repo_ids":[999]}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let body = body_json(resp).await;
    assert_eq!(body["code"], "repo_not_installed");
    // Nothing persisted on rejection.
    assert!(db::get_repo_pool(&pool).await.unwrap().is_empty());
}

#[tokio::test]
async fn disconnect_clears_repo_pool() {
    let mock = MockServer::start().await;
    mount_uninstall(&mock, 42, 204).await;
    let (app, pool, _events) =
        test_app_with_config_and_events(config_with_github(github_config_for_mock(&mock.uri())))
            .await;
    let cookie = make_test_cookie(&app, "alice").await.unwrap();
    let user = db::get_user_by_name(&pool, "alice").await.unwrap().unwrap();
    seed_installation(&pool, &user.id).await;
    db::set_repo_pool(
        &pool,
        &[saturn::db::GithubRepo {
            id: 11,
            full_name: "acme/alpha".into(),
        }],
    )
    .await
    .unwrap();

    let resp = app
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/v1/auth/github/disconnect")
                .header("Cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(
        db::get_repo_pool(&pool).await.unwrap().is_empty(),
        "disconnect must clear the repo pool"
    );
}

#[tokio::test]
async fn disconnect_clears_agent_extras() {
    let mock = MockServer::start().await;
    mount_uninstall(&mock, 42, 204).await;
    let (app, pool, _events) =
        test_app_with_config_and_events(config_with_github(github_config_for_mock(&mock.uri())))
            .await;
    let cookie = make_test_cookie(&app, "alice").await.unwrap();
    let user = db::get_user_by_name(&pool, "alice").await.unwrap().unwrap();
    seed_installation(&pool, &user.id).await;
    let agent = create_test_agent(&pool, "Worker", None).await;
    db::add_agent_repo_extra(
        &pool,
        &agent.id,
        &saturn::db::GithubRepo {
            id: 11,
            full_name: "acme/alpha".into(),
        },
    )
    .await
    .unwrap();

    let resp = app
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/v1/auth/github/disconnect")
                .header("Cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(
        db::get_agent_repo_extras(&pool, &agent.id)
            .await
            .unwrap()
            .is_empty(),
        "disconnect must clear per-agent repo extras"
    );
}

#[tokio::test]
async fn disconnect_requires_auth() {
    let (app, _) = test_app_with_config(unconfigured_github_config()).await;
    let resp = app
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/v1/auth/github/disconnect")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn disconnect_clears_row_and_emits_event() {
    let mock = MockServer::start().await;
    mount_uninstall(&mock, 42, 204).await;
    let (app, pool, events_tx) =
        test_app_with_config_and_events(config_with_github(github_config_for_mock(&mock.uri())))
            .await;
    let cookie = make_test_cookie(&app, "alice").await.unwrap();
    let user = db::get_user_by_name(&pool, "alice").await.unwrap().unwrap();

    db::save_github_installation(
        &pool,
        42,
        "acme-org",
        None,
        "saturn-app",
        "saturn-app[bot]",
        None,
        None,
        Some(&user.id),
    )
    .await
    .unwrap();
    let mut events_rx = events_tx.subscribe();

    let resp = app
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/v1/auth/github/disconnect")
                .header("Cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    assert!(
        db::get_github_installation(&pool).await.unwrap().is_none(),
        "installation should be deleted"
    );

    let event = events_rx.try_recv().expect("event emitted");
    match event {
        SystemEvent::GithubDisconnected { by_user_id } => {
            assert_eq!(by_user_id.as_deref(), Some(user.id.as_str()));
        }
        other => panic!("unexpected event: {:?}", other),
    }
}

#[tokio::test]
async fn disconnect_treats_gone_installation_as_success() {
    // GitHub already forgot the installation: 404 on DELETE still counts as
    // uninstalled — clear local state instead of stranding it.
    let mock = MockServer::start().await;
    mount_uninstall(&mock, 42, 404).await;
    let (app, pool, _events) =
        test_app_with_config_and_events(config_with_github(github_config_for_mock(&mock.uri())))
            .await;
    let cookie = make_test_cookie(&app, "alice").await.unwrap();
    let user = db::get_user_by_name(&pool, "alice").await.unwrap().unwrap();
    seed_installation(&pool, &user.id).await;

    let resp = app
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/v1/auth/github/disconnect")
                .header("Cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(db::get_github_installation(&pool).await.unwrap().is_none());
}

#[tokio::test]
async fn disconnect_keeps_row_when_github_uninstall_fails() {
    let mock = MockServer::start().await;
    mount_uninstall(&mock, 42, 500).await;
    let (app, pool, events_tx) =
        test_app_with_config_and_events(config_with_github(github_config_for_mock(&mock.uri())))
            .await;
    let cookie = make_test_cookie(&app, "alice").await.unwrap();
    let user = db::get_user_by_name(&pool, "alice").await.unwrap().unwrap();
    seed_installation(&pool, &user.id).await;
    let mut events_rx = events_tx.subscribe();

    let resp = app
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/v1/auth/github/disconnect")
                .header("Cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    // Uninstall failed on GitHub: report it, change nothing locally.
    assert_eq!(resp.status(), StatusCode::BAD_GATEWAY);
    assert_eq!(body_json(resp).await["code"], "github_unreachable");
    assert!(db::get_github_installation(&pool).await.unwrap().is_some());
    assert!(events_rx.try_recv().is_err());
}

#[tokio::test]
async fn disconnect_without_installation_conflicts() {
    let mock = MockServer::start().await;
    let (app, _) =
        test_app_with_config(config_with_github(github_config_for_mock(&mock.uri()))).await;
    let cookie = make_test_cookie(&app, "alice").await.unwrap();

    let resp = app
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/v1/auth/github/disconnect")
                .header("Cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CONFLICT);
    assert_eq!(body_json(resp).await["code"], "github_not_connected");
}

/// Read a response body as text (HTML form).
async fn body_text(resp: axum::response::Response) -> String {
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .expect("read body");
    String::from_utf8(bytes.to_vec()).expect("utf8 body")
}

/// Extract a hidden form field's value: `name="<field>" value="..."`.
fn extract_form_value(html: &str, field: &str) -> Option<String> {
    let needle = format!("name=\"{field}\" value=\"");
    let start = html.find(&needle)? + needle.len();
    let rest = &html[start..];
    let end = rest.find('"')?;
    Some(rest[..end].to_string())
}

/// URL config present (callback + post-auth) but NO App creds → resolver reports
/// NotProvisioned, so the manifest `/app/new` flow is available.
fn github_url_only_config(github_base: &str, api_base: &str) -> GithubConfig {
    GithubConfig {
        app_id: None,
        app_slug: None,
        private_key: None,
        callback_url: Some("https://saturn.test/api/v1/auth/github/callback".into()),
        post_auth_redirect: Some("https://saturn.test/".into()),
        github_base: github_base.into(),
        api_base: api_base.into(),
    }
}

#[tokio::test]
async fn app_new_returns_autosubmit_manifest_form() {
    let (app, _) = test_app_with_config(config_with_github(github_url_only_config(
        "https://github.test",
        "https://api.github.test",
    )))
    .await;
    let cookie = make_test_cookie(&app, "alice").await.unwrap();
    let resp = app
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/v1/auth/github/app/new")
                .header("Cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(
        state_cookie_header(&resp).is_some(),
        "state cookie must be set"
    );
    let html = body_text(resp).await;
    assert!(
        html.contains("action=\"https://github.test/settings/apps/new\""),
        "form posts to the user account create URL: {html}"
    );
    assert!(html.contains("name=\"manifest\""));
    assert!(html.contains("name=\"state\""));
    // Manifest JSON is HTML-attribute-escaped inside the value.
    assert!(
        html.contains("&quot;contents&quot;"),
        "manifest must be escaped: {html}"
    );
}

#[tokio::test]
async fn app_new_manifest_urls_follow_request_origin_over_config() {
    // Origin wins: a stale config pin must not end up registered on the App.
    let (app, _) = test_app_with_config(config_with_github(github_url_only_config(
        "https://github.test",
        "https://api.github.test",
    )))
    .await;
    let cookie = make_test_cookie(&app, "alice").await.unwrap();
    let resp = app
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/v1/auth/github/app/new")
                .header("Cookie", &cookie)
                .header("Host", "myhost:8080")
                .header("X-Forwarded-Proto", "https")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let html = body_text(resp).await;
    assert!(
        html.contains("https://myhost:8080/api/v1/auth/github/callback"),
        "setup/callback URL must derive from the request origin: {html}"
    );
    assert!(
        !html.contains("saturn.test/api/v1/auth/github/callback"),
        "the config pin must not leak into the manifest when an origin exists: {html}"
    );
}

#[tokio::test]
async fn app_new_manifest_falls_back_to_config_without_host() {
    // No derivable origin (oneshot sends no Host): the pin is the fallback.
    let (app, _) = test_app_with_config(config_with_github(github_url_only_config(
        "https://github.test",
        "https://api.github.test",
    )))
    .await;
    let cookie = make_test_cookie(&app, "alice").await.unwrap();
    let resp = app
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/v1/auth/github/app/new")
                .header("Cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let html = body_text(resp).await;
    assert!(
        html.contains("https://saturn.test/api/v1/auth/github/callback"),
        "config pin must be used when no origin is derivable: {html}"
    );
}

#[tokio::test]
async fn app_new_with_owner_targets_org_create_url() {
    let (app, _) = test_app_with_config(config_with_github(github_url_only_config(
        "https://github.test",
        "https://api.github.test",
    )))
    .await;
    let cookie = make_test_cookie(&app, "alice").await.unwrap();
    let resp = app
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/v1/auth/github/app/new?owner=acme-org")
                .header("Cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let html = body_text(resp).await;
    assert!(
        html.contains("action=\"https://github.test/organizations/acme-org/settings/apps/new\""),
        "org create URL: {html}"
    );
}

#[tokio::test]
async fn app_new_rejects_bad_owner() {
    let (app, _) = test_app_with_config(config_with_github(github_url_only_config(
        "https://github.test",
        "https://api.github.test",
    )))
    .await;
    let cookie = make_test_cookie(&app, "alice").await.unwrap();
    let resp = app
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/v1/auth/github/app/new?owner=acme/evil")
                .header("Cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let body = body_json(resp).await;
    assert_eq!(body["code"], "bad_owner");
}

#[tokio::test]
async fn app_new_conflicts_when_already_provisioned() {
    // A config-key App resolves -> already provisioned -> manifest create blocked.
    let mock = MockServer::start().await;
    let (app, _) =
        test_app_with_config(config_with_github(github_config_for_mock(&mock.uri()))).await;
    let cookie = make_test_cookie(&app, "alice").await.unwrap();
    let resp = app
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/v1/auth/github/app/new")
                .header("Cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CONFLICT);
    let body = body_json(resp).await;
    assert_eq!(body["code"], "github_already_provisioned");
}

/// Mount the conversions endpoint returning a created App (with PEM).
async fn mount_conversions(mock: &MockServer, code: &str) {
    Mock::given(method("POST"))
        .and(path(format!("/app-manifests/{code}/conversions")))
        .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({
            "id": 4082501,
            "slug": "saturn-acme",
            "client_id": "Iv1.abc",
            "client_secret": "cs_xyz",
            "webhook_secret": "wh_xyz",
            "pem": TEST_KEY,
            "owner": { "login": "acme-org" },
        })))
        .mount(mock)
        .await;
}

/// Drive `/app/new` to mint a real signed state cookie + nonce for the callback.
async fn provision_state(app: &axum::Router, session: &str) -> (String, String) {
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/v1/auth/github/app/new")
                .header("Cookie", session)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let state_cookie = state_cookie_header(&resp).expect("state cookie");
    let html = body_text(resp).await;
    let nonce = extract_form_value(&html, "state").expect("nonce in form");
    (state_cookie, nonce)
}

#[tokio::test]
async fn app_callback_provisions_and_stores_encrypted_app() {
    let mock = MockServer::start().await;
    mount_conversions(&mock, "thecode123").await;
    let (app, pool) = test_app_with_config(config_with_github(github_url_only_config(
        "https://github.test",
        &mock.uri(),
    )))
    .await;
    let session = make_test_cookie(&app, "alice").await.unwrap();
    let user = db::get_user_by_name(&pool, "alice").await.unwrap().unwrap();
    let (state_cookie, nonce) = provision_state(&app, &session).await;

    let resp = app
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri(format!(
                    "/api/v1/auth/github/app/callback?code=thecode123&state={nonce}"
                ))
                .header("Cookie", format!("{session}; {state_cookie}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(resp.status().is_redirection(), "callback redirects");
    let loc = location(&resp);
    // Create ≠ install: success chains straight into the install flow rather
    // than returning to the app.
    assert!(
        loc.ends_with("/auth/github/start"),
        "success continues into install: {loc}"
    );

    // Stored row carries the provenance and an ENCRYPTED key (not plaintext).
    let row = db::get_github_app(&pool).await.unwrap().expect("app row");
    assert_eq!(row.app_id, 4082501);
    assert_eq!(row.slug, "saturn-acme");
    assert_eq!(row.source.as_deref(), Some("manifest"));
    assert_eq!(row.owner_login.as_deref(), Some("acme-org"));
    assert_eq!(row.connected_by_user_id.as_deref(), Some(user.id.as_str()));
    assert_ne!(
        row.enc_private_key,
        TEST_KEY.as_bytes(),
        "private key must be stored encrypted, not plaintext"
    );
}

#[tokio::test]
async fn app_callback_rejects_bad_state() {
    let mock = MockServer::start().await;
    mount_conversions(&mock, "thecode123").await;
    let (app, pool) = test_app_with_config(config_with_github(github_url_only_config(
        "https://github.test",
        &mock.uri(),
    )))
    .await;
    let session = make_test_cookie(&app, "alice").await.unwrap();
    let (state_cookie, _nonce) = provision_state(&app, &session).await;

    // Wrong state param (not the cookie's nonce) -> invalid_state, no provision.
    let resp = app
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/v1/auth/github/app/callback?code=thecode123&state=wrongnonce")
                .header("Cookie", format!("{session}; {state_cookie}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(resp.status().is_redirection());
    let loc = location(&resp);
    assert!(loc.contains("github_auth=error"), "{loc}");
    assert!(loc.contains("err=invalid_state"), "{loc}");
    assert!(
        db::get_github_app(&pool).await.unwrap().is_none(),
        "no App stored on bad state"
    );
}

#[tokio::test]
async fn app_callback_conversion_error_redirects_without_leaking_code() {
    let mock = MockServer::start().await;
    // Conversions fails with a body echoing the code — neither code nor body
    // may appear in the outbound redirect.
    Mock::given(method("POST"))
        .and(path("/app-manifests/leakycode/conversions"))
        .respond_with(ResponseTemplate::new(422).set_body_string("leakycode pem ghs_secret"))
        .mount(&mock)
        .await;
    let (app, pool) = test_app_with_config(config_with_github(github_url_only_config(
        "https://github.test",
        &mock.uri(),
    )))
    .await;
    let session = make_test_cookie(&app, "alice").await.unwrap();
    let (state_cookie, nonce) = provision_state(&app, &session).await;

    let resp = app
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri(format!(
                    "/api/v1/auth/github/app/callback?code=leakycode&state={nonce}"
                ))
                .header("Cookie", format!("{session}; {state_cookie}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(resp.status().is_redirection());
    let loc = location(&resp);
    assert!(loc.contains("err=conversion_failed"), "{loc}");
    assert!(
        !loc.contains("leakycode"),
        "code must not leak into redirect: {loc}"
    );
    assert!(
        !loc.contains("ghs_secret"),
        "body must not leak into redirect: {loc}"
    );
    assert!(db::get_github_app(&pool).await.unwrap().is_none());
}

#[tokio::test]
async fn app_new_requires_auth() {
    let (app, _) = test_app_with_config(config_with_github(github_url_only_config(
        "https://github.test",
        "https://api.github.test",
    )))
    .await;
    let resp = app
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/v1/auth/github/app/new")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn app_callback_denied_by_user_redirects() {
    // The `error` arm short-circuits before state/exchange; no cookies needed.
    let (app, pool) = test_app_with_config(config_with_github(github_url_only_config(
        "https://github.test",
        "https://api.github.test",
    )))
    .await;
    let resp = app
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/v1/auth/github/app/callback?error=access_denied&error_description=nope")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(resp.status().is_redirection());
    let loc = location(&resp);
    assert!(loc.contains("err=provision_denied"), "{loc}");
    assert!(db::get_github_app(&pool).await.unwrap().is_none());
}

#[tokio::test]
async fn app_callback_missing_code_redirects() {
    let mock = MockServer::start().await;
    mount_conversions(&mock, "unused").await;
    let (app, pool) = test_app_with_config(config_with_github(github_url_only_config(
        "https://github.test",
        &mock.uri(),
    )))
    .await;
    let session = make_test_cookie(&app, "alice").await.unwrap();
    let (state_cookie, nonce) = provision_state(&app, &session).await;

    // Valid state, but no `code` param.
    let resp = app
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri(format!("/api/v1/auth/github/app/callback?state={nonce}"))
                .header("Cookie", format!("{session}; {state_cookie}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(resp.status().is_redirection());
    assert!(location(&resp).contains("err=missing_code"));
    assert!(db::get_github_app(&pool).await.unwrap().is_none());
}

#[tokio::test]
async fn app_callback_rejects_session_uid_mismatch() {
    // alice mints the state cookie (bound to alice's uid); bob completes the
    // callback with alice's state cookie + matching nonce. The uid binding must
    // reject it — the cross-session graft defense.
    let mock = MockServer::start().await;
    mount_conversions(&mock, "thecode123").await;
    let (app, pool) = test_app_with_config(config_with_github(github_url_only_config(
        "https://github.test",
        &mock.uri(),
    )))
    .await;
    let alice = make_test_cookie(&app, "alice").await.unwrap();
    let bob = make_test_cookie(&app, "bob").await.unwrap();
    let (alice_state, nonce) = provision_state(&app, &alice).await;

    let resp = app
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri(format!(
                    "/api/v1/auth/github/app/callback?code=thecode123&state={nonce}"
                ))
                .header("Cookie", format!("{bob}; {alice_state}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(resp.status().is_redirection());
    assert!(location(&resp).contains("err=session_mismatch"));
    assert!(
        db::get_github_app(&pool).await.unwrap().is_none(),
        "no App stored on a cross-session graft attempt"
    );
}

#[tokio::test]
async fn app_callback_already_provisioned_does_not_overwrite() {
    // Race: state cookie minted while NotProvisioned, but a registration appears
    // before the callback. The post-auth re-check must refuse to overwrite — and
    // must short-circuit BEFORE the conversions exchange.
    let mock = MockServer::start().await;
    mount_conversions(&mock, "thecode123").await;
    let (app, pool) = test_app_with_config(config_with_github(github_url_only_config(
        "https://github.test",
        &mock.uri(),
    )))
    .await;
    let session = make_test_cookie(&app, "alice").await.unwrap();
    let (state_cookie, nonce) = provision_state(&app, &session).await;

    // A registration lands after /app/new but before the callback.
    db::save_github_app(
        &pool,
        999,
        "pre-existing",
        None,
        b"existing-key-blob",
        None,
        None,
        Some("manifest"),
        Some("someone"),
        None,
    )
    .await
    .unwrap();

    let resp = app
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri(format!(
                    "/api/v1/auth/github/app/callback?code=thecode123&state={nonce}"
                ))
                .header("Cookie", format!("{session}; {state_cookie}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(resp.status().is_redirection());
    assert!(location(&resp).contains("err=already_provisioned"));
    // Original row untouched; the conversions endpoint was never called.
    let row = db::get_github_app(&pool).await.unwrap().expect("row");
    assert_eq!(
        row.app_id, 999,
        "existing registration must not be overwritten"
    );
    assert!(
        mock.received_requests().await.unwrap().is_empty(),
        "re-check must short-circuit before the conversions exchange"
    );
}

#[tokio::test]
async fn app_callback_emits_provisioned_event() {
    let mock = MockServer::start().await;
    mount_conversions(&mock, "thecode123").await;
    let (app, pool, events_tx) = test_app_with_config_and_events(config_with_github(
        github_url_only_config("https://github.test", &mock.uri()),
    ))
    .await;
    let session = make_test_cookie(&app, "alice").await.unwrap();
    let user = db::get_user_by_name(&pool, "alice").await.unwrap().unwrap();
    let mut events_rx = events_tx.subscribe();
    let (state_cookie, nonce) = provision_state(&app, &session).await;

    let resp = app
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri(format!(
                    "/api/v1/auth/github/app/callback?code=thecode123&state={nonce}"
                ))
                .header("Cookie", format!("{session}; {state_cookie}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(resp.status().is_redirection());

    // Drain to the provisioned event (ignore any unrelated events first).
    let event = loop {
        match events_rx.try_recv() {
            Ok(SystemEvent::GithubAppProvisioned {
                owner_login,
                by_user_id,
            }) => break (owner_login, by_user_id),
            Ok(_) => continue,
            Err(_) => panic!("GithubAppProvisioned not emitted"),
        }
    };
    assert_eq!(event.0.as_deref(), Some("acme-org"));
    assert_eq!(event.1, user.id);
}

#[tokio::test]
async fn app_new_conflicts_on_unreadable_key() {
    // A stored registration whose key won't decrypt -> Resolve::Unreadable ->
    // app_new must 409 github_key_error (re-provision isn't this endpoint's job).
    let (app, pool) = test_app_with_config(config_with_github(github_url_only_config(
        "https://github.test",
        "https://api.github.test",
    )))
    .await;
    let cookie = make_test_cookie(&app, "alice").await.unwrap();
    db::save_github_app(
        &pool,
        1,
        "x",
        None,
        b"not-decryptable-blob",
        None,
        None,
        Some("manifest"),
        None,
        None,
    )
    .await
    .unwrap();
    let resp = app
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/v1/auth/github/app/new")
                .header("Cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CONFLICT);
    assert_eq!(body_json(resp).await["code"], "github_key_error");
}

#[tokio::test]
async fn status_unprovisioned_reports_no_url_configured_field() {
    // URLs derive from the request origin now — `url_configured` is gone from
    // the contract; an unprovisioned instance is just provisioned:false.
    let (app, _) = test_app_with_config(config_with_github(github_url_only_config(
        "https://github.test",
        "https://api.github.test",
    )))
    .await;
    let cookie = make_test_cookie(&app, "alice").await.unwrap();
    let resp = app
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/v1/auth/github/status")
                .header("Cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let body = body_json(resp).await;
    assert!(body.get("url_configured").is_none());
    assert_eq!(body["provisioned"], serde_json::Value::Bool(false));
    assert_eq!(body["configured"], serde_json::Value::Bool(false));
}

#[tokio::test]
async fn app_deprovision_forgets_manifest_app_and_installation() {
    let (app, pool, events_tx) = test_app_with_config_and_events(config_with_github(
        github_url_only_config("https://github.test", "https://api.github.test"),
    ))
    .await;
    let cookie = make_test_cookie(&app, "alice").await.unwrap();
    let user = db::get_user_by_name(&pool, "alice").await.unwrap().unwrap();
    let mut events_rx = events_tx.subscribe();

    // A manifest App + its installation.
    db::save_github_app(
        &pool,
        4082501,
        "saturn-app",
        None,
        b"enc-key",
        None,
        None,
        Some("manifest"),
        Some("octocat"),
        None,
    )
    .await
    .unwrap();
    db::save_github_installation(
        &pool,
        42,
        "octocat",
        Some("User"),
        "saturn-app",
        "saturn-app[bot]",
        Some(99887766),
        Some("selected"),
        Some(&user.id),
    )
    .await
    .unwrap();

    let resp = app
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/v1/auth/github/app/deprovision")
                .header("Cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    // Both the registration and the installation are gone.
    assert!(db::get_github_app(&pool).await.unwrap().is_none());
    assert!(db::get_github_installation(&pool).await.unwrap().is_none());

    let event = loop {
        match events_rx.try_recv() {
            Ok(SystemEvent::GithubAppDeprovisioned { by_user_id }) => break by_user_id,
            Ok(_) => continue,
            Err(_) => panic!("GithubAppDeprovisioned not emitted"),
        }
    };
    assert_eq!(event, user.id);
}

#[tokio::test]
async fn app_deprovision_rejects_config_app() {
    // A config/env App has no DB row to clear -> 409, nothing deleted.
    let mock = MockServer::start().await;
    let (app, pool) =
        test_app_with_config(config_with_github(github_config_for_mock(&mock.uri()))).await;
    let cookie = make_test_cookie(&app, "alice").await.unwrap();
    db::save_github_installation(
        &pool,
        42,
        "octocat",
        Some("User"),
        "saturn-app",
        "saturn-app[bot]",
        None,
        Some("all"),
        None,
    )
    .await
    .unwrap();

    let resp = app
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/v1/auth/github/app/deprovision")
                .header("Cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CONFLICT);
    assert_eq!(body_json(resp).await["code"], "no_manifest_app");
    // The config App's installation is untouched.
    assert!(db::get_github_installation(&pool).await.unwrap().is_some());
}

#[tokio::test]
async fn app_deprovision_requires_auth() {
    let (app, _) = test_app_with_config(config_with_github(github_url_only_config(
        "https://github.test",
        "https://api.github.test",
    )))
    .await;
    let resp = app
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/v1/auth/github/app/deprovision")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn status_reports_source_provenance() {
    // A stored (manifest) registration reports source:"manifest" + owner — this
    // is the contract that gates the client's "Forget App entirely" action.
    let (app, pool) = test_app_with_config(config_with_github(github_url_only_config(
        "https://github.test",
        "https://api.github.test",
    )))
    .await;
    let cookie = make_test_cookie(&app, "alice").await.unwrap();
    db::save_github_app(
        &pool,
        7,
        "saturn-app",
        None,
        b"enc-key",
        None,
        None,
        Some("manifest"),
        Some("octocat"),
        None,
    )
    .await
    .unwrap();
    let resp = app
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/v1/auth/github/status")
                .header("Cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let body = body_json(resp).await;
    assert_eq!(body["source"], "manifest");
    assert_eq!(body["owner_login"], "octocat");

    // A config/env App (no DB row) reports source:"config" with no owner.
    let mock = MockServer::start().await;
    let (app2, _) =
        test_app_with_config(config_with_github(github_config_for_mock(&mock.uri()))).await;
    let cookie2 = make_test_cookie(&app2, "bob").await.unwrap();
    let resp2 = app2
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/v1/auth/github/status")
                .header("Cookie", &cookie2)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let body2 = body_json(resp2).await;
    assert_eq!(body2["source"], "config");
    assert!(body2.get("owner_login").is_none());
}
