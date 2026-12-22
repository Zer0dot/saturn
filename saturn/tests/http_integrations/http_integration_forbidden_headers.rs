//! `send_guarded_request` skips forbidden headers even from a stored config
//! that predates the create-time gate; benign headers still pass.

use serde_json::json;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::support::{allow_loopback, exec_http, http_row, user};
use crate::common::{test_pool, ToolResultExt};

#[tokio::test]
async fn runtime_skips_forbidden_headers_from_stored_config() {
    allow_loopback();
    let upstream = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/hook"))
        .and(header("X-Custom", "yes"))
        .respond_with(ResponseTemplate::new(200).set_body_string("ok"))
        .expect(1)
        .mount(&upstream)
        .await;
    let pool = test_pool().await;
    let user_id = user(&pool, "test_user").await;
    let config = json!({
        "url": format!("{}/hook", upstream.uri()),
        "method": "GET",
        "headers": { "Authorization": "Bearer sneaky", "X-Custom": "yes" },
        "tool_description": "legacy config with forbidden header",
    });
    let int = http_row(&pool, ("user", &user_id), "legacy_hook", config).await;

    exec_http(&pool, &int, json!({})).await.ok();

    let requests = upstream.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1, "exactly one outbound request expected");
    assert!(
        !requests[0].headers.contains_key("authorization"),
        "forbidden Authorization header from stored config must be skipped"
    );
}
