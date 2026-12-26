//! Tests `McpSupervisor`/`McpHandle` against an in-process fake MCP server over
//! a duplex pipe (no subprocess/Node) — same handshake/discovery/call path as prod.

use std::time::Duration;

use axum::http::StatusCode;
use saturn::db;
use saturn::mcp::{translate_tool, McpServerSpec, McpSupervisor};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream};

use crate::common::{create_test_agent, test_config, test_pool};
use crate::support::{app_as, attached_integration};

#[derive(Default)]
struct FakeServer {
    handshake_delay: Duration,
    /// `tools/list` catalog; default is one `echo` tool.
    tools: Option<Vec<Value>>,
    /// `tools/call` result; default echoes the arguments back.
    call_result: Option<Value>,
}

/// Answers `initialize`/`tools/list`/`tools/call` (else method-not-found);
/// returns the client half of the pipe.
fn spawn_fake_server(cfg: FakeServer) -> DuplexStream {
    let (server_side, client_side) = tokio::io::duplex(64 * 1024);
    tokio::spawn(async move {
        let (read, mut write) = tokio::io::split(server_side);
        let mut lines = BufReader::new(read).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let Ok(request) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            // Notifications (no `id`) get no response.
            let Some(id) = request.get("id").cloned() else {
                continue;
            };
            let mut reply = match request["method"].as_str().unwrap_or("") {
                "initialize" => {
                    tokio::time::sleep(cfg.handshake_delay).await;
                    json!({"result": {
                        "protocolVersion": "2025-06-18",
                        "capabilities": { "tools": {} },
                        "serverInfo": { "name": "fake-mcp", "version": "0.0.1" }
                    }})
                }
                "tools/list" => {
                    let echo = json!({
                        "name": "echo",
                        "description": "Echoes input back",
                        "inputSchema": {
                            "type": "object",
                            "properties": { "text": { "type": "string" } },
                            "required": ["text"]
                        }
                    });
                    let tools = cfg.tools.clone().unwrap_or_else(|| vec![echo]);
                    json!({"result": { "tools": tools }})
                }
                "tools/call" => {
                    let args = &request["params"]["arguments"];
                    let echo = json!({
                        "content": [{ "type": "text", "text": format!("echo: {args}") }],
                        "isError": false
                    });
                    json!({"result": cfg.call_result.clone().unwrap_or(echo)})
                }
                other => json!({"error": {
                    "code": -32601,
                    "message": format!("method '{other}' not found in fake server")
                }}),
            };
            reply["jsonrpc"] = json!("2.0");
            reply["id"] = id;
            if write
                .write_all(format!("{reply}\n").as_bytes())
                .await
                .is_err()
            {
                break;
            }
        }
    });
    client_side
}

fn spec(int_id: &str) -> McpServerSpec {
    McpServerSpec {
        integration_id: int_id.to_string(),
        command: "unused-in-fake-server-tests".into(),
        args: Vec::new(),
        env: Default::default(),
    }
}

/// A supervisor with `id` registered against a fake server built from `cfg`.
async fn registered(id: &str, cfg: FakeServer) -> (McpSupervisor, Vec<rmcp::model::Tool>) {
    let supervisor = McpSupervisor::new(test_pool().await, Default::default());
    let tools = supervisor
        .register_with_transport(spec(id), spawn_fake_server(cfg))
        .await
        .expect("handshake against fake server should succeed");
    (supervisor, tools)
}

#[tokio::test]
async fn handshake_succeeds_and_snapshots_tool_catalog() {
    let (supervisor, tools) = registered("int-handshake", FakeServer::default()).await;
    assert_eq!(tools.len(), 1, "fake server publishes exactly one tool");
    assert_eq!(tools[0].name, "echo");
    assert_eq!(supervisor.registered_count().await, 1);
}

#[tokio::test]
async fn handshake_timeout_returns_clear_error() {
    let supervisor = McpSupervisor::new(test_pool().await, Default::default());
    // Server delays 30s — way past the 10s `HANDSHAKE_TIMEOUT`.
    let transport = spawn_fake_server(FakeServer {
        handshake_delay: Duration::from_secs(30),
        ..Default::default()
    });

    let start = std::time::Instant::now();
    let err = supervisor
        .register_with_transport(spec("int-timeout"), transport)
        .await
        .expect_err("delayed handshake must fail");
    let elapsed = start.elapsed();
    assert!(
        elapsed < Duration::from_secs(15),
        "timeout must fire near HANDSHAKE_TIMEOUT, elapsed={elapsed:?}"
    );
    assert!(
        err.to_string().contains("timeout"),
        "error must mention timeout: {err}"
    );
    assert_eq!(
        supervisor.registered_count().await,
        0,
        "failed handshake must not leave a registered handle"
    );
}

#[tokio::test]
async fn rmcp_tool_translates_to_genai_tool_preserving_name_description_schema() {
    let tool = json!({
        "name": "send_message",
        "description": "Send a message to a Telegram chat.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "chat_id": { "type": "string", "description": "Target chat" },
                "text": { "type": "string" }
            },
            "required": ["chat_id", "text"]
        }
    });
    let cfg = FakeServer {
        tools: Some(vec![tool]),
        ..Default::default()
    };
    let (_supervisor, tools) = registered("int-translate", cfg).await;

    let translated = translate_tool(&tools[0]);
    assert_eq!(translated.name.as_str(), "send_message");
    assert_eq!(
        translated.description.as_deref(),
        Some("Send a message to a Telegram chat.")
    );
    let schema = translated.schema.expect("schema must be set");
    let required = schema["required"]
        .as_array()
        .expect("required array must round-trip");
    assert!(required.iter().any(|v| v == "chat_id"));
    assert!(required.iter().any(|v| v == "text"));
}

#[tokio::test]
async fn call_tool_round_trips_args_and_returns_content() {
    let (supervisor, _) = registered("int-call", FakeServer::default()).await;
    let args = json!({"text": "hello world"}).as_object().cloned();
    let result = supervisor
        .call_tool("int-call", "echo", args)
        .await
        .expect("call_tool should succeed");

    assert_eq!(result.is_error, Some(false));
    let content = serde_json::to_value(&result.content).unwrap();
    let text = content[0]["text"]
        .as_str()
        .expect("first content block must be text");
    assert!(
        text.contains("hello world"),
        "echo should reflect input: {text}"
    );
}

/// In-band tool errors set `is_error: true` on the result (vs transport errors,
/// which throw `ServiceError`); supervisor must forward this field verbatim.
#[tokio::test]
async fn call_tool_returns_is_error_true_when_server_signals_tool_failure() {
    let cfg = FakeServer {
        call_result: Some(json!({
            "content": [{ "type": "text", "text": "server-side validation failed" }],
            "isError": true
        })),
        ..Default::default()
    };
    let (supervisor, _) = registered("int-iserror", cfg).await;
    let result = supervisor
        .call_tool("int-iserror", "echo", None)
        .await
        .expect("transport call must succeed even when server reports tool error");
    assert_eq!(
        result.is_error,
        Some(true),
        "in-band tool errors must surface as is_error: Some(true), not as transport errors"
    );
}

/// Deregister is idempotent and drops the handle; calls to a dropped or a
/// never-registered integration error.
#[tokio::test]
async fn deregister_is_idempotent_and_unregistered_calls_error() {
    let (supervisor, _) = registered("int-drop", FakeServer::default()).await;
    assert_eq!(supervisor.registered_count().await, 1);

    supervisor.deregister("int-drop").await;
    supervisor.deregister("int-drop").await;
    supervisor.deregister("never-registered").await;
    assert_eq!(supervisor.registered_count().await, 0);

    for id in ["int-drop", "nope"] {
        let err = supervisor
            .call_tool(id, "echo", None)
            .await
            .expect_err("unregistered integration must error");
        assert!(
            err.to_string().contains("not registered"),
            "{id}: error must surface that the integration isn't registered: {err}"
        );
    }
}

/// `config.status` flips connected -> disconnected around a registration.
#[tokio::test]
async fn status_mirroring_connecting_connected_disconnected() {
    let pool = test_pool().await;
    let supervisor = McpSupervisor::new(pool.clone(), Default::default());
    let agent = create_test_agent(&pool, "owner", None).await;
    let config = json!({
        "kind": "mcp",
        "server_target": "fake://test",
        "server_kind": "stdio",
        "available_tools": [],
        "status": "disconnected",
        "credential_status": "n_a"
    });
    let int = attached_integration(&pool, &agent.id, "mcp", "fake-mcp", config).await;
    let config = || async {
        db::get_integration(&pool, &int.id)
            .await
            .unwrap()
            .unwrap()
            .config
    };

    supervisor
        .register_with_transport(spec(&int.id), spawn_fake_server(FakeServer::default()))
        .await
        .expect("handshake should succeed");
    let after_register = config().await;
    assert_eq!(
        after_register["status"], "connected",
        "status must flip to connected after successful handshake"
    );
    assert!(
        matches!(after_register.get("last_error"), Some(Value::Null)),
        "last_error cleared on a successful handshake"
    );

    supervisor.deregister(&int.id).await;
    let after = config().await;
    assert_eq!(after["status"], "disconnected");
    // What the server offered outlives the connection.
    let offered = after["available_tools"].as_array().unwrap();
    assert!(offered.contains(&json!("echo")), "{offered:?}");
    let row = db::get_integration(&pool, &int.id).await.unwrap().unwrap();
    let tools = db::mcp_tools(&row);
    let names: Vec<_> = tools.iter().map(|tool| json!(tool.name)).collect();
    assert_eq!(&names, offered);
}

/// Regression: deleting an MCP integration must stop its supervised child.
#[tokio::test]
async fn deleting_mcp_integration_deregisters_its_child() {
    let (api, state) = app_as(test_config(), "mcp-owner").await;
    let agent = create_test_agent(&state.pool, "owner", None).await;
    let config = json!({"command": "unused", "args": []});
    let row = attached_integration(&state.pool, &agent.id, "mcp", "fake", config).await;
    state
        .mcp
        .register_with_transport(spec(&row.id), spawn_fake_server(FakeServer::default()))
        .await
        .unwrap();
    assert_eq!(state.mcp.registered_count().await, 1);

    api.delete(&format!("/api/v1/integrations/{}", row.id))
        .await
        .is(StatusCode::NO_CONTENT);
    assert_eq!(state.mcp.registered_count().await, 0);
}
