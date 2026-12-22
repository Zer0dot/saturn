#[path = "common/mod.rs"]
mod common;

use axum::http::{Method, StatusCode};
use common::{exec, Api, ToolRig};
use saturn::config::Config;
use saturn::credentials::CredentialKey;
use saturn::db::{self, Integration};
use saturn::tools::{execute_tool, ToolContext, ToolResult};
use serde_json::{json, Value};
use sqlx::SqlitePool;
use wiremock::matchers::{header, method};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// Tools over a persistent workspace per agent under `root/agents`, inside a
/// sandbox that admits only that workspace and `root/uploads`.
struct Sandbox {
    rig: ToolRig,
    root: tempfile::TempDir,
}

impl Sandbox {
    fn new(pool: &SqlitePool) -> Self {
        let root = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        config.workspace.enabled = true;
        config.workspace.root = root.path().to_string_lossy().into_owned();
        let rig = ToolRig::with_config(pool, config);
        Self { rig, root }
    }

    fn workspace(&self, agent_id: &str) -> std::path::PathBuf {
        self.root.path().join("agents").join(agent_id)
    }

    /// The tool outcome; an `Error` becomes `{"error": message}`.
    async fn run(
        &self,
        agent_id: &str,
        catalog: &[Integration],
        name: &str,
        args: Value,
        parent: Option<&str>,
    ) -> Value {
        let workspace = self.workspace(agent_id);
        std::fs::create_dir_all(&workspace).unwrap();
        let uploads = self.root.path().join("uploads");
        std::fs::create_dir_all(&uploads).unwrap();
        let sandbox = saturn::tools::sandbox::SandboxPolicy {
            enabled: true,
            allowed_roots: vec![workspace.canonicalize().unwrap(), uploads.clone()],
        };
        let ctx = ToolContext {
            sandbox: &sandbox,
            uploads_dir: uploads.to_str().unwrap(),
            injected_integrations: catalog,
            workspace_dir: Some(&workspace),
            ephemeral_parent_id: parent,
            ..self.rig.ctx(agent_id)
        };
        value(execute_tool(&ctx, name, &args).await)
    }

    async fn capture(&self, agent_id: &str, catalog: &[Integration], fork: bool) -> Value {
        let parent = fork.then_some(agent_id);
        self.run(agent_id, catalog, "synthetic_capture", json!({}), parent)
            .await
    }

    async fn tool(&self, agent_id: &str, name: &str, args: Value) -> Value {
        self.run(agent_id, &[], name, args, None).await
    }
}

fn value(result: ToolResult) -> Value {
    match result {
        ToolResult::Success(value) => value,
        ToolResult::Error(error) => json!({"error":error}),
        ToolResult::SuccessWithBinary(_, _) => panic!("no binary context delivery"),
    }
}

async fn create(
    pool: &SqlitePool,
    kind: &str,
    title: &str,
    scope: &str,
    owner: &str,
    config: Value,
) -> Integration {
    let config = config.to_string();
    db::create_integration(
        pool, kind, kind, title, &config, true, scope, "agent", owner,
    )
    .await
    .unwrap()
}

async fn attach(pool: &SqlitePool, agent_id: &str, integration_id: &str) {
    db::create_agent_integration(pool, agent_id, integration_id)
        .await
        .unwrap();
}

async fn set_config(pool: &SqlitePool, id: &str, config: &Value) {
    db::update_integration(pool, id, None, Some(&config.to_string()), None)
        .await
        .unwrap();
}

async fn stored_config(pool: &SqlitePool, id: &str) -> Value {
    db::get_integration(pool, id).await.unwrap().unwrap().config
}

async fn fixture(url: &str) -> (Sandbox, db::Agent, Integration) {
    // This test binary contains only loopback-backed synthetic HTTP fixtures.
    unsafe {
        std::env::set_var("SATURN_TEST_ALLOW_LOOPBACK_SSRF", "1");
    }
    let pool = common::test_pool().await;
    let agent = common::create_test_agent(&pool, "owner", None).await;
    let config = json!({
        "url":url,"method":"GET","body_schema":{},"auth_kind":"none",
        "tool_name":"synthetic_capture","tool_description":"synthetic transport",
        "response_mode":"private_artifact","max_response_bytes":2097152,
        "artifact_owner_id":agent.id
    });
    let integration = create(
        &pool,
        "http",
        "synthetic-private",
        "self_only",
        &agent.id,
        config,
    )
    .await;
    attach(&pool, &agent.id, &integration.id).await;
    (Sandbox::new(&pool), agent, integration)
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
    let (sb, owner, mut integration) = fixture(&server.uri()).await;
    let pool = &sb.rig.pool;
    let user = db::create_user(pool, "fixture-user").await.unwrap();
    let key = CredentialKey::from_secret(common::TEST_CREDENTIAL_KEY);
    let encrypted = saturn::credentials::encrypt(&key, "synthetic-read-fixture");
    let credential = db::create_credential(pool, &user.id, "fixture", encrypted)
        .await
        .unwrap();
    integration.config["auth_kind"] = json!("bearer");
    set_config(pool, &integration.id, &integration.config).await;
    let sql = "UPDATE integrations SET credential_id = ? WHERE id = ?";
    exec(pool, sql, &[&credential.id, &integration.id]).await;
    integration.credential_id = Some(credential.id);
    let receipt = sb.capture(&owner.id, &[integration], false).await;
    assert_eq!(receipt["transport_complete"], true);
    assert_eq!(receipt["status"], 200);
    assert_eq!(receipt["byte_count"], bytes.len());
    assert!(!receipt.to_string().contains("SYNTHETIC_PRIVATE_TAIL"));
    assert!(!receipt.to_string().contains("synthetic-read-fixture"));
    let path = sb
        .workspace(&owner.id)
        .join(receipt["relative_path"].as_str().unwrap());
    assert_eq!(std::fs::read(path).unwrap(), bytes.as_bytes());
    let uploads = std::fs::read_dir(sb.root.path().join("uploads")).unwrap();
    assert_eq!(uploads.count(), 0);
}

/// Attaches a second agent; it and the owner's fork are denied over `catalog`.
async fn other_and_fork_denied(
    sb: &Sandbox,
    owner: &db::Agent,
    catalog: &Integration,
) -> db::Agent {
    let other = common::create_test_agent(&sb.rig.pool, "other", None).await;
    attach(&sb.rig.pool, &other.id, &catalog.id).await;
    let catalog = std::slice::from_ref(catalog);
    let denied = sb.capture(&other.id, catalog, false).await;
    assert_eq!(denied["error"], "private_artifact_owner_required");
    let fork = sb.capture(&owner.id, catalog, true).await;
    assert_eq!(
        fork["error"],
        "private_artifact_persistent_workspace_required"
    );
    other
}

#[tokio::test]
async fn attached_agent_and_fork_cannot_request_or_downgrade_private_mode() {
    let server = MockServer::start().await;
    let (sb, owner, integration) = fixture(&server.uri()).await;
    let other = other_and_fork_denied(&sb, &owner, &integration).await;
    let args = json!({"integration_id":integration.id,"response_mode":"inline"});
    let downgraded = sb.tool(&other.id, "update_http_integration", args).await;
    assert_eq!(downgraded["error"], "private_artifact_owner_required");
    assert_eq!(server.received_requests().await.unwrap().len(), 0);
}

#[tokio::test]
async fn stale_inline_catalog_cannot_bypass_private_opt_in() {
    let server = MockServer::start().await;
    let (sb, owner, mut stale) = fixture(&server.uri()).await;
    stale.config["response_mode"] = json!("inline");
    let fields = stale.config.as_object_mut().unwrap();
    fields.remove("artifact_owner_id");
    let other = other_and_fork_denied(&sb, &owner, &stale).await;
    let key = CredentialKey::from_secret(common::TEST_CREDENTIAL_KEY);
    let http_exec = saturn::tools::http_integration::exec;
    let direct = value(http_exec(&stale, &json!({}), &sb.rig.pool, &other.id, &key).await);
    assert_eq!(direct["error"], "private_artifact_owner_context_required");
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
    let (sb, owner, mut integration) = fixture(&server.uri()).await;
    integration.config["max_response_bytes"] = json!(32);
    set_config(&sb.rig.pool, &integration.id, &integration.config).await;
    let receipt = sb.capture(&owner.id, &[integration], false).await;
    assert_eq!(receipt["transport_complete"], false);
    assert_eq!(receipt["error"], "response_too_large");
    assert!(!receipt.to_string().contains("SYNTHETIC_OVERSIZE_BODY"));
    let artifacts = sb.workspace(&owner.id).join(".http-private-artifacts");
    assert!(!artifacts.exists());
}

#[tokio::test]
async fn concurrent_captures_are_isolated_and_foreign_file_reads_are_denied() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(422).set_body_string("{\"error\":\"synthetic\"}"))
        .mount(&server)
        .await;
    let (sb, owner, integration) = fixture(&server.uri()).await;
    let catalog = [integration];
    let (a, b) = tokio::join!(
        sb.capture(&owner.id, &catalog, false),
        sb.capture(&owner.id, &catalog, false)
    );
    assert_ne!(a["artifact_id"], b["artifact_id"]);
    assert_eq!(a["status"], 422);
    assert_eq!(a["sha256"], b["sha256"]);
    let other = common::create_test_agent(&sb.rig.pool, "reader", None).await;
    let path = sb
        .workspace(&owner.id)
        .join(a["relative_path"].as_str().unwrap());
    let denied = sb.tool(&other.id, "read_file", json!({"path":path})).await;
    assert!(denied["error"]
        .as_str()
        .unwrap()
        .contains("outside allowed roots"));
}

#[tokio::test]
async fn creator_can_configure_private_mode_but_not_an_invalid_limit() {
    let (sb, owner, integration) = fixture("https://synthetic.invalid/").await;
    let limit = |bytes: u64| json!({"integration_id":integration.id,"max_response_bytes":bytes});
    let invalid = sb
        .tool(&owner.id, "update_http_integration", limit(2097153))
        .await;
    assert_eq!(invalid["error"], "invalid_response_limit");
    let updated = sb
        .tool(&owner.id, "update_http_integration", limit(65536))
        .await;
    assert_eq!(updated["status"], "updated");
    let stored = stored_config(&sb.rig.pool, &integration.id).await;
    assert_eq!(stored["artifact_owner_id"], owner.id);
    assert_eq!(stored["max_response_bytes"], 65536);
}

#[tokio::test]
async fn rest_private_create_patch_and_test_route_never_preview() {
    let server = MockServer::start().await;
    let (api, pool) = Api::authed().await;
    let owner = common::create_test_agent(&pool, "api-owner", None).await;
    unsafe {
        std::env::set_var("SATURN_TEST_ALLOW_LOOPBACK_SSRF", "1");
    }
    let uri = format!("/api/v1/agents/{}/integrations", owner.id);
    let body = json!({"kind":"http","name":"private-api","url":server.uri(),
        "method":"GET","headers":{},"body_schema":{},"auth_kind":"none",
        "tool_name":"private_api","tool_description":"synthetic",
        "response_mode":"private_artifact","max_response_bytes":65536});
    api.post(&uri, body).await.is(StatusCode::CREATED);
    let rows = db::get_integrations_for_agent(&pool, &owner.id)
        .await
        .unwrap();
    let integration = rows.iter().find(|row| row.title == "private-api").unwrap();
    assert_eq!(integration.config["artifact_owner_id"], owner.id);
    let uri = format!("{uri}/{}", integration.id);
    let test = api.call(Method::POST, &format!("{uri}/test"), None).await;
    test.is(StatusCode::BAD_REQUEST);
    assert_eq!(server.received_requests().await.unwrap().len(), 0);
    let patch = json!({"config_patch":{"kind":"http","max_response_bytes":2097153}});
    api.put(&uri, patch).await.is(StatusCode::BAD_REQUEST);
    let unchanged = stored_config(&pool, &integration.id).await;
    assert_eq!(unchanged["max_response_bytes"], 65536);
}

#[tokio::test]
async fn concurrent_agent_updates_cannot_undo_private_policy() {
    for index in 0..12 {
        let (sb, owner, integration) = fixture("https://synthetic.invalid/").await;
        let pool = &sb.rig.pool;
        let other = common::create_test_agent(pool, "metadata-writer", None).await;
        attach(pool, &other.id, &integration.id).await;
        let mut config = integration.config.clone();
        config["response_mode"] = json!("inline");
        config.as_object_mut().unwrap().remove("artifact_owner_id");
        set_config(pool, &integration.id, &config).await;
        let update = "update_http_integration";
        let (enabled, metadata) = tokio::join!(
            sb.tool(
                &owner.id,
                update,
                json!({"integration_id":integration.id,"response_mode":"private_artifact"})
            ),
            sb.tool(
                &other.id,
                update,
                json!({"integration_id":integration.id,"tool_description":format!("metadata-{index}")})
            )
        );
        assert_eq!(enabled["status"], "updated");
        assert!(
            metadata["status"] == "updated"
                || metadata["error"] == "private_artifact_owner_required"
        );
        let stored = stored_config(pool, &integration.id).await;
        assert_eq!(stored["response_mode"], "private_artifact");
        assert_eq!(stored["artifact_owner_id"], owner.id);
    }
}

#[tokio::test]
async fn concurrent_rest_updates_cannot_undo_private_policy() {
    for index in 0..8 {
        let (api, pool) = Api::authed().await;
        let owner = common::create_test_agent(&pool, "rest-owner", None).await;
        let other = common::create_test_agent(&pool, "rest-attached", None).await;
        let config = json!({
            "url":"https://synthetic.invalid/","method":"GET","body_schema":{},
            "auth_kind":"none","credential_status":"n_a","tool_name":"rest_race","tool_description":"synthetic"
        });
        let row = create(&pool, "http", "rest-race", "self_only", &owner.id, config).await;
        for id in [&owner.id, &other.id] {
            attach(&pool, id, &row.id).await;
        }
        let put = |agent: &str, patch: Value| {
            let uri = format!("/api/v1/agents/{agent}/integrations/{}", row.id);
            let api = api.clone();
            async move { api.put(&uri, json!({ "config_patch": patch })).await }
        };
        let (enabled, metadata) = tokio::join!(
            put(
                &owner.id,
                json!({"kind":"http","response_mode":"private_artifact"})
            ),
            put(
                &other.id,
                json!({"kind":"http","tool_description":format!("metadata-{index}")})
            )
        );
        enabled.is(StatusCode::OK);
        assert!(matches!(
            metadata.status,
            StatusCode::OK | StatusCode::FORBIDDEN | StatusCode::CONFLICT
        ));
        let stored = stored_config(&pool, &row.id).await;
        assert_eq!(stored["response_mode"], "private_artifact");
        assert_eq!(stored["artifact_owner_id"], owner.id);
    }
}

#[tokio::test]
async fn attachment_tool_preserves_four_kind_namespace_and_discovery_only_scope_semantics() {
    let pool = common::test_pool().await;
    let owner = common::create_test_agent(&pool, "original owner", None).await;
    let agent = common::create_test_agent(&pool, "new attachment", None).await;
    let sb = Sandbox::new(&pool);
    let attach_tool = |id: &str| {
        sb.tool(
            &agent.id,
            "attach_integration",
            json!({"integration_id":id}),
        )
    };
    for kind in ["http", "mcp", "schedule", "webhook"] {
        let config = json!({"tool_name":"attach_test_tool", "status":"connected", "available_tools":["one"]});
        let row = create(&pool, kind, kind, "self_only", &owner.id, config).await;
        for status in ["connected", "already_connected"] {
            assert_eq!(attach_tool(&row.id).await["status"], status, "kind={kind}");
        }
    }
    let config = json!({"tool_name":"attach_test_tool"});
    let row = create(&pool, "http", "conflict", "shared", &owner.id, config).await;
    let conflict = attach_tool(&row.id).await;
    assert!(conflict["error"].as_str().unwrap().contains("tool_name"));
    let watcher = create(&pool, "watcher", "watcher", "shared", &owner.id, json!({})).await;
    let unsupported = attach_tool(&watcher.id).await;
    assert!(unsupported["error"]
        .as_str()
        .unwrap()
        .contains("Unsupported"));
}
