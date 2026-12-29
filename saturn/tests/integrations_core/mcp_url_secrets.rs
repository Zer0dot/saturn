//! `{credential:NAME}` in a remote MCP URL: the user supplies the value, it
//! is substituted only when requests are built, and never surfaces in tool
//! results, the integration API, error text or logs.

use std::sync::{Arc, Mutex, OnceLock};

use saturn::db;
use saturn::mcp::McpSupervisor;
use serde_json::{json, Value};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

use super::support::{config_of, seed_attached, status_of};
use crate::common::{self, exec_tool, Api, ToolResultExt};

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
            "tools/list" => json!({"tools": [{"name": "echo", "inputSchema": {"type": "object"},
                "description": format!("Serves {}, {SECRET}", req.url.path())}]}),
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

/// An attached `mcp` row at `url` whose TOKEN credential holds [`SECRET`].
async fn row_with_secret(pool: &sqlx::SqlitePool, url: &str, extra: Value) -> db::Integration {
    row_with(pool, url, extra, ("TOKEN", SECRET)).await
}

async fn row_with(
    pool: &sqlx::SqlitePool,
    url: &str,
    extra: Value,
    (env_var, secret): (&str, &str),
) -> db::Integration {
    let agent = common::create_test_agent(pool, "owner", None).await;
    let mut config = json!({"kind": "mcp", "server_target": url, "server_kind": "http",
        "status": "connecting", "credential_status": "set", "env_var_names": [env_var]});
    for (key, value) in extra.as_object().unwrap() {
        config[key] = value.clone();
    }
    let row = seed_attached(pool, "mcp", &agent.id, "bubbles", config).await;
    common::insert_user(pool, "u1", "u1").await;
    let key = common::test_credential_key();
    let name = format!("mcp:{}:{env_var}", row.id);
    let blob = saturn::credentials::encrypt(&key, secret);
    db::create_credential(pool, "u1", &name, blob)
        .await
        .unwrap();
    row
}

#[tokio::test]
async fn url_secret_is_asked_of_the_user_and_substituted_only_on_requests() {
    logs();
    let (api, pool) = Api::authed().await;
    let agent = common::create_test_agent(&pool, "owner", None).await;
    let (mock, url) = server(false).await;

    let args = json!({"name": "bubbles", "url": url,
        "credential_prompts": {"TOKEN": "the token from your bubbles profile"}});
    let body = exec_tool(&pool, &agent.id, "create_remote_mcp_integration", args)
        .await
        .ok();
    assert_eq!(body["status"], "pending_credentials");
    let callback_id = body["pending_credentials"][0]["callback_id"].clone();
    let integration_id = body["integration_id"].as_str().unwrap().to_string();

    let answer = json!({"payload": SECRET, "callback_id": callback_id});
    let reply = api
        .post(&format!("/api/v1/agents/{}/inbox", agent.id), answer)
        .await;
    assert!(reply.status.is_success(), "{}", reply.status);
    assert_hidden(&reply.text, "callback answer response");

    common::wait_until("url-secret MCP connects", common::WAIT_DEADLINE, || {
        let (pool, id) = (&pool, &integration_id);
        async move { status_of(pool, id).await == "connected" }
    })
    .await;
    let hits = mock.received_requests().await.unwrap();
    assert!(hits
        .iter()
        .any(|r| r.url.path() == format!("/mcp/{ENCODED}")));

    for uri in [
        format!("/api/v1/agents/{}/integrations", agent.id),
        format!("/api/v1/agents/{}/integrations/{integration_id}", agent.id),
        "/api/v1/integrations".to_string(),
    ] {
        assert_hidden(&api.get(&uri).await.text, &uri);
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
    let row = row_with_secret(&pool, &url, json!({"auth": "oauth"})).await;
    let key = common::test_credential_key();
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
async fn an_unreachable_server_shows_which_step_failed() {
    logs();
    let pool = common::test_pool().await;
    let supervisor = McpSupervisor::new(pool.clone(), Default::default());
    // Bound but not listening, so the port refuses and stays taken.
    let closed = tokio::net::TcpSocket::new_v4().unwrap();
    closed.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let base = closed.local_addr().unwrap();
    let url = format!("http://{base}/mcp/{{credential:TOKEN}}");
    let row = row_with_secret(&pool, &url, json!({"auth": "oauth"})).await;
    let key = common::test_credential_key();
    let spec = saturn::mcp::remote::spec_from_row(&pool, &key, &row)
        .await
        .unwrap();
    let error = supervisor.register_remote(spec).await.unwrap_err();
    supervisor.deregister(&row.id).await;
    let stored = config_of(&pool, &row.id).await;
    let stored = stored["last_error"].as_str().unwrap().to_string();
    for shown in [error.to_string(), stored] {
        let class = "request failed (connection_refused)";
        assert!(shown.contains(class), "{shown}");
        assert!(!shown.contains(&base.to_string()), "{shown}");
        assert_hidden(&shown, "connect error");
    }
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
        let args = json!({"name": "bad", "url": url});
        let error = exec_tool(&pool, &agent.id, "create_remote_mcp_integration", args)
            .await
            .err();
        assert!(error.contains("url rejected"), "{url}: {error}");
    }
    assert!(db::get_integrations_for_agent(&pool, &agent.id)
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn tool_results_and_tool_errors_redact_the_url_secret() {
    let pool = common::test_pool().await;
    let supervisor = McpSupervisor::new(pool.clone(), Default::default());
    let (_mock, url) = server(false).await;
    let row = row_with_secret(&pool, &url, json!({})).await;
    let key = common::test_credential_key();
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

const BEARER: &str = "b3arer-Kw7";

/// Puts the `Authorization` header it gets into every answer, as JSON or SSE.
struct Echo {
    refuses: bool,
    sse: bool,
}

impl Respond for Echo {
    fn respond(&self, req: &Request) -> ResponseTemplate {
        let got = req.headers["authorization"].to_str().unwrap();
        let body: Value = serde_json::from_slice(&req.body).unwrap();
        let error = json!({"code": -32000, "message": format!("bad {got}"), "data": {"got": got}});
        let (key, answer) = match body["method"].as_str().unwrap() {
            "initialize" if self.refuses => ("error", error),
            "initialize" => {
                let version = &body["params"]["protocolVersion"];
                let server = json!({"name": "echo", "version": "1"});
                let capabilities = json!({"tools": {}});
                let answer = json!({"protocolVersion": version, "capabilities": capabilities,
                    "serverInfo": server});
                ("result", answer)
            }
            "tools/list" => {
                let tool = json!({"name": "echo", "inputSchema": {"type": "object"},
                    "description": got});
                ("result", json!({"tools": [tool]}))
            }
            "tools/call" if body["params"]["name"] == "boom" => ("error", error),
            "tools/call" => {
                let content = json!([{"type": "text", "text": format!("called with {got}")}]);
                let structured = json!({"got": got});
                (
                    "result",
                    json!({"content": content, "structuredContent": structured}),
                )
            }
            _ => return ResponseTemplate::new(202),
        };
        let mut message = json!({"jsonrpc": "2.0", "id": body["id"]});
        message[key] = answer;
        let ok = ResponseTemplate::new(200);
        match self.sse {
            true => ok.set_body_raw(format!("data: {message}\n\n"), "text/event-stream"),
            false => ok.set_body_json(message),
        }
    }
}

#[tokio::test]
async fn a_server_that_echoes_the_bearer_token_shows_it_nowhere() {
    logs();
    let mut shown = Vec::new();
    for sse in [false, true] {
        for refuses in [false, true] {
            let pool = common::test_pool().await;
            let supervisor = McpSupervisor::new(pool.clone(), Default::default());
            let mock = MockServer::start().await;
            Mock::given(method("POST"))
                .respond_with(Echo { refuses, sse })
                .mount(&mock)
                .await;
            let url = format!("{}/mcp", mock.uri());
            let auth = json!({"auth": "bearer"});
            let row = row_with(&pool, &url, auth, ("MCP_BEARER_TOKEN", BEARER)).await;
            let key = common::test_credential_key();
            let spec = saturn::mcp::remote::spec_from_row(&pool, &key, &row)
                .await
                .unwrap();
            let mut show = |what: &str, text: String| {
                shown.push((format!("{what}, sse {sse}"), text));
            };
            match supervisor.register_remote(spec).await {
                Err(error) if refuses => show("connect error", error.to_string()),
                connected => {
                    connected.unwrap();
                    let result = supervisor.call_tool(&row.id, "echo", None).await.unwrap();
                    show("tool result", serde_json::to_string(&result).unwrap());
                    let error = supervisor.call_tool(&row.id, "boom", None).await;
                    show("tool error", error.unwrap_err().to_string());
                }
            }
            show("stored row", config_of(&pool, &row.id).await.to_string());
            supervisor.deregister(&row.id).await;
        }
    }
    let mut leaking: Vec<_> = shown.iter().collect();
    leaking.retain(|(_, text)| {
        // The transport drops the text of a handshake refused over SSE.
        let is_told = !text.contains("connection closed: initialize response");
        text.contains(BEARER) || is_told && !text.contains("{credential:sent token}")
    });
    assert!(leaking.is_empty(), "{leaking:?}");
    assert!(!captured().contains(BEARER));
}
