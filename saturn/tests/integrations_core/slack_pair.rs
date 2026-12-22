use super::support::config_of;
use crate::common::{
    create_test_agent, exec_tool, http_create_body, test_app, Api, Reply, ToolResultExt,
};
use axum::http::{Method, StatusCode};
use saturn::db;
use serde_json::json;
use sha2::{Digest, Sha256};

async fn shows_pair_action(api: &Api, watcher: &str) -> bool {
    let inventory = api.get("/api/v1/integrations").await.body;
    let row = inventory
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == watcher)
        .unwrap()
        .clone();
    row["diagnostics"]
        .as_array()
        .unwrap()
        .contains(&json!(["slack_pairable", "true"]))
}

async fn pair(api: &Api, uri: &str) -> Reply {
    api.call(Method::POST, uri, None).await
}

#[tokio::test]
async fn only_owner_of_both_tokens_can_rotate_code_until_paired() {
    let (app, pool) = test_app().await;
    let owner = Api::login(&app, "test_user").await;
    let agent = create_test_agent(&pool, "slack-agent", None).await.id;
    let install = exec_tool(
        &pool,
        &agent,
        "install_common_integration",
        json!({"slug":"slack"}),
    )
    .await
    .ok();
    let watcher = install["watcher_integration_id"].as_str().unwrap();
    let path = format!("/api/v1/agents/{agent}/integrations/{watcher}");
    let pair_uri = format!("{path}/slack-pair");
    let prompts = install["pending_credential_callback_ids"]
        .as_array()
        .unwrap();
    assert_eq!(prompts.len(), 2);
    for id in prompts.iter().rev() {
        pair(&owner, &pair_uri).await.is(StatusCode::CONFLICT);
        let answer = json!({"callback_id":id,"payload":"synthetic-token"});
        let inbox = format!("/api/v1/agents/{agent}/inbox");
        owner.post(&inbox, answer).await.is(StatusCode::CREATED);
    }
    assert!(shows_pair_action(&owner, watcher).await);
    let other = Api::login(&app, "other").await;
    pair(&Api::anon(&app), &pair_uri)
        .await
        .is(StatusCode::UNAUTHORIZED);
    pair(&other, &pair_uri).await.is(StatusCode::FORBIDDEN);
    let mut previous = String::new();
    for _ in 0..2 {
        let response = pair(&owner, &pair_uri).await;
        assert_eq!(response.header("cache-control"), "no-store");
        let body = response.ok();
        let code = body["code"].as_str().unwrap();
        assert_ne!(code, previous);
        let suffix = code.strip_prefix("saturn-").unwrap();
        assert_eq!(suffix.len(), 32);
        assert_eq!(hex::encode(hex::decode(suffix).unwrap()), suffix);
        let config = config_of(&pool, watcher).await;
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
    let detail = owner.get(&path).await.body;
    assert_eq!(detail["config"]["common_install"], json!({"slug":"slack"}));
    assert!(detail["config"].get("slack_pair").is_none());
    let original = config_of(&pool, watcher).await;
    owner.put(&path, json!({"name":"renamed"})).await.ok();
    assert_eq!(config_of(&pool, watcher).await, original);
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
        assert_eq!(pair(&owner, &pair_uri).await.status, expected, "{pointer}");
        assert_eq!(config_of(&pool, watcher).await, config, "{pointer}");
    }
    assert!(!shows_pair_action(&owner, watcher).await);
}

#[tokio::test]
async fn rest_creation_rejects_forged_catalog_state() {
    let (api, pool) = Api::authed().await;
    let agent = create_test_agent(&pool, "slack-agent", None).await.id;
    let mut body = http_create_body("spoof", "https://example.com");
    body["common_install"] = json!({"slug":"slack"});
    let uri = format!("/api/v1/agents/{agent}/integrations");
    let reply = api.post(&uri, body).await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
}
