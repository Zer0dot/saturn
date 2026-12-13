use crate::common::*;
use axum::http::{Method, StatusCode};
use saturn::{db, tools::ToolResult};
use serde_json::{json, Value};
use tower::ServiceExt;

#[tokio::test]
async fn resource_reads_require_the_current_user_and_a_current_nonremoved_declaration() {
    let (app, pool, cookie) = test_app_authed().await;
    let agent = create_test_agent(&pool, "Owner", None).await.id;
    let user = db::get_user_by_name(&pool, "test_user")
        .await
        .unwrap()
        .unwrap()
        .id;
    let ToolResult::Success(scene) = exec_tool(
        &pool,
        &agent,
        "publish_scene",
        json!({"title":"Map","source":"draw()","resources":["osm"]}),
    )
    .await
    else {
        panic!()
    };
    let id = scene["scene_id"].as_str().unwrap();
    let uri = format!("/api/v1/agents/{agent}/scenes/{id}/resources");
    let body = json!({"user_id":user,"revision":1,"index":0});
    let send = |cookie: &str, body: &Value| {
        app.clone()
            .oneshot(json_req(Method::POST, &uri, cookie, body))
    };
    assert_eq!(
        send("", &body).await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
    let identity = cookie.split_once("; ").unwrap().0;
    assert_eq!(
        send(identity, &body).await.unwrap().status(),
        StatusCode::FORBIDDEN
    );
    let mut foreign = json_req(Method::POST, &uri, &cookie, &body);
    foreign
        .headers_mut()
        .insert("origin", "http://app-bad.localhost".parse().unwrap());
    assert_eq!(
        app.clone().oneshot(foreign).await.unwrap().status(),
        StatusCode::FORBIDDEN
    );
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
        assert_eq!(
            send(&cookie, &invalid).await.unwrap().status(),
            status,
            "{key}"
        );
    }
    assert_eq!(
        send(&cookie, &body).await.unwrap().status(),
        StatusCode::BAD_REQUEST
    );
    for (revision, status, expected) in [
        (2, "minimized", StatusCode::BAD_REQUEST),
        (3, "removed", StatusCode::CONFLICT),
    ] {
        assert!(matches!(
            exec_tool(
                &pool,
                &agent,
                "publish_scene",
                json!({"scene_id":id,"status":status})
            )
            .await,
            ToolResult::Success(_)
        ));
        let mut current = body.clone();
        current["revision"] = json!(revision);
        assert_eq!(send(&cookie, &current).await.unwrap().status(), expected);
        assert_eq!(
            send(&cookie, &body).await.unwrap().status(),
            StatusCode::CONFLICT
        );
    }
}
