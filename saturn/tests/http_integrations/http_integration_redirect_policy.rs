//! Pins the runtime client's `Policy::none()`: a wiremock URL that 302s to a
//! second wiremock must not be followed — otherwise a public URL redirecting
//! to `http://127.0.0.1/` would silently bypass the SSRF gate. Own binary
//! (own process) because it sets `SATURN_TEST_ALLOW_LOOPBACK_SSRF`, which
//! must not contaminate the rejection tests in `tests/http_integration_ssrf.rs`.

use crate::common::*;
use saturn::tools::ToolResult;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

#[tokio::test]
async fn runtime_does_not_follow_redirects() {
    // SAFETY: env mutation; only test in this binary, so no parallel-test race.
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
    // Must never receive a request — would mean the 302 was followed.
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

    let result = saturn::tools::http_integration::exec(
        &int,
        &serde_json::json!({}),
        &pool,
        "test-agent",
        &key,
    )
    .await;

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
