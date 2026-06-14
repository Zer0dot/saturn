//! Load-bearing test for the runtime client's `Policy::none()`: a wiremock-
//! served URL that 302s to a second wiremock must NOT cause Saturn to follow
//! the redirect. Without this, a public URL that 302s to `http://127.0.0.1/`
//! silently bypasses the SSRF gate.
//!
//! This test is in its own file (= its own cargo-test binary = its own process)
//! because it sets `SATURN_TEST_ALLOW_LOOPBACK_SSRF`. Parallel tests inside the
//! same binary share env state; isolating to a separate binary keeps the
//! bypass env var from contaminating the rejection tests in
//! `tests/http_integration_ssrf.rs`.

use crate::common::*;
use saturn::tools::ToolResult;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

#[tokio::test]
async fn runtime_does_not_follow_redirects() {
    // SAFETY: env mutation in a test. This is the only test in this binary,
    // so there's no parallel-test env race.
    unsafe {
        std::env::set_var("SATURN_TEST_ALLOW_LOOPBACK_SSRF", "1");
    }

    let upstream = MockServer::start().await;
    let redirect_target = MockServer::start().await;

    let redirect_url = format!("{}/secret", redirect_target.uri());
    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(ResponseTemplate::new(302).insert_header("location", redirect_url.as_str()))
        .mount(&upstream)
        .await;
    // The redirect target must NEVER receive a request — if it does, the
    // runtime client followed the 302 and that's the bypass we're guarding
    // against.
    Mock::given(method("GET"))
        .and(path("/secret"))
        .respond_with(ResponseTemplate::new(200).set_body_string("FOLLOWED-REDIRECT"))
        .mount(&redirect_target)
        .await;

    let (_app, pool, _cookie) = test_app_authed().await;
    let key = saturn::credentials::CredentialKey::from_secret(crate::common::TEST_CREDENTIAL_KEY);

    let user_id = saturn::db::get_user_by_name(&pool, "test_user")
        .await
        .unwrap()
        .unwrap()
        .id;
    let int = saturn::db::create_integration(
        &pool,
        "http",
        "http",
        "redirect-test",
        &serde_json::json!({
            "url": format!("{}/", upstream.uri()),
            "method": "GET",
            "headers": {},
            "body_schema": {},
            "auth_kind": "none",
            "credential_status": "none",
            "tool_name": "redirect_test",
            "tool_description": "Redirect policy test"
        })
        .to_string(),
        true,
        "self_only",
        "user",
        &user_id,
    )
    .await
    .unwrap();
    let int = saturn::db::get_integration(&pool, &int.id)
        .await
        .unwrap()
        .unwrap();

    let result =
        saturn::tools::http_integration::exec(&int, &serde_json::json!({}), &pool, &key).await;

    let body_seen = match &result {
        ToolResult::Success(v) => v.to_string(),
        ToolResult::SuccessWithBinary(v, _) => v.to_string(),
        ToolResult::Error(e) => e.clone(),
    };
    assert!(
        !body_seen.contains("FOLLOWED-REDIRECT"),
        "redirect was followed — body of the redirect target leaked to agent: {}",
        body_seen
    );

    let target_requests = redirect_target
        .received_requests()
        .await
        .unwrap_or_default();
    assert!(
        target_requests.is_empty(),
        "redirect target received {} request(s) — Policy::none() not in effect",
        target_requests.len()
    );
}
