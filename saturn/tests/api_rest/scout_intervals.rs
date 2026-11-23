use crate::common::{body_json, get_req, json_req, test_app_authed};
use axum::http::{Method, StatusCode};
use serde_json::json;
use tower::ServiceExt;

#[tokio::test]
async fn canvas_interval_edits_change_one_scout_on_one_canvas() {
    let (a, _, ca) = test_app_authed().await;
    let (b, _, cb) = test_app_authed().await;
    let path = "/api/v1/settings/scouts";
    let defaults = body_json(b.clone().oneshot(get_req(path, &cb)).await.unwrap()).await;
    for (kind, turns) in [("skill", 0), ("tool", 23)] {
        let write = json_req(
            Method::PUT,
            &format!("{path}/{kind}"),
            &ca,
            &json!({"turns": turns}),
        );
        assert_eq!(
            a.clone().oneshot(write).await.unwrap().status(),
            StatusCode::NO_CONTENT
        );
        let read = body_json(a.clone().oneshot(get_req(path, &ca)).await.unwrap()).await;
        assert_eq!(read["skill_turns"], 0);
        if kind == "skill" {
            assert_eq!(read["tool_turns"], defaults["tool_turns"]);
        } else {
            assert_eq!(read["tool_turns"], 23);
        }
    }
    assert_eq!(
        body_json(b.oneshot(get_req(path, &cb)).await.unwrap()).await,
        defaults
    );
    let bad = json_req(
        Method::PUT,
        &format!("{path}/tool"),
        &ca,
        &json!({"turns":-1}),
    );
    assert!(a.oneshot(bad).await.unwrap().status().is_client_error());
}
