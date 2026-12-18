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

#[tokio::test]
async fn canvas_scout_models_have_independent_defaults_and_overrides() {
    let (app, pool, cookie) = test_app_authed().await;
    let path = "/api/v1/settings/scouts";
    let read = || app.clone().oneshot(get_req(path, &cookie));
    let write = |kind: &str, body: serde_json::Value| {
        app.clone().oneshot(json_req(
            Method::PUT,
            &format!("{path}/{kind}/model"),
            &cookie,
            &body,
        ))
    };
    let mut expected = body_json(read().await.unwrap()).await;
    assert_eq!(expected.get("skill_scout_model"), Some(&json!(null)));
    assert_eq!(expected.get("tool_scout_model"), Some(&json!(null)));
    assert_eq!(expected["approval_scout_model"], "cheap");
    for (kind, model) in [
        ("skill", "powerful"),
        ("tool", "claude-sonnet-4-6"),
        ("approval", "normal"),
    ] {
        let key = format!("{kind}_scout_model");
        let response = write(kind, json!({"model": model})).await.unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        expected[key] = json!(model);
        assert_eq!(body_json(read().await.unwrap()).await, expected);
    }
    for (kind, body) in [
        ("judge", json!({"model":"cheap"})),
        ("tool", json!({"model":"invalid"})),
        ("approval", json!({"model":"@chat"})),
        ("skill", json!({})),
    ] {
        assert!(write(kind, body).await.unwrap().status().is_client_error());
    }
    assert_eq!(body_json(read().await.unwrap()).await, expected);
    assert_eq!(
        write("tool", json!({"model":null})).await.unwrap().status(),
        StatusCode::NO_CONTENT
    );
    expected["tool_scout_model"] = json!(null);
    assert_eq!(body_json(read().await.unwrap()).await, expected);
    assert_eq!(
        saturn::db::get_setting(&pool, "tool_scout_model")
            .await
            .unwrap(),
        None
    );
    for (model, stored) in [(json!(null), Some("@chat")), (json!("cheap"), None)] {
        let response = write("approval", json!({"model": model})).await.unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        expected["approval_scout_model"] = model;
        assert_eq!(body_json(read().await.unwrap()).await, expected);
        assert_eq!(
            saturn::db::get_setting(&pool, "approval_scout_model")
                .await
                .unwrap()
                .as_deref(),
            stored
        );
    }
}
