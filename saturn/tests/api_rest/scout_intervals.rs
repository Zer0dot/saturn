//! Scout settings: per-canvas turn intervals and scout models.

use crate::common::Api;
use axum::http::StatusCode;
use serde_json::{json, Value};

const SCOUTS: &str = "/api/v1/settings/scouts";

#[tokio::test]
async fn canvas_interval_edits_change_one_scout_on_one_canvas() {
    let (a, _) = Api::authed().await;
    let (b, _) = Api::authed().await;
    let defaults = b.get(SCOUTS).await.ok();
    for (kind, turns) in [("skill", 0), ("tool", 23)] {
        let uri = format!("{SCOUTS}/{kind}");
        a.put(&uri, json!({"turns": turns}))
            .await
            .is(StatusCode::NO_CONTENT);
        let read = a.get(SCOUTS).await.ok();
        assert_eq!(read["skill_turns"], 0);
        if kind == "skill" {
            assert_eq!(read["tool_turns"], defaults["tool_turns"]);
        } else {
            assert_eq!(read["tool_turns"], 23);
        }
    }
    assert_eq!(b.get(SCOUTS).await.ok(), defaults);
    let bad = a.put(&format!("{SCOUTS}/tool"), json!({"turns":-1})).await;
    assert!(bad.status.is_client_error(), "{}", bad.status);
}

#[tokio::test]
async fn canvas_scout_models_have_independent_defaults_and_overrides() {
    let (api, pool) = Api::authed().await;
    let write = |kind: &str, body: Value| {
        let uri = format!("{SCOUTS}/{kind}/model");
        let api = &api;
        async move { api.put(&uri, body).await }
    };
    let mut expected = api.get(SCOUTS).await.ok();
    assert_eq!(expected.get("skill_scout_model"), Some(&json!(null)));
    assert_eq!(expected.get("tool_scout_model"), Some(&json!(null)));
    assert_eq!(expected["approval_scout_model"], "cheap");
    for (kind, model) in [
        ("skill", "powerful"),
        ("tool", "claude-sonnet-4-6"),
        ("approval", "normal"),
    ] {
        let key = format!("{kind}_scout_model");
        write(kind, json!({"model": model}))
            .await
            .is(StatusCode::NO_CONTENT);
        expected[key] = json!(model);
        assert_eq!(api.get(SCOUTS).await.ok(), expected);
    }
    for (kind, body) in [
        ("judge", json!({"model":"cheap"})),
        ("tool", json!({"model":"invalid"})),
        ("approval", json!({"model":"@chat"})),
        ("skill", json!({})),
    ] {
        let status = write(kind, body.clone()).await.status;
        assert!(status.is_client_error(), "{kind} {body}: {status}");
    }
    assert_eq!(api.get(SCOUTS).await.ok(), expected);
    write("tool", json!({"model":null}))
        .await
        .is(StatusCode::NO_CONTENT);
    expected["tool_scout_model"] = json!(null);
    assert_eq!(api.get(SCOUTS).await.ok(), expected);
    let stored = saturn::db::get_setting(&pool, "tool_scout_model").await;
    assert_eq!(stored.unwrap(), None);
    for (model, stored) in [(json!(null), Some("@chat")), (json!("cheap"), None)] {
        let body = json!({"model": model});
        write("approval", body).await.is(StatusCode::NO_CONTENT);
        expected["approval_scout_model"] = model;
        assert_eq!(api.get(SCOUTS).await.ok(), expected);
        let setting = saturn::db::get_setting(&pool, "approval_scout_model").await;
        assert_eq!(setting.unwrap().as_deref(), stored);
    }
}
