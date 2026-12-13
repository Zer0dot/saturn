use crate::common;
use saturn::{db, tools::ToolResult};
use serde_json::json;

const TOOL: &str = "create_remote_mcp_integration";
const URL: &str = "https://provider.example/mcp/{credential:REGION}";

#[tokio::test]
async fn guide_creation_and_replacement_preserve_authorization_state_and_agent_namespace() {
    let pool = common::test_pool().await;
    let owner = common::create_test_agent(&pool, "owner", None).await;
    let other = common::create_test_agent(&pool, "other", None).await;
    let mut args =
        json!({"name":"provider", "url": URL, "oauth_guide":{"client_url":"https://APP.example"}});
    let ToolResult::Success(created) =
        common::exec_tool(&pool, &owner.id, TOOL, args.clone()).await
    else {
        panic!("creation failed")
    };
    let id = created["integration_id"].as_str().unwrap();
    let mut expected = db::get_integration(&pool, id)
        .await
        .unwrap()
        .unwrap()
        .config;
    assert_eq!(
        expected["oauth_guide"],
        json!({"steps":[],"client_url":"https://app.example/","recommended_scopes":[]})
    );
    args["oauth_guide"] =
        json!({"steps":["Register a web app."],"recommended_scopes":["files:read"]});
    assert!(matches!(
        common::exec_tool(&pool, &owner.id, TOOL, args.clone()).await,
        ToolResult::Error(_)
    ));
    db::set_mcp_status(
        &pool,
        id,
        "needs_authorization",
        Some(Some("registration required")),
    )
    .await
    .unwrap();
    expected["status"] = json!("needs_authorization");
    expected["last_error"] = json!("registration required");
    let ToolResult::Success(separate) =
        common::exec_tool(&pool, &other.id, TOOL, args.clone()).await
    else {
        panic!("independent creation failed")
    };
    assert_ne!(separate["integration_id"], id);
    let mut mismatch = args.clone();
    mismatch["url"] = json!("https://provider.example/other");
    assert!(matches!(
        common::exec_tool(&pool, &owner.id, TOOL, mismatch).await,
        ToolResult::Error(_)
    ));
    assert_eq!(
        db::get_integration(&pool, id)
            .await
            .unwrap()
            .unwrap()
            .config,
        expected
    );
    let ToolResult::Success(updated) =
        common::exec_tool(&pool, &owner.id, TOOL, args.clone()).await
    else {
        panic!("update failed")
    };
    assert_eq!(updated["integration_id"], id);
    assert_eq!(updated["status"], "needs_authorization");
    expected["oauth_guide"] = args["oauth_guide"].clone();
    assert_eq!(
        db::get_integration(&pool, id)
            .await
            .unwrap()
            .unwrap()
            .config,
        expected
    );
}

#[tokio::test]
async fn invalid_or_bearer_guides_leave_no_integration() {
    let pool = common::test_pool().await;
    let agent = common::create_test_agent(&pool, "agent", None).await;
    for args in [
        json!({"name":"bad", "url":URL,"oauth_guide":{"client_secret":"private"}}),
        json!({"name":"bad", "url":URL,"auth":"bearer","oauth_guide":{}}),
    ] {
        assert!(matches!(
            common::exec_tool(&pool, &agent.id, TOOL, args).await,
            ToolResult::Error(_)
        ));
    }
    assert!(db::get_integrations_for_agent(&pool, &agent.id)
        .await
        .unwrap()
        .is_empty());
}
