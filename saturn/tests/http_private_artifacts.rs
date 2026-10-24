#[path = "common/mod.rs"]
mod common;

use saturn::config::Config;
use saturn::credentials::CredentialKey;
use saturn::db::{self, Integration};
use saturn::mcp::{McpSpawnConfig, McpSupervisor};
use saturn::tools::{execute_tool, ToolContext, ToolResult};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::Path;
use tokio::sync::broadcast;
use wiremock::matchers::{header, method};
use wiremock::{Mock, MockServer, ResponseTemplate};

async fn run(
    pool: &sqlx::SqlitePool,
    agent_id: &str,
    root: &Path,
    integrations: &[Integration],
    name: &str,
    args: Value,
    parent: Option<&str>,
) -> ToolResult {
    let (events, _) = broadcast::channel(32);
    let mut config = Config::default();
    config.workspace.enabled = true;
    config.workspace.root = root.to_string_lossy().into_owned();
    let workspace = root.join("agents").join(agent_id);
    std::fs::create_dir_all(&workspace).unwrap();
    let uploads = root.join("uploads");
    std::fs::create_dir_all(&uploads).unwrap();
    let tiers = config.resolve_tiers().unwrap();
    let sandbox = saturn::tools::sandbox::SandboxPolicy {
        enabled: true,
        allowed_roots: vec![workspace.canonicalize().unwrap(), uploads.clone()],
    };
    let protected = saturn::tools::protected::ProtectedPaths::default();
    let credential_key = CredentialKey::from_secret(common::TEST_CREDENTIAL_KEY);
    let mcp = McpSupervisor::new(pool.clone(), McpSpawnConfig::default());
    let watchers = saturn::watcher::WatcherRuntime::new();
    let interrupts = saturn::InterruptMap::default();
    let parked = saturn::skills::sync_wait::new_parked();
    let namespaces = HashMap::new();
    let ctx = ToolContext {
        pool,
        agent_id,
        config: &config.tools,
        workspace: &config.workspace,
        limits: &config.limits,
        skills: &config.skills,
        mcp_config: &config.mcp,
        api: &config.api,
        events: &events,
        sandbox: &sandbox,
        protected_paths: &protected,
        uploads_dir: uploads.to_str().unwrap(),
        injected_integrations: integrations,
        resolved_tiers: &tiers,
        workspace_dir: Some(&workspace),
        shared_dir: None,
        github: None,
        github_config: &config.github,
        credential_key: &credential_key,
        mcp: &mcp,
        demos: Default::default(),
        mcp_namespace_map: &namespaces,
        ephemeral_parent_id: parent,
        is_skill_scout: false,
        interrupt_map: &interrupts,
        sync_parked: &parked,
        watcher_runtime: &watchers,
    };
    execute_tool(&ctx, name, &args).await
}

fn value(result: ToolResult) -> Value {
    match result {
        ToolResult::Success(value) => value,
        ToolResult::Error(error) => json!({"error":error}),
        ToolResult::SuccessWithBinary(_, _) => panic!("no binary context delivery"),
    }
}

async fn fixture(url: &str) -> (sqlx::SqlitePool, db::Agent, Integration, tempfile::TempDir) {
    // This test binary contains only loopback-backed synthetic HTTP fixtures.
    unsafe {
        std::env::set_var("SATURN_TEST_ALLOW_LOOPBACK_SSRF", "1");
    }
    let pool = common::test_pool().await;
    let agent = common::create_test_agent(&pool, "owner", None).await;
    let integration = db::create_integration(
        &pool,
        "http",
        "http",
        "synthetic-private",
        &json!({
            "url":url,"method":"GET","body_schema":{},"auth_kind":"none",
            "tool_name":"synthetic_capture","tool_description":"synthetic transport",
            "response_mode":"private_artifact","max_response_bytes":2097152,
            "artifact_owner_id":agent.id
        })
        .to_string(),
        true,
        "self_only",
        "agent",
        &agent.id,
    )
    .await
    .unwrap();
    db::create_agent_integration(&pool, &agent.id, &integration.id)
        .await
        .unwrap();
    (pool, agent, integration, tempfile::tempdir().unwrap())
}

#[tokio::test]
async fn full_dispatch_preserves_large_exact_bytes_with_synthetic_protected_auth() {
    let server = MockServer::start().await;
    let bytes = format!("{{\"duplicate\":1,\"duplicate\":2,\"padding\":\"{}\",\"tail\":\"SYNTHETIC_PRIVATE_TAIL\"}}", "x".repeat(16384));
    Mock::given(method("GET"))
        .and(header("authorization", "Bearer synthetic-read-fixture"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(bytes.as_bytes()))
        .mount(&server)
        .await;
    let (pool, owner, mut integration, root) = fixture(&server.uri()).await;
    let user = db::create_user(&pool, "fixture-user").await.unwrap();
    let key = CredentialKey::from_secret(common::TEST_CREDENTIAL_KEY);
    let encrypted = saturn::credentials::encrypt(&key, "synthetic-read-fixture");
    let credential = db::create_credential(&pool, &user.id, "fixture", encrypted)
        .await
        .unwrap();
    integration.credential_id = Some(credential.id);
    integration.config["auth_kind"] = json!("bearer");
    db::update_integration(
        &pool,
        &integration.id,
        None,
        Some(&integration.config.to_string()),
        None,
    )
    .await
    .unwrap();
    sqlx::query("UPDATE integrations SET credential_id = ? WHERE id = ?")
        .bind(&integration.credential_id)
        .bind(&integration.id)
        .execute(&pool)
        .await
        .unwrap();
    let receipt = value(
        run(
            &pool,
            &owner.id,
            root.path(),
            &[integration],
            "synthetic_capture",
            json!({}),
            None,
        )
        .await,
    );
    assert_eq!(receipt["transport_complete"], true);
    assert_eq!(receipt["status"], 200);
    assert_eq!(receipt["byte_count"], bytes.len());
    assert!(!receipt.to_string().contains("SYNTHETIC_PRIVATE_TAIL"));
    assert!(!receipt.to_string().contains("synthetic-read-fixture"));
    let path = root
        .path()
        .join("agents")
        .join(&owner.id)
        .join(receipt["relative_path"].as_str().unwrap());
    assert_eq!(std::fs::read(path).unwrap(), bytes.as_bytes());
    assert_eq!(
        std::fs::read_dir(root.path().join("uploads"))
            .unwrap()
            .count(),
        0
    );
}

#[tokio::test]
async fn attached_agent_and_fork_cannot_request_or_downgrade_private_mode() {
    let server = MockServer::start().await;
    let (pool, owner, integration, root) = fixture(&server.uri()).await;
    let other = common::create_test_agent(&pool, "other", None).await;
    db::create_agent_integration(&pool, &other.id, &integration.id)
        .await
        .unwrap();
    let integrations = [integration.clone()];
    let denied = value(
        run(
            &pool,
            &other.id,
            root.path(),
            &integrations,
            "synthetic_capture",
            json!({}),
            None,
        )
        .await,
    );
    assert_eq!(denied["error"], "private_artifact_owner_required");
    let fork = value(
        run(
            &pool,
            &owner.id,
            root.path(),
            &integrations,
            "synthetic_capture",
            json!({}),
            Some(&owner.id),
        )
        .await,
    );
    assert_eq!(
        fork["error"],
        "private_artifact_persistent_workspace_required"
    );
    let downgraded = value(
        run(
            &pool,
            &other.id,
            root.path(),
            &[],
            "update_http_integration",
            json!({"integration_id":integration.id,"response_mode":"inline"}),
            None,
        )
        .await,
    );
    assert_eq!(downgraded["error"], "private_artifact_owner_required");
    assert_eq!(server.received_requests().await.unwrap().len(), 0);
}

#[tokio::test]
async fn oversized_response_has_no_artifact_or_body_preview() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(
            ResponseTemplate::new(200).set_body_string("SYNTHETIC_OVERSIZE_BODY".repeat(100)),
        )
        .mount(&server)
        .await;
    let (pool, owner, mut integration, root) = fixture(&server.uri()).await;
    integration.config["max_response_bytes"] = json!(32);
    db::update_integration(
        &pool,
        &integration.id,
        None,
        Some(&integration.config.to_string()),
        None,
    )
    .await
    .unwrap();
    let receipt = value(
        run(
            &pool,
            &owner.id,
            root.path(),
            &[integration],
            "synthetic_capture",
            json!({}),
            None,
        )
        .await,
    );
    assert_eq!(receipt["transport_complete"], false);
    assert_eq!(receipt["error"], "response_too_large");
    assert!(!receipt.to_string().contains("SYNTHETIC_OVERSIZE_BODY"));
    assert!(!root
        .path()
        .join("agents")
        .join(owner.id)
        .join(".http-private-artifacts")
        .exists());
}

#[tokio::test]
async fn concurrent_captures_are_isolated_and_foreign_file_reads_are_denied() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(422).set_body_string("{\"error\":\"synthetic\"}"))
        .mount(&server)
        .await;
    let (pool, owner, integration, root) = fixture(&server.uri()).await;
    let integrations = [integration];
    let (a, b) = tokio::join!(
        run(
            &pool,
            &owner.id,
            root.path(),
            &integrations,
            "synthetic_capture",
            json!({}),
            None
        ),
        run(
            &pool,
            &owner.id,
            root.path(),
            &integrations,
            "synthetic_capture",
            json!({}),
            None
        )
    );
    let a = value(a);
    let b = value(b);
    assert_ne!(a["artifact_id"], b["artifact_id"]);
    assert_eq!(a["status"], 422);
    assert_eq!(a["sha256"], b["sha256"]);
    let other = common::create_test_agent(&pool, "reader", None).await;
    let path = root
        .path()
        .join("agents")
        .join(owner.id)
        .join(a["relative_path"].as_str().unwrap());
    let denied = value(
        run(
            &pool,
            &other.id,
            root.path(),
            &[],
            "read_file",
            json!({"path":path}),
            None,
        )
        .await,
    );
    assert!(denied["error"]
        .as_str()
        .unwrap()
        .contains("outside allowed roots"));
}

#[tokio::test]
async fn creator_can_configure_private_mode_but_not_an_invalid_limit() {
    let (pool, owner, integration, root) = fixture("https://synthetic.invalid/").await;
    let invalid = value(
        run(
            &pool,
            &owner.id,
            root.path(),
            &[],
            "update_http_integration",
            json!({"integration_id":integration.id,"max_response_bytes":2097153}),
            None,
        )
        .await,
    );
    assert_eq!(invalid["error"], "invalid_response_limit");
    let updated = value(
        run(
            &pool,
            &owner.id,
            root.path(),
            &[],
            "update_http_integration",
            json!({"integration_id":integration.id,"max_response_bytes":65536}),
            None,
        )
        .await,
    );
    assert_eq!(updated["status"], "updated");
    let stored = db::get_integration(&pool, &integration.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.config["artifact_owner_id"], owner.id);
    assert_eq!(stored.config["max_response_bytes"], 65536);
}

#[tokio::test]
async fn rest_private_create_patch_and_test_route_never_preview() {
    use axum::{
        body::Body,
        http::{Request, StatusCode},
    };
    use tower::ServiceExt;
    let server = MockServer::start().await;
    let (app, pool, cookie) = common::test_app_authed().await;
    let owner = common::create_test_agent(&pool, "api-owner", None).await;
    unsafe {
        std::env::set_var("SATURN_TEST_ALLOW_LOOPBACK_SSRF", "1");
    }
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/v1/agents/{}/integrations", owner.id))
                .header("Cookie", &cookie)
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({"kind":"http","name":"private-api","url":server.uri(),
            "method":"GET","headers":{},"body_schema":{},"auth_kind":"none",
            "tool_name":"private_api","tool_description":"synthetic",
            "response_mode":"private_artifact","max_response_bytes":65536})
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    let rows = db::get_integrations_for_agent(&pool, &owner.id)
        .await
        .unwrap();
    let integration = rows.iter().find(|row| row.title == "private-api").unwrap();
    assert_eq!(integration.config["artifact_owner_id"], owner.id);
    let test = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!(
                    "/api/v1/agents/{}/integrations/{}/test",
                    owner.id, integration.id
                ))
                .header("Cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(test.status(), StatusCode::BAD_REQUEST);
    assert_eq!(server.received_requests().await.unwrap().len(), 0);
    let patch = app
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri(format!(
                    "/api/v1/agents/{}/integrations/{}",
                    owner.id, integration.id
                ))
                .header("Cookie", &cookie)
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({"config_patch":{"kind":"http","max_response_bytes":2097153}})
                        .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(patch.status(), StatusCode::BAD_REQUEST);
    let unchanged = db::get_integration(&pool, &integration.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(unchanged.config["max_response_bytes"], 65536);
}

#[tokio::test]
async fn stale_inline_catalog_cannot_bypass_private_opt_in() {
    let server = MockServer::start().await;
    let (pool, owner, integration, root) = fixture(&server.uri()).await;
    let other = common::create_test_agent(&pool, "stale-other", None).await;
    db::create_agent_integration(&pool, &other.id, &integration.id)
        .await
        .unwrap();
    let mut stale = integration.clone();
    stale.config["response_mode"] = json!("inline");
    stale
        .config
        .as_object_mut()
        .unwrap()
        .remove("artifact_owner_id");
    let stale_nodes = [stale.clone()];
    let denied = value(
        run(
            &pool,
            &other.id,
            root.path(),
            &stale_nodes,
            "synthetic_capture",
            json!({}),
            None,
        )
        .await,
    );
    assert_eq!(denied["error"], "private_artifact_owner_required");
    let fork = value(
        run(
            &pool,
            &owner.id,
            root.path(),
            &stale_nodes,
            "synthetic_capture",
            json!({}),
            Some(&owner.id),
        )
        .await,
    );
    assert_eq!(
        fork["error"],
        "private_artifact_persistent_workspace_required"
    );
    let key = CredentialKey::from_secret(common::TEST_CREDENTIAL_KEY);
    let direct = value(
        saturn::tools::http_integration::exec(&stale, &json!({}), &pool, &other.id, &key).await,
    );
    assert_eq!(direct["error"], "private_artifact_owner_context_required");
    assert_eq!(server.received_requests().await.unwrap().len(), 0);
}

#[tokio::test]
async fn concurrent_agent_updates_cannot_undo_private_policy() {
    for index in 0..12 {
        let (pool, owner, integration, root) = fixture("https://synthetic.invalid/").await;
        let other = common::create_test_agent(&pool, "metadata-writer", None).await;
        db::create_agent_integration(&pool, &other.id, &integration.id)
            .await
            .unwrap();
        let mut config = integration.config.clone();
        config["response_mode"] = json!("inline");
        config.as_object_mut().unwrap().remove("artifact_owner_id");
        db::update_integration(
            &pool,
            &integration.id,
            None,
            Some(&config.to_string()),
            None,
        )
        .await
        .unwrap();
        let (enabled, metadata) = tokio::join!(
            run(
                &pool,
                &owner.id,
                root.path(),
                &[],
                "update_http_integration",
                json!({"integration_id":integration.id,"response_mode":"private_artifact"}),
                None
            ),
            run(
                &pool,
                &other.id,
                root.path(),
                &[],
                "update_http_integration",
                json!({"integration_id":integration.id,"tool_description":format!("metadata-{index}")}),
                None
            )
        );
        assert_eq!(value(enabled)["status"], "updated");
        let metadata = value(metadata);
        assert!(
            metadata["status"] == "updated"
                || metadata["error"] == "private_artifact_owner_required"
        );
        let stored = db::get_integration(&pool, &integration.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stored.config["response_mode"], "private_artifact");
        assert_eq!(stored.config["artifact_owner_id"], owner.id);
    }
}

#[tokio::test]
async fn concurrent_rest_updates_cannot_undo_private_policy() {
    use axum::{
        body::Body,
        http::{Request, StatusCode},
    };
    use tower::ServiceExt;
    for index in 0..8 {
        let (app, pool, cookie) = common::test_app_authed().await;
        let owner = common::create_test_agent(&pool, "rest-owner", None).await;
        let other = common::create_test_agent(&pool, "rest-attached", None).await;
        let row=db::create_integration(&pool,"http","http","rest-race",&json!({
            "url":"https://synthetic.invalid/","method":"GET","body_schema":{},
            "auth_kind":"none","credential_status":"n_a","tool_name":"rest_race","tool_description":"synthetic"
        }).to_string(),true,"self_only","agent",&owner.id).await.unwrap();
        for id in [&owner.id, &other.id] {
            db::create_agent_integration(&pool, id, &row.id)
                .await
                .unwrap();
        }
        let request = |agent: &str, patch: Value| {
            Request::builder()
                .method("PUT")
                .uri(format!("/api/v1/agents/{agent}/integrations/{}", row.id))
                .header("Cookie", &cookie)
                .header("content-type", "application/json")
                .body(Body::from(json!({"config_patch":patch}).to_string()))
                .unwrap()
        };
        let (enabled, metadata) = tokio::join!(
            app.clone().oneshot(request(
                &owner.id,
                json!({"kind":"http","response_mode":"private_artifact"})
            )),
            app.clone().oneshot(request(
                &other.id,
                json!({"kind":"http","tool_description":format!("metadata-{index}")})
            ))
        );
        assert_eq!(enabled.unwrap().status(), StatusCode::OK);
        let status = metadata.unwrap().status();
        assert!(
            status == StatusCode::OK
                || status == StatusCode::FORBIDDEN
                || status == StatusCode::CONFLICT
        );
        let stored = db::get_integration(&pool, &row.id).await.unwrap().unwrap();
        assert_eq!(stored.config["response_mode"], "private_artifact");
        assert_eq!(stored.config["artifact_owner_id"], owner.id);
    }
}

#[tokio::test]
async fn attachment_tool_preserves_four_kind_namespace_and_discovery_only_scope_semantics() {
    let pool = common::test_pool().await;
    let owner = common::create_test_agent(&pool, "original owner", None).await;
    let agent = common::create_test_agent(&pool, "new attachment", None).await;
    let root = tempfile::tempdir().unwrap();
    for kind in ["http", "mcp", "schedule", "webhook"] {
        let row = db::create_integration(&pool, kind, kind, kind,
            &json!({"tool_name":"attach_test_tool", "status":"connected", "available_tools":["one"]}).to_string(),
            true, "self_only", "agent", &owner.id).await.unwrap();
        for status in ["connected", "already_connected"] {
            let result = run(
                &pool,
                &agent.id,
                root.path(),
                &[],
                "attach_integration",
                json!({"integration_id":row.id}),
                None,
            )
            .await;
            assert_eq!(value(result)["status"], status, "kind={kind}");
        }
    }
    let row = db::create_integration(
        &pool,
        "http",
        "http",
        "conflict",
        &json!({"tool_name":"attach_test_tool"}).to_string(),
        true,
        "shared",
        "agent",
        &owner.id,
    )
    .await
    .unwrap();
    let result = run(
        &pool,
        &agent.id,
        root.path(),
        &[],
        "attach_integration",
        json!({"integration_id":row.id}),
        None,
    )
    .await;
    assert!(value(result)["error"]
        .as_str()
        .unwrap()
        .contains("tool_name"));
    let watcher = db::create_integration(
        &pool, "watcher", "watcher", "watcher", "{}", true, "shared", "agent", &owner.id,
    )
    .await
    .unwrap();
    assert!(value(
        run(
            &pool,
            &agent.id,
            root.path(),
            &[],
            "attach_integration",
            json!({"integration_id":watcher.id}),
            None
        )
        .await
    )["error"]
        .as_str()
        .unwrap()
        .contains("Unsupported"));
}
