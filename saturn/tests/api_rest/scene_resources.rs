use super::support::user_id;
use crate::common::*;
use axum::http::{Method, StatusCode};
use serde_json::{json, Value};

#[tokio::test]
async fn resource_reads_require_the_current_user_and_a_current_nonremoved_declaration() {
    let (api, pool) = Api::authed().await;
    let agent = create_test_agent(&pool, "Owner", None).await.id;
    let user = user_id(&pool, "test_user").await;
    let publish = |args| exec_tool(&pool, &agent, "publish_scene", args);
    let scene = publish(json!({"title":"Map","source":"draw()","resources":["osm"]}))
        .await
        .ok();
    let id = scene["scene_id"].as_str().unwrap();
    let uri = format!("/api/v1/agents/{agent}/scenes/{id}/resources");
    let body = json!({"user_id":user,"revision":1,"index":0});
    let send = |cookie: &str, body: &Value| {
        let (as_cookie, body) = (Api::new(&api.app, cookie), body.clone());
        let uri = &uri;
        async move { as_cookie.post(uri, body).await }
    };
    let reply = send("", &body).await;
    reply.is(StatusCode::UNAUTHORIZED);
    let identity = api.cookie.split_once("; ").unwrap().0;
    send(identity, &body).await.is(StatusCode::FORBIDDEN);
    let mut foreign = json_req(Method::POST, &uri, &api.cookie, &body);
    foreign
        .headers_mut()
        .insert("origin", "http://app-bad.localhost".parse().unwrap());
    api.send(foreign).await.is(StatusCode::FORBIDDEN);
    for (key, value, status) in [
        ("user_id", json!("other"), StatusCode::FORBIDDEN),
        ("revision", json!(2), StatusCode::CONFLICT),
        ("index", json!(1), StatusCode::BAD_REQUEST),
        ("z", json!(1.5), StatusCode::UNPROCESSABLE_ENTITY),
        (
            "url",
            json!("https://example.org/"),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
    ] {
        let mut invalid = body.clone();
        invalid[key] = value;
        assert_eq!(send(&api.cookie, &invalid).await.status, status, "{key}");
    }
    send(&api.cookie, &body).await.is(StatusCode::BAD_REQUEST);
    for (revision, status, expected) in [
        (2, "minimized", StatusCode::BAD_REQUEST),
        (3, "removed", StatusCode::CONFLICT),
    ] {
        publish(json!({"scene_id":id,"status":status})).await.ok();
        let mut current = body.clone();
        current["revision"] = json!(revision);
        let reply = send(&api.cookie, &current).await;
        assert_eq!(reply.status, expected, "{status}");
        send(&api.cookie, &body).await.is(StatusCode::CONFLICT);
    }
}
