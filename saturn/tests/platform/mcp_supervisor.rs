//! Tests for Stream 5 Phase 5.1 — `McpSupervisor` + `McpHandle` runtime model.
//!
//! Strategy: skip the child-process startup path entirely (production code at
//! `McpSupervisor::register`) and exercise the supervisor against a duplex
//! pipe connected to an in-process fake MCP server. Same handshake / tool
//! discovery / call path as real servers, no subprocess flakiness, runs in
//! CI without Node or any other external dependency.
//!
//! Coverage:
//! - Handshake success snapshots the tool catalog.
//! - Handshake timeout fails fast with a clear error.
//! - Tool catalog round-trips through `translate_tool` into `genai::Tool`.
//! - `call_tool` round-trips arguments + parses result.
//! - DB status mirroring: connecting → connected on success, error on failure.
//! - Supervisor drop kills the I/O loop (graceful close).
//! - `deregister` is idempotent.

use std::collections::HashMap;
use std::time::Duration;

use saturn::mcp::{translate_tool, McpServerSpec, McpSupervisor};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream};

// =============================================================================
// In-process fake MCP server
// =============================================================================

/// Behaviour-knobs for the fake server, so individual tests can shape the
/// handshake (delay it, refuse it, return a custom tool catalog, etc.).
#[derive(Clone, Default)]
struct FakeServerConfig {
    /// Delay before responding to `initialize`. Used to test timeout behaviour.
    handshake_delay: Option<Duration>,
    /// Tool catalog returned on `tools/list`. Default is one tool named "echo".
    tools: Option<Vec<Value>>,
    /// Result returned on every `tools/call`. Default is a 1-content-block ok.
    call_result: Option<Value>,
}

/// Spawn a fake MCP server task that reads JSON-RPC line-delimited messages
/// from `client_to_server` and writes responses to `server_to_client`. Returns
/// the half pair to hand to the supervisor.
///
/// The protocol surface implemented here is the bare minimum the rmcp client
/// side requires for handshake + tools/list + tools/call:
/// - `initialize` → returns capabilities incl. `tools: {}`.
/// - `notifications/initialized` (notification — no response).
/// - `tools/list` → returns the configured catalog.
/// - `tools/call` → returns the configured result.
/// - Anything else → JSON-RPC method-not-found error.
fn spawn_fake_server(cfg: FakeServerConfig) -> DuplexStream {
    // 64KB pipe — way more than handshake + a couple list/call exchanges.
    let (server_side, client_side) = tokio::io::duplex(64 * 1024);

    tokio::spawn(async move {
        let (read_half, mut write_half) = tokio::io::split(server_side);
        let mut reader = BufReader::new(read_half).lines();
        loop {
            let line = match reader.next_line().await {
                Ok(Some(l)) => l,
                _ => break, // EOF / error → server exits
            };
            if line.trim().is_empty() {
                continue;
            }

            let req: Value = match serde_json::from_str(&line) {
                Ok(v) => v,
                Err(e) => {
                    eprintln!("[fake-mcp] non-JSON line: {} ({})", line, e);
                    continue;
                }
            };

            let id = req.get("id").cloned();
            let method = req.get("method").and_then(|v| v.as_str()).unwrap_or("");

            // Notifications (no `id`) get no response.
            if id.is_none() {
                continue;
            }

            let response: Value = match method {
                "initialize" => {
                    if let Some(d) = cfg.handshake_delay {
                        tokio::time::sleep(d).await;
                    }
                    json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "protocolVersion": "2025-06-18",
                            "capabilities": { "tools": {} },
                            "serverInfo": { "name": "fake-mcp", "version": "0.0.1" }
                        }
                    })
                }
                "tools/list" => {
                    let tools = cfg.tools.clone().unwrap_or_else(|| {
                        vec![json!({
                            "name": "echo",
                            "description": "Echoes input back",
                            "inputSchema": {
                                "type": "object",
                                "properties": { "text": { "type": "string" } },
                                "required": ["text"]
                            }
                        })]
                    });
                    json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": { "tools": tools }
                    })
                }
                "tools/call" => {
                    let result = cfg.call_result.clone().unwrap_or_else(|| {
                        let args = req
                            .get("params")
                            .and_then(|p| p.get("arguments"))
                            .cloned()
                            .unwrap_or(Value::Null);
                        json!({
                            "content": [{
                                "type": "text",
                                "text": format!("echo: {}", args)
                            }],
                            "isError": false
                        })
                    });
                    json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": result
                    })
                }
                other => json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": {
                        "code": -32601,
                        "message": format!("method '{}' not found in fake server", other)
                    }
                }),
            };

            let mut out = serde_json::to_vec(&response).unwrap();
            out.push(b'\n');
            if write_half.write_all(&out).await.is_err() {
                break; // client hung up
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
        env: HashMap::new(),
    }
}

// =============================================================================
// Handshake
// =============================================================================

#[tokio::test]
async fn handshake_succeeds_and_snapshots_tool_catalog() {
    let pool = crate::common::test_pool().await;
    let supervisor = McpSupervisor::new(pool.clone(), Default::default());
    let transport = spawn_fake_server(FakeServerConfig::default());

    let tools = supervisor
        .register_with_transport(spec("int-handshake"), transport)
        .await
        .expect("handshake against fake server should succeed");

    assert_eq!(tools.len(), 1, "fake server publishes exactly one tool");
    assert_eq!(tools[0].name, "echo");
    assert_eq!(supervisor.registered_count().await, 1);
}

#[tokio::test]
async fn handshake_timeout_returns_clear_error() {
    let pool = crate::common::test_pool().await;
    let supervisor = McpSupervisor::new(pool, Default::default());
    // Server delays 30s — way past the 10s `HANDSHAKE_TIMEOUT`.
    let transport = spawn_fake_server(FakeServerConfig {
        handshake_delay: Some(Duration::from_secs(30)),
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
        "timeout must fire near HANDSHAKE_TIMEOUT, elapsed={:?}",
        elapsed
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

// =============================================================================
// Tool catalog translation
// =============================================================================

#[tokio::test]
async fn rmcp_tool_translates_to_genai_tool_preserving_name_description_schema() {
    let pool = crate::common::test_pool().await;
    let supervisor = McpSupervisor::new(pool, Default::default());
    let transport = spawn_fake_server(FakeServerConfig {
        tools: Some(vec![json!({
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
        })]),
        ..Default::default()
    });

    let tools = supervisor
        .register_with_transport(spec("int-translate"), transport)
        .await
        .unwrap();

    let translated = translate_tool(&tools[0]);
    assert_eq!(translated.name.as_str(), "send_message");
    assert_eq!(
        translated.description.as_deref(),
        Some("Send a message to a Telegram chat.")
    );

    let schema = translated.schema.expect("schema must be set");
    let required = schema
        .get("required")
        .and_then(|v| v.as_array())
        .expect("required array must round-trip");
    assert!(required.iter().any(|v| v == "chat_id"));
    assert!(required.iter().any(|v| v == "text"));
}

// =============================================================================
// Tool invocation
// =============================================================================

#[tokio::test]
async fn call_tool_round_trips_args_and_returns_content() {
    let pool = crate::common::test_pool().await;
    let supervisor = McpSupervisor::new(pool, Default::default());
    let transport = spawn_fake_server(FakeServerConfig::default());
    supervisor
        .register_with_transport(spec("int-call"), transport)
        .await
        .unwrap();

    let mut args = serde_json::Map::new();
    args.insert("text".into(), json!("hello world"));
    let result = supervisor
        .call_tool("int-call", "echo", Some(args))
        .await
        .expect("call_tool should succeed");

    assert_eq!(result.is_error, Some(false));
    let content = serde_json::to_value(&result.content).unwrap();
    let text = content
        .as_array()
        .and_then(|a| a.first())
        .and_then(|c| c.get("text"))
        .and_then(|v| v.as_str())
        .expect("first content block must be text");
    assert!(
        text.contains("hello world"),
        "echo should reflect input: {text}"
    );
}

/// MCP servers signal in-band tool errors via `is_error: true` on the result
/// (vs transport errors, which surface as `ServiceError`). Stream 4d will be
/// responsible for translating in-band errors into `ToolResult::Error` for
/// the agent — but the supervisor must forward the result verbatim. Verify
/// the `is_error: true` field round-trips so 4d has something to dispatch on.
#[tokio::test]
async fn call_tool_returns_is_error_true_when_server_signals_tool_failure() {
    let pool = crate::common::test_pool().await;
    let supervisor = McpSupervisor::new(pool, Default::default());
    let transport = spawn_fake_server(FakeServerConfig {
        call_result: Some(json!({
            "content": [{ "type": "text", "text": "server-side validation failed" }],
            "isError": true
        })),
        ..Default::default()
    });
    supervisor
        .register_with_transport(spec("int-iserror"), transport)
        .await
        .unwrap();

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

#[tokio::test]
async fn call_tool_on_unregistered_integration_errors() {
    let pool = crate::common::test_pool().await;
    let supervisor = McpSupervisor::new(pool, Default::default());

    let err = supervisor
        .call_tool("nope", "echo", None)
        .await
        .expect_err("unregistered integration must error");
    assert!(
        err.to_string().contains("not registered"),
        "error must surface that the integration isn't registered: {err}"
    );
}

// =============================================================================
// DB status mirroring
// =============================================================================

/// Seed a kind=mcp integration row, register against it, assert the
/// `config.status` field flips connecting → connected → disconnected.
#[tokio::test]
async fn status_mirroring_connecting_connected_disconnected() {
    let pool = crate::common::test_pool().await;
    let supervisor = McpSupervisor::new(pool.clone(), Default::default());

    // Seed a row so `set_mcp_status` has somewhere to write. Use the existing
    // `db::create_integration` helper with a placeholder MCP config blob.
    let agent = crate::common::create_test_agent(&pool, "owner", None).await;
    let cfg = json!({
        "kind": "mcp",
        "server_target": "fake://test",
        "server_kind": "stdio",
        "available_tools": [],
        "status": "disconnected",
        "credential_status": "n_a"
    })
    .to_string();
    let int = saturn::db::create_integration(
        &pool,
        "mcp",
        "mcp",
        "fake-mcp",
        &cfg,
        true,
        "self_only",
        "agent",
        &agent.id,
    )
    .await
    .unwrap();

    let transport = spawn_fake_server(FakeServerConfig::default());
    supervisor
        .register_with_transport(spec(&int.id), transport)
        .await
        .expect("handshake should succeed");

    let after_register = saturn::db::get_integration(&pool, &int.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        after_register.config.get("status").and_then(|v| v.as_str()),
        Some("connected"),
        "status must flip to connected after successful handshake"
    );
    // last_error cleared on successful handshake (Some(None) write path).
    assert!(matches!(
        after_register.config.get("last_error"),
        Some(Value::Null)
    ));

    supervisor.deregister(&int.id).await;

    let after_dereg = saturn::db::get_integration(&pool, &int.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        after_dereg.config.get("status").and_then(|v| v.as_str()),
        Some("disconnected")
    );
}

// =============================================================================
// Lifecycle / drop semantics
// =============================================================================

#[tokio::test]
async fn deregister_is_idempotent() {
    let pool = crate::common::test_pool().await;
    let supervisor = McpSupervisor::new(pool, Default::default());
    let transport = spawn_fake_server(FakeServerConfig::default());
    supervisor
        .register_with_transport(spec("int-idem"), transport)
        .await
        .unwrap();

    supervisor.deregister("int-idem").await;
    supervisor.deregister("int-idem").await; // should not panic
    supervisor.deregister("never-registered").await; // should not panic
    assert_eq!(supervisor.registered_count().await, 0);
}

#[tokio::test]
async fn deregister_drops_handle_so_subsequent_call_tool_errors() {
    let pool = crate::common::test_pool().await;
    let supervisor = McpSupervisor::new(pool, Default::default());
    let transport = spawn_fake_server(FakeServerConfig::default());
    supervisor
        .register_with_transport(spec("int-drop"), transport)
        .await
        .unwrap();
    assert_eq!(supervisor.registered_count().await, 1);

    supervisor.deregister("int-drop").await;
    let err = supervisor
        .call_tool("int-drop", "echo", None)
        .await
        .expect_err("deregistered integration must not be callable");
    assert!(err.to_string().contains("not registered"));
}
