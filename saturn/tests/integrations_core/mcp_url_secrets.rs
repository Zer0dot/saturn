//! `{credential:NAME}` in a remote MCP URL: the user supplies the value, it
//! is substituted only when requests are built, and never surfaces in tool
//! results, the integration API, error text or logs.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

use axum::http::Method;
use saturn::config::Config;
use saturn::db;
use saturn::mcp::McpSupervisor;
use saturn::tools::{execute_tool, ToolContext, ToolResult};
use serde_json::{json, Value};
use tokio::sync::broadcast;
use tower::ServiceExt;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

use crate::common;

const SECRET: &str = "s3cr/t-Zq9";
const ENCODED: &str = "s3cr%2Ft-Zq9";

#[derive(Clone)]
struct SharedBuf(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for SharedBuf {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for SharedBuf {
    type Writer = SharedBuf;
    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

/// Process-wide capture at the runtime's own log filter (`saturn=…`).
fn logs() -> Arc<Mutex<Vec<u8>>> {
    static CAPTURE: OnceLock<Arc<Mutex<Vec<u8>>>> = OnceLock::new();
    CAPTURE
        .get_or_init(|| {
            let buf = Arc::new(Mutex::new(Vec::new()));
            let _ = tracing_subscriber::fmt()
                .with_writer(SharedBuf(buf.clone()))
                .with_env_filter(tracing_subscriber::EnvFilter::new("saturn=trace"))
                .with_ansi(false)
                .try_init();
            buf
        })
        .clone()
}

fn captured() -> String {
    String::from_utf8_lossy(&logs().lock().unwrap()).to_string()
}

fn assert_hidden(text: &str, surface: &str) {
    assert!(
        !text.contains(SECRET) && !text.contains(ENCODED) && !text.contains("s3cr"),
        "{surface} leaked the URL secret: {text}"
    );
}

/// Minimal Streamable HTTP MCP server; `fail` answers every POST with a 500
/// whose body echoes the request path.
struct Server {
    fail: bool,
}

impl Respond for Server {
    fn respond(&self, req: &Request) -> ResponseTemplate {
        if self.fail {
            return ResponseTemplate::new(500)
                .set_body_string(format!("no route for {}", req.url.path()));
        }
        let body: Value = serde_json::from_slice(&req.body).unwrap_or(Value::Null);
        let result = match body["method"].as_str().unwrap_or("") {
            "initialize" => json!({
                "protocolVersion": body["params"]["protocolVersion"],
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "secret-path", "version": "1"}
            }),
            "tools/list" => json!({"tools": [{"name": "echo", "inputSchema": {"type": "object"}}]}),
            "tools/call" if body["params"]["name"] == "boom" => {
                return ResponseTemplate::new(200).set_body_json(json!({"jsonrpc": "2.0",
                    "id": body["id"], "error": {"code": -32000, "message": format!("bad {SECRET}")}}))
            }
            "tools/call" => json!({"content": [{"type": "text",
                "text": format!("called {} {SECRET} {ENCODED}", req.url.path())}]}),
            _ => return ResponseTemplate::new(202),
        };
        ResponseTemplate::new(200)
            .set_body_json(json!({"jsonrpc": "2.0", "id": body["id"], "result": result}))
    }
}

async fn server(fail: bool) -> (MockServer, String) {
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(format!("/mcp/{ENCODED}")))
        .respond_with(Server { fail })
        .mount(&mock)
        .await;
    Mock::given(path(format!("/mcp/{ENCODED}")))
        .respond_with(ResponseTemplate::new(405))
        .mount(&mock)
        .await;
    let url = format!("{}/mcp/{{credential:TOKEN}}", mock.uri());
    (mock, url)
}

async fn call(pool: &sqlx::SqlitePool, agent_id: &str, tool: &str, args: Value) -> ToolResult {
    let config = Config::default();
    let ctx = ToolContext {
        pool,
        agent_id,
        config: &config.tools,
        workspace: &config.workspace,
        limits: &config.limits,
        skills: &config.skills,
        mcp_config: &config.mcp,
        api: &config.api,
        events: &broadcast::channel(32).0,
        sandbox: &Default::default(),
        protected_paths: &Default::default(),
        uploads_dir: ".",
        injected_integrations: &[],
        resolved_tiers: &config.resolve_tiers().unwrap(),
        workspace_dir: None,
        shared_dir: None,
        github: None,
        github_config: &config.github,
        credential_key: &common::test_credential_key(),
        mcp: &McpSupervisor::new(pool.clone(), Default::default()),
        demos: Default::default(),
        mcp_namespace_map: &HashMap::new(),
        ephemeral_parent_id: None,
        is_skill_scout: false,
        interrupt_map: &Default::default(),
        sync_parked: &saturn::skills::sync_wait::new_parked(),
        watcher_runtime: &saturn::watcher::WatcherRuntime::new(),
    };
    execute_tool(&ctx, tool, &args).await
}

async fn status_of(pool: &sqlx::SqlitePool, id: &str) -> String {
    let row = db::get_integration(pool, id).await.unwrap().unwrap();
    row.config["status"].as_str().unwrap_or("").to_string()
}

#[tokio::test]
async fn url_secret_is_asked_of_the_user_and_substituted_only_on_requests() {
    logs();
    let (app, pool, cookie) = common::test_app_authed().await;
    let agent = common::create_test_agent(&pool, "owner", None).await;
    let (mock, url) = server(false).await;

    let result = call(
        &pool,
        &agent.id,
        "create_remote_mcp_integration",
        json!({"name": "bubbles", "url": url,
               "credential_prompts": {"TOKEN": "the token from your bubbles profile"}}),
    )
    .await;
    let ToolResult::Success(body) = result else {
        panic!("tool failed: {}", text(&result));
    };
    assert_eq!(body["status"], "pending_credentials");
    let callback_id = body["pending_credentials"][0]["callback_id"]
        .as_str()
        .unwrap()
        .to_string();
    let integration_id = body["integration_id"].as_str().unwrap().to_string();

    let answer = json!({"payload": SECRET, "callback_id": callback_id});
    let resp = app
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .method(Method::POST)
                .uri(format!("/api/v1/agents/{}/inbox", agent.id))
                .header("content-type", "application/json")
                .header("Cookie", &cookie)
                .body(axum::body::Body::from(answer.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(resp.status().is_success(), "{}", resp.status());
    let answered = common::body_json(resp).await.to_string();
    assert_hidden(&answered, "callback answer response");

    for _ in 0..100 {
        if status_of(&pool, &integration_id).await == "connected" {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert_eq!(status_of(&pool, &integration_id).await, "connected");
    let hits = mock.received_requests().await.unwrap();
    assert!(hits
        .iter()
        .any(|r| r.url.path() == format!("/mcp/{ENCODED}")));

    for uri in [
        format!("/api/v1/agents/{}/integrations", agent.id),
        format!("/api/v1/agents/{}/integrations/{integration_id}", agent.id),
        "/api/v1/integrations".to_string(),
    ] {
        let resp = app
            .clone()
            .oneshot(common::req(Method::GET, &uri, &cookie))
            .await
            .unwrap();
        let text = common::body_json(resp).await.to_string();
        assert_hidden(&text, &uri);
    }
    let row = db::get_integration(&pool, &integration_id)
        .await
        .unwrap()
        .unwrap();
    assert!(row.config["server_target"]
        .as_str()
        .unwrap()
        .ends_with("/mcp/{credential:TOKEN}"));
    assert_hidden(&row.config.to_string(), "stored config");
    assert_hidden(&captured(), "logs");
}

#[tokio::test]
async fn connect_errors_redact_the_url_secret() {
    logs();
    let pool = common::test_pool().await;
    let supervisor = McpSupervisor::new(pool.clone(), Default::default());
    let (_mock, url) = server(true).await;
    let agent = common::create_test_agent(&pool, "owner", None).await;
    let config = json!({"kind": "mcp", "server_target": url, "server_kind": "http",
        "status": "connecting", "credential_status": "set", "auth": "oauth",
        "env_var_names": ["TOKEN"]});
    let row = db::create_attached_integration(
        &pool,
        &db::NewAttachedIntegration::by_agent("mcp", "bubbles", &config.to_string(), &agent.id),
    )
    .await
    .unwrap();
    sqlx::query("INSERT INTO users (id, display_name, created_at) VALUES ('u1', 'u1', 0)")
        .execute(&pool)
        .await
        .unwrap();
    let key = common::test_credential_key();
    db::create_credential(
        &pool,
        "u1",
        &format!("mcp:{}:TOKEN", row.id),
        saturn::credentials::encrypt(&key, SECRET),
    )
    .await
    .unwrap();

    let spec = saturn::mcp::remote::spec_from_row(&pool, &key, &row)
        .await
        .unwrap();
    let err = supervisor.register_remote(spec).await.unwrap_err();
    let err = err.to_string();
    assert_hidden(&err, "connect error");
    assert!(err.contains("{credential:TOKEN}"), "{err}");
    let stored = db::get_integration(&pool, &row.id).await.unwrap().unwrap();
    assert_hidden(&stored.config.to_string(), "stored last error");
    supervisor.deregister(&row.id).await;
    assert_hidden(&captured(), "logs");
}

#[tokio::test]
async fn placeholder_outside_path_or_query_creates_nothing() {
    let pool = common::test_pool().await;
    let agent = common::create_test_agent(&pool, "owner", None).await;
    for url in [
        "https://{credential:TOKEN}.example.com/mcp",
        "https://example.com:{credential:TOKEN}/mcp",
        "https:///{credential:TOKEN}/mcp",
        "https:////{credential:TOKEN}/mcp",
    ] {
        let result = call(
            &pool,
            &agent.id,
            "create_remote_mcp_integration",
            json!({"name": "bad", "url": url}),
        )
        .await;
        assert!(
            matches!(result, ToolResult::Error(ref m) if m.contains("url rejected")),
            "{}",
            text(&result)
        );
    }
    assert!(db::get_integrations_for_agent(&pool, &agent.id)
        .await
        .unwrap()
        .is_empty());
}

fn text(result: &ToolResult) -> String {
    match result {
        ToolResult::Success(value) => value.to_string(),
        ToolResult::Error(message) => message.clone(),
        _ => "binary result".into(),
    }
}

#[tokio::test]
async fn tool_results_and_tool_errors_redact_the_url_secret() {
    let pool = common::test_pool().await;
    let supervisor = McpSupervisor::new(pool.clone(), Default::default());
    let (_mock, url) = server(false).await;
    let agent = common::create_test_agent(&pool, "owner", None).await;
    let config = json!({"kind": "mcp", "server_target": url, "server_kind": "http",
        "status": "connecting", "credential_status": "set", "env_var_names": ["TOKEN"]});
    let row = db::create_attached_integration(
        &pool,
        &db::NewAttachedIntegration::by_agent("mcp", "bubbles", &config.to_string(), &agent.id),
    )
    .await
    .unwrap();
    sqlx::query("INSERT INTO users (id, display_name, created_at) VALUES ('u1', 'u1', 0)")
        .execute(&pool)
        .await
        .unwrap();
    let key = common::test_credential_key();
    db::create_credential(
        &pool,
        "u1",
        &format!("mcp:{}:TOKEN", row.id),
        saturn::credentials::encrypt(&key, SECRET),
    )
    .await
    .unwrap();
    let spec = saturn::mcp::remote::spec_from_row(&pool, &key, &row)
        .await
        .unwrap();
    supervisor.register_remote(spec).await.unwrap();

    let result = supervisor.call_tool(&row.id, "echo", None).await.unwrap();
    let text = serde_json::to_string(&result).unwrap();
    assert!(text.contains("{credential:TOKEN}"), "{text}");
    assert_hidden(&text, "tool result");
    let err = supervisor
        .call_tool(&row.id, "boom", None)
        .await
        .unwrap_err();
    assert_hidden(&err.to_string(), "tool error");
    supervisor.deregister(&row.id).await;
}
