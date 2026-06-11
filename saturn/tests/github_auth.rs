//! Integration tests for the GitHub OAuth App flow.

mod common;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use common::*;
use saturn::config::{Config, GithubConfig};
use saturn::db;
use saturn::events::SystemEvent;
use tower::ServiceExt;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

// =============================================================================
// Helpers
// =============================================================================

fn github_config_for_mock(mock_uri: &str) -> GithubConfig {
    GithubConfig {
        client_id: Some("test-client-id".into()),
        client_secret: Some("test-client-secret".into()),
        callback_url: Some("http://localhost:3000/api/v1/auth/github/callback".into()),
        post_auth_redirect: Some("http://localhost:5173/".into()),
        scope: "repo read:user".into(),
        oauth_base: mock_uri.to_string(),
        api_base: mock_uri.to_string(),
    }
}

fn config_with_github(gh: GithubConfig) -> Config {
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

// =============================================================================
// Start endpoint
// =============================================================================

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
async fn start_redirects_to_github_and_sets_state_cookie() {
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

    // Axum's Redirect::to returns 303 See Other by default for GET redirects.
    assert!(
        resp.status().is_redirection(),
        "expected redirect, got {}",
        resp.status()
    );
    let loc = location(&resp);
    assert!(loc.starts_with(&format!("{}/login/oauth/authorize", mock.uri())));
    assert!(loc.contains("client_id=test-client-id"));
    // URL state param should be non-empty
    let url_state = extract_state_param(&loc).expect("state in URL");
    assert!(!url_state.is_empty());
    // And a matching signed cookie should be set (we don't decode the signature —
    // that's SignedCookieJar's job at the next request).
    assert!(
        state_cookie_header(&resp).is_some(),
        "state cookie must be set"
    );
}

// =============================================================================
// Callback endpoint
// =============================================================================

/// Assert a callback response redirects back to the visualizer with
/// `github_auth=<status>` and (optionally) `code=<code>` query params
/// appended. Preserves existing query params on the base URL.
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
async fn callback_missing_state_cookie_redirects_with_error() {
    let mock = MockServer::start().await;
    let (app, _) =
        test_app_with_config(config_with_github(github_config_for_mock(&mock.uri()))).await;
    let cookie = make_test_cookie(&app, "alice").await.unwrap();

    let resp = app
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/v1/auth/github/callback?code=abc&state=xyz")
                .header("Cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_callback_redirect(&resp, "error", Some("invalid_state"));
}

#[tokio::test]
async fn callback_state_mismatch_redirects_with_error() {
    let mock = MockServer::start().await;
    let cfg = config_with_github(github_config_for_mock(&mock.uri()));
    let (app, _) = test_app_with_config(cfg).await;
    let cookie = make_test_cookie(&app, "alice").await.unwrap();

    // Obtain a state cookie via /start, then deliberately send a different state param.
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
                .uri("/api/v1/auth/github/callback?code=abc&state=DIFFERENT")
                .header("Cookie", &combined_cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_callback_redirect(&resp, "error", Some("invalid_state"));
}

/// Crit #5 format-lock: the state cookie value must carry the JSON
/// `{nonce, uid}` payload, not a bare nonce. A revert to bare-nonce
/// (which would re-open the cross-session graft) shows up as the cookie
/// value no longer containing these markers. The mismatch test below
/// covers the rejection logic; this one covers the *minting* shape so a
/// half-revert is also caught.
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

    // The cookie wire format is `<base64-HMAC><value>` with the JSON
    // value percent-encoded for Set-Cookie. Both encodings include the
    // raw field names verbatim, so a substring check across both forms
    // catches a bare-nonce revert: a 16-hex nonce contains neither
    // "nonce" nor "uid".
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

/// Crit #5: a state cookie minted by user A's session must be rejected if it
/// arrives in user B's session at callback time. Without this binding,
/// attacker B can lure victim A into hitting the callback URL with B's `code`
/// + B's state cookie and graft B's GitHub token onto the canvas-shared
/// `github_connection` row that every agent reads.
#[tokio::test]
async fn callback_session_mismatch_redirects_with_error() {
    let mock = MockServer::start().await;
    let cfg = config_with_github(github_config_for_mock(&mock.uri()));
    let (app, pool, _events) = test_app_with_config_and_events(cfg).await;
    let alice_cookie = make_test_cookie(&app, "alice").await.unwrap();
    let bob_cookie = make_test_cookie(&app, "bob").await.unwrap();

    // Alice starts the OAuth flow and captures her state cookie + state param.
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

    // Bob (different session) replays alice's state at the callback.
    let combined_cookie = format!("{}; {}", bob_cookie, alice_state_cookie);
    let callback_uri = format!(
        "/api/v1/auth/github/callback?code=abc123&state={}",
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

    // And critically: no github_connection row got written.
    let conn = db::get_github_connection(&pool).await.unwrap();
    assert!(
        conn.is_none(),
        "session_mismatch must not write the github_connection row"
    );
}

#[tokio::test]
async fn callback_oauth_error_redirects_with_error() {
    let mock = MockServer::start().await;
    let (app, _) =
        test_app_with_config(config_with_github(github_config_for_mock(&mock.uri()))).await;
    let cookie = make_test_cookie(&app, "alice").await.unwrap();

    let resp = app
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/v1/auth/github/callback?error=access_denied&error_description=user+denied")
                .header("Cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_callback_redirect(&resp, "error", Some("oauth_denied"));
}

#[tokio::test]
async fn callback_missing_code_redirects_with_error() {
    let mock = MockServer::start().await;
    let (app, _) =
        test_app_with_config(config_with_github(github_config_for_mock(&mock.uri()))).await;
    let cookie = make_test_cookie(&app, "alice").await.unwrap();

    // No `code` param — just `state`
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
    assert_callback_redirect(&resp, "error", Some("missing_code"));
}

#[tokio::test]
async fn callback_success_writes_row_and_emits_event() {
    let mock = MockServer::start().await;

    // Token exchange
    Mock::given(method("POST"))
        .and(path("/login/oauth/access_token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "access_token": "ghs_TESTTOKEN",
            "scope": "repo,read:user",
            "token_type": "bearer"
        })))
        .mount(&mock)
        .await;

    // User profile
    Mock::given(method("GET"))
        .and(path("/user"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "login": "octocat",
            "name": "Mona Lisa Octocat",
            "email": "octocat@github.com"
        })))
        .mount(&mock)
        .await;

    let cfg = config_with_github(github_config_for_mock(&mock.uri()));
    let (app, pool, events_tx) = test_app_with_config_and_events(cfg).await;
    let cookie = make_test_cookie(&app, "alice").await.unwrap();
    let mut events_rx = events_tx.subscribe();

    // Start to get a real state cookie + matching state query param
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
        "/api/v1/auth/github/callback?code=abc123&state={}",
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
    let conn = db::get_github_connection(&pool)
        .await
        .unwrap()
        .expect("connection saved");
    assert_eq!(conn.access_token, "ghs_TESTTOKEN");
    assert_eq!(conn.github_login, "octocat");
    assert_eq!(conn.github_name.as_deref(), Some("Mona Lisa Octocat"));
    assert_eq!(conn.github_email.as_deref(), Some("octocat@github.com"));
    assert!(conn.connected_by_user_id.is_some());

    // SSE event
    let event = events_rx.try_recv().expect("event emitted");
    match event {
        SystemEvent::GithubConnected {
            github_login,
            by_user_id,
        } => {
            assert_eq!(github_login, "octocat");
            assert!(!by_user_id.is_empty());
        }
        other => panic!("unexpected event: {:?}", other),
    }
}

/// A stale session cookie (pointing at a user row that no longer exists, e.g.
/// after a DB wipe mid-debug) must redirect with `code=session_lost` — NOT
/// return raw 401 JSON. The callback is a public route precisely so the auth
/// middleware can't short-circuit this UX.
#[tokio::test]
async fn callback_stale_session_redirects_with_session_lost() {
    let mock = MockServer::start().await;
    let cfg = config_with_github(github_config_for_mock(&mock.uri()));
    let (app, pool, _events) = test_app_with_config_and_events(cfg).await;
    let cookie = make_test_cookie(&app, "alice").await.unwrap();

    // Walk through /start to get a valid state cookie.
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
        "/api/v1/auth/github/callback?code=abc123&state={}",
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

    // Must redirect (not 401 JSON) with session_lost.
    assert_callback_redirect(&resp, "error", Some("session_lost"));
}

/// No session cookie at all — e.g. the browser cleared cookies between /start
/// and the GitHub round-trip, or an attacker is invoking /callback directly.
/// Still redirects to the visualizer with `session_lost`.
#[tokio::test]
async fn callback_without_session_redirects_with_session_lost() {
    let mock = MockServer::start().await;
    let cfg = config_with_github(github_config_for_mock(&mock.uri()));
    let (app, _pool, _events) = test_app_with_config_and_events(cfg).await;
    let cookie = make_test_cookie(&app, "alice").await.unwrap();

    // Get a valid state cookie via /start (session cookie in play).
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

    // Now hit the callback with ONLY the state cookie (no session cookie).
    let callback_uri = format!(
        "/api/v1/auth/github/callback?code=abc123&state={}",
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

// =============================================================================
// Status endpoint
// =============================================================================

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
    assert!(body.get("github_login").is_none());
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
async fn status_connected_never_returns_token() {
    let (app, pool) = test_app_with_config(unconfigured_github_config()).await;
    let cookie = make_test_cookie(&app, "alice").await.unwrap();
    let user = db::get_user_by_name(&pool, "alice").await.unwrap().unwrap();

    db::save_github_connection(
        &pool,
        "ghs_SECRET_TOKEN",
        "repo",
        "octocat",
        Some("Mona Lisa"),
        Some("octocat@github.com"),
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
    assert_eq!(body["github_login"], "octocat");
    assert_eq!(body["github_name"], "Mona Lisa");
    assert_eq!(body["connected_by"]["display_name"], "alice");

    // Token must never leak into the response body
    let serialized = body.to_string();
    assert!(
        !serialized.contains("ghs_SECRET_TOKEN"),
        "response contained the access token: {}",
        serialized
    );
    assert!(body.get("access_token").is_none());
}

// =============================================================================
// Disconnect endpoint
// =============================================================================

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
    let (app, pool, events_tx) =
        test_app_with_config_and_events(unconfigured_github_config()).await;
    let cookie = make_test_cookie(&app, "alice").await.unwrap();
    let user = db::get_user_by_name(&pool, "alice").await.unwrap().unwrap();

    db::save_github_connection(
        &pool,
        "ghs_TOKEN",
        "repo",
        "octocat",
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
        db::get_github_connection(&pool).await.unwrap().is_none(),
        "connection should be deleted"
    );

    let event = events_rx.try_recv().expect("event emitted");
    match event {
        SystemEvent::GithubDisconnected { by_user_id } => {
            assert_eq!(by_user_id, user.id);
        }
        other => panic!("unexpected event: {:?}", other),
    }
}
