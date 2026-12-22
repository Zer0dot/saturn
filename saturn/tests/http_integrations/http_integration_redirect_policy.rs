//! The runtime client's `Policy::none()`: a 302 must not be followed, or a
//! public URL redirecting to `http://127.0.0.1/` would bypass the SSRF gate.

use saturn::tools::ToolResult;
use serde_json::json;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::support::{allow_loopback, exec_http, http_row, user};
use crate::common::test_pool;

#[tokio::test]
async fn runtime_does_not_follow_redirects() {
    allow_loopback();
    let upstream = MockServer::start().await;
    let redirect_target = MockServer::start().await;
    let redirect_url = format!("{}/secret", redirect_target.uri());
    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(ResponseTemplate::new(302).insert_header("location", redirect_url.as_str()))
        .mount(&upstream)
        .await;
    Mock::given(method("GET"))
        .and(path("/secret"))
        .respond_with(ResponseTemplate::new(200).set_body_string("FOLLOWED-REDIRECT"))
        .mount(&redirect_target)
        .await;
    let pool = test_pool().await;
    let user_id = user(&pool, "test_user").await;
    let config = json!({
        "url": format!("{}/", upstream.uri()),
        "method": "GET",
        "credential_status": "none",
    });
    let int = http_row(&pool, ("user", &user_id), "redirect_test", config).await;

    let body_seen = match exec_http(&pool, &int, json!({})).await {
        ToolResult::Success(v) | ToolResult::SuccessWithBinary(v, _) => v.to_string(),
        ToolResult::Error(e) => e,
    };
    assert!(
        !body_seen.contains("FOLLOWED-REDIRECT"),
        "redirect was followed — body of the redirect target leaked to agent: {body_seen}"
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
