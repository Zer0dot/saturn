//! `POST /custom-providers/{id}/discover` end to end against a fake upstream:
//! the request-time SSRF check, pinned connection, recording, the empty-listing
//! refusal and the wire-protocol gate. Sets the loopback bypass for wiremock.

use crate::common::{body_json, test_app_authed};
use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use tower::ServiceExt;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

async fn post(
    app: &axum::Router,
    cookie: &str,
    uri: &str,
    body: serde_json::Value,
) -> axum::response::Response {
    app.clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(uri)
                .header("content-type", "application/json")
                .header("cookie", cookie)
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap()
}

async fn create(app: &axum::Router, cookie: &str, base_url: &str, protocol: &str) -> String {
    let resp = post(
        app,
        cookie,
        "/api/v1/custom-providers",
        serde_json::json!({
            "display_name": format!("Fake {protocol}"),
            "base_url": base_url,
            "api_key": "sk-upstream",
            "wire_protocol": protocol,
        }),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::CREATED);
    body_json(resp).await["id"].as_str().unwrap().to_string()
}

#[tokio::test]
async fn discover_lists_records_refuses_empty_and_gates_on_wire_protocol() {
    // SAFETY: env mutation; this binary's tests all run with the bypass set.
    unsafe {
        std::env::set_var("SATURN_TEST_ALLOW_LOOPBACK_SSRF", "1");
    }
    let upstream = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .and(header("authorization", "Bearer sk-upstream"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(
                serde_json::json!({"data": [{"id": "m2"}, {"id": "m1"}, {"id": "m2"}]}),
            ),
        )
        .up_to_n_times(1)
        .mount(&upstream)
        .await;
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"data": []})))
        .mount(&upstream)
        .await;
    let (app, _pool, cookie) = test_app_authed().await;
    let base = format!("{}/v1/", upstream.uri());
    let id = create(&app, &cookie, &base, "openai").await;
    let discover = format!("/api/v1/custom-providers/{id}/discover");

    let resp = post(&app, &cookie, &discover, serde_json::json!({})).await;
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp).await;
    assert_eq!(body["changed"], true);
    assert_eq!(body["discovery"]["models"], serde_json::json!(["m2", "m1"]));

    let resp = post(&app, &cookie, &discover, serde_json::json!({})).await;
    assert_eq!(
        resp.status(),
        StatusCode::BAD_GATEWAY,
        "an empty listing is never a success"
    );
    let list = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/custom-providers")
                .header("cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let providers = body_json(list).await;
    let mine = providers["providers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == id.as_str())
        .unwrap()
        .clone();
    assert_eq!(mine["discovery"]["models"], serde_json::json!(["m2", "m1"]));

    let native = create(&app, &cookie, &base, "anthropic").await;
    let hits = upstream.received_requests().await.unwrap().len();
    let resp = post(
        &app,
        &cookie,
        &format!("/api/v1/custom-providers/{native}/discover"),
        serde_json::json!({}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    assert_eq!(body_json(resp).await["code"], "discovery_unsupported");
    assert_eq!(upstream.received_requests().await.unwrap().len(), hits);
}
