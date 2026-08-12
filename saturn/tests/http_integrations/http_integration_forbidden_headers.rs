//! Pins `send_guarded_request`'s forbidden-header skip: even a stored config
//! that already contains a forbidden header must not forward it; benign
//! headers still pass. Own binary — needs the wiremock loopback escape hatch
//! (`SATURN_TEST_ALLOW_LOOPBACK_SSRF`); env mutation can't race parallel tests.

use saturn::tools::ToolResult;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use crate::common::test_app_authed;

#[tokio::test]
async fn runtime_skips_forbidden_headers_from_stored_config() {
    // SAFETY: env mutation; only test in this binary, so no parallel-test race.
    unsafe {
        std::env::set_var("SATURN_TEST_ALLOW_LOOPBACK_SSRF", "1");
    }

    let upstream = MockServer::start().await;
    // Mock gates on X-Custom; forbidden-header check is via received_requests.
    Mock::given(method("GET"))
        .and(path("/hook"))
        .and(header("X-Custom", "yes"))
        .respond_with(ResponseTemplate::new(200).set_body_string("ok"))
        .expect(1)
        .mount(&upstream)
        .await;

    let (_app, pool, _cookie) = test_app_authed().await;
    let key = saturn::credentials::CredentialKey::from_secret(crate::common::TEST_CREDENTIAL_KEY);
    let user_id = saturn::db::get_user_by_name(&pool, "test_user")
        .await
        .unwrap()
        .unwrap()
        .id;

    // Seed the row directly (bypassing the create-time gate) to model pre-gate data.
    let int = saturn::db::create_integration(
        &pool,
        "http",
        "http",
        "legacy-headers",
        &serde_json::json!({
            "url": format!("{}/hook", upstream.uri()),
            "method": "GET",
            "headers": {
                "Authorization": "Bearer sneaky",
                "X-Custom": "yes"
            },
            "body_schema": {},
            "auth_kind": "none",
            "credential_status": "n_a",
            "tool_name": "legacy_hook",
            "tool_description": "legacy config with forbidden header"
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
    match result {
        ToolResult::Success(_) => {}
        ToolResult::Error(e) => panic!("expected success against wiremock, got error: {e}"),
        ToolResult::SuccessWithBinary(..) => panic!("unexpected binary response from wiremock"),
    }

    let requests = upstream.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1, "exactly one outbound request expected");
    assert!(
        !requests[0].headers.contains_key("authorization"),
        "forbidden Authorization header from stored config must be skipped"
    );
}
