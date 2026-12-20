use crate::common::{
    body_json, create_test_agent, exec_tool, http_create_body, json_req, make_test_cookie, req,
    test_app_authed,
};
use axum::http::{Method, StatusCode};
use saturn::{db, tools::ToolResult};
use serde_json::json;
use sha2::{Digest, Sha256};
use tower::ServiceExt;

async fn shows_pair_action(app: &axum::Router, cookie: &str, watcher: &str) -> bool {
    let inventory = body_json(
        app.clone()
            .oneshot(req(Method::GET, "/api/v1/integrations", cookie))
            .await
            .unwrap(),
    )
    .await;
    let row = inventory
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == watcher)
        .unwrap();
    row["diagnostics"]
        .as_array()
        .unwrap()
        .contains(&json!(["slack_pairable", "true"]))
}

#[tokio::test]
async fn only_owner_of_both_tokens_can_rotate_code_until_paired() {
    let (app, pool, owner) = test_app_authed().await;
    let agent = create_test_agent(&pool, "slack-agent", None).await.id;
    let ToolResult::Success(install) = exec_tool(
        &pool,
        &agent,
        "install_common_integration",
        json!({"slug":"slack"}),
    )
    .await
    else {
        panic!("Slack install failed")
    };
    let watcher = install["watcher_integration_id"].as_str().unwrap();
    let path = format!("/api/v1/agents/{agent}/integrations/{watcher}");
    let pair = format!("{path}/slack-pair");
    let post = |cookie: &str| app.clone().oneshot(req(Method::POST, &pair, cookie));
    let prompts = install["pending_credential_callback_ids"]
        .as_array()
        .unwrap();
    assert_eq!(prompts.len(), 2);
    for id in prompts.iter().rev() {
        assert_eq!(post(&owner).await.unwrap().status(), StatusCode::CONFLICT);
        let response = app
            .clone()
            .oneshot(json_req(
                Method::POST,
                &format!("/api/v1/agents/{agent}/inbox"),
                &owner,
                &json!({"callback_id":id,"payload":"synthetic-token"}),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CREATED);
    }
    assert!(shows_pair_action(&app, &owner, watcher).await);
    let other = make_test_cookie(&app, "other").await.unwrap();
    assert_eq!(post("").await.unwrap().status(), StatusCode::UNAUTHORIZED);
    assert_eq!(post(&other).await.unwrap().status(), StatusCode::FORBIDDEN);
    let mut previous = String::new();
    for _ in 0..2 {
        let response = post(&owner).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["cache-control"], "no-store");
        let body = body_json(response).await;
        let code = body["code"].as_str().unwrap();
        assert_ne!(code, previous);
        let suffix = code.strip_prefix("saturn-").unwrap();
        assert_eq!(suffix.len(), 32);
        assert_eq!(hex::encode(hex::decode(suffix).unwrap()), suffix);
        let config = db::get_integration(&pool, watcher)
            .await
            .unwrap()
            .unwrap()
            .config;
        let stored = &config["slack_pair"];
        assert!(!config.to_string().contains(code));
        assert_eq!(
            stored["digest"],
            hex::encode(Sha256::digest(code.as_bytes()))
        );
        assert_eq!(stored["expires"], body["expires"]);
        assert_eq!(
            stored["expires"].as_i64().unwrap() - stored["issued"].as_i64().unwrap(),
            600
        );
        previous = code.into();
    }
    let detail = body_json(
        app.clone()
            .oneshot(req(Method::GET, &path, &owner))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(detail["config"]["common_install"], json!({"slug":"slack"}));
    assert!(detail["config"].get("slack_pair").is_none());
    let original = db::get_integration(&pool, watcher)
        .await
        .unwrap()
        .unwrap()
        .config;
    let renamed = app
        .clone()
        .oneshot(json_req(
            Method::PUT,
            &path,
            &owner,
            &json!({"name":"renamed"}),
        ))
        .await
        .unwrap();
    assert_eq!(renamed.status(), StatusCode::OK);
    assert_eq!(
        db::get_integration(&pool, watcher)
            .await
            .unwrap()
            .unwrap()
            .config,
        original
    );
    for (pointer, value, expected) in [
        (
            "/credential_refs/0/source_credential_id",
            json!("stale"),
            StatusCode::FORBIDDEN,
        ),
        ("/enabled", json!(false), StatusCode::CONFLICT),
        (
            "/common_install/revision",
            json!(null),
            StatusCode::CONFLICT,
        ),
        (
            "/slack_routes",
            json!({"owner":"U42","team":"T42"}),
            StatusCode::CONFLICT,
        ),
    ] {
        let mut config = original.clone();
        if pointer == "/slack_routes" {
            config["slack_routes"] = value;
            config.as_object_mut().unwrap().remove("slack_pair");
        } else {
            *config.pointer_mut(pointer).unwrap() = value;
        }
        db::update_integration(&pool, watcher, None, Some(&config.to_string()), None)
            .await
            .unwrap();
        assert_eq!(post(&owner).await.unwrap().status(), expected);
        assert_eq!(
            db::get_integration(&pool, watcher)
                .await
                .unwrap()
                .unwrap()
                .config,
            config
        );
    }
    assert!(!shows_pair_action(&app, &owner, watcher).await);
}

#[tokio::test]
async fn rest_creation_rejects_forged_catalog_state() {
    let (app, pool, owner) = test_app_authed().await;
    let agent = create_test_agent(&pool, "slack-agent", None).await.id;
    let mut body = http_create_body("spoof", "https://example.com");
    body["common_install"] = json!({"slug":"slack"});
    let response = app
        .oneshot(json_req(
            Method::POST,
            &format!("/api/v1/agents/{agent}/integrations"),
            &owner,
            &body,
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
}
