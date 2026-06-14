//! Load-bearing test for the runtime forbidden-header skip in
//! `send_guarded_request`: a stored integration config carrying a forbidden
//! header (a row written before the create/update gate existed) must NOT have
//! that header forwarded on the outbound request, while benign headers still
//! go through. Lives in its own test binary because it needs the wiremock
//! loopback escape hatch (`SATURN_TEST_ALLOW_LOOPBACK_SSRF`), and env
//! mutation must not race parallel tests.

use saturn::tools::ToolResult;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use crate::common::test_app_authed;

#[tokio::test]
async fn runtime_skips_forbidden_headers_from_stored_config() {
    // SAFETY: env mutation in a test. This is the only test in this binary,
    // so there's no parallel-test env race.
    unsafe {
        std::env::set_var("SATURN_TEST_ALLOW_LOOPBACK_SSRF", "1");
    }

    let upstream = MockServer::start().await;
    // Match on the benign header so the mock only fires when X-Custom made it
    // through; the forbidden-header assertion happens on received_requests.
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

    // Seed the row directly — bypassing the create-time gate — to model a
    // config stored before the gate existed.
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

    let result =
        saturn::tools::http_integration::exec(&int, &serde_json::json!({}), &pool, &key).await;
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
