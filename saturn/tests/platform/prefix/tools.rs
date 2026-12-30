//! The tool list is fixed for the epoch.

use super::kit::{call, calls, search, text, Talk, Wire, World};
use super::rewind::rewind;
use super::{pin_skill, told, verdict, WIRES};
use crate::common::{
    agent_row, exec, fork, scalar, wait_until, Tap, ToolResultExt, ToolRig, WAIT_DEADLINE,
};
use crate::support::attached_integration;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use saturn::credentials;
use saturn::db::{self, AgentStatus, Integration};
use saturn::mcp::remote::{RemoteAuthMode, RemoteSpec};
use serde_json::{json, Value};
use sqlx::SqlitePool;
use std::sync::{Arc, Mutex};
use wiremock::{matchers::method, Mock, MockServer, ResponseTemplate};

pub(super) fn http_tool(name: &str) -> Value {
    json!({"name":name, "url":"https://1.1.1.1/ping", "method":"POST", "auth_kind":"none",
        "body_schema":{"type":"object"}, "tool_name":name, "tool_description":"Pings."})
}

#[tokio::test]
async fn s06_http_integration_lifecycle_v8_v21() {
    for wire in WIRES {
        let world = World::new(wire).await;
        let pool = &world.state.pool;
        let mut talk = world.agent("Integrator").await;
        let create = call("create_http_integration", http_tool("ping_board"));
        talk.turn("add it", vec![create, search(), text("added")])
            .await;
        verdict(&mut talk, &[]);
        told(&talk, &[], "ping_board", 1);

        let row = db::get_integrations_for_agent(pool, &talk.id).await;
        let id = row.unwrap().remove(0).id;
        let volume = json!({"type":"object", "properties":{"volume":{"type":"integer"}}});
        let edit = json!({"config_patch":{"kind":"http", "body_schema":volume}});
        let uri = format!("/api/v1/agents/{}/integrations/{id}", talk.id);
        world.api.put(&uri, edit).await.ok();
        talk.turn("the user edited it", vec![text("ok")]).await;
        verdict(&mut talk, &[]);
        told(&talk, &[], "volume", 1);

        let detach = format!("{uri}/attachment");
        world.api.delete(&detach).await.ok();
        talk.turn("the user detached it", vec![text("ok")]).await;
        verdict(&mut talk, &[]);
        told(&talk, &[], "ping_board", 3);

        let mut talk = world.agent("Borrower").await;
        let owner = world.agent("Owner").await;
        let rig = ToolRig::new(pool);
        let made = rig.run(&owner.id, "create_http_integration", http_tool("relay"));
        let id = made.await.ok()["integration_id"].clone();
        let attach = call("attach_integration", json!({"integration_id":id}));
        talk.turn("borrow it", vec![attach, text("ok")]).await;
        let gone = db::delete_integration(pool, id.as_str().unwrap()).await;
        assert!(gone.unwrap());
        talk.turn("the owner deleted it", vec![text("ok")]).await;
        verdict(&mut talk, &[]);
        told(&talk, &[], "relay", 2);
    }
}

#[tokio::test]
async fn s06_a_discord_sender_starts_to_reply_v21() {
    for wire in WIRES {
        let world = World::new(wire).await;
        let pool = &world.state.pool;
        let mut talk = world.agent("Announcer").await;
        let mut config = http_tool("announce");
        config["common_install"] = json!({"slug":"discord"});
        let row = attached_integration(pool, &talk.id, "http", "chat", config.clone()).await;
        talk.turn("hello", vec![text("hi")]).await;
        config["common_install"]["discord_mode"] = json!("both");
        let config = config.to_string();
        let updated = db::update_integration(pool, &row.id, None, Some(&config), None).await;
        assert!(updated.unwrap().is_some());
        talk.turn("next", vec![text("ok")]).await;
        verdict(&mut talk, &[]);
        told(&talk, &[], "reply_to", 1);
    }
}

type Catalog = Arc<Mutex<Option<Vec<Value>>>>;

/// A remote MCP server attached to one agent. It answers a call with its first
/// title and the tool, and everything with 401 while it has no catalog.
pub(super) struct McpServer {
    pub row: Integration,
    url: String,
    catalog: Catalog,
}

async fn serve(State((server, catalog)): State<(String, Catalog)>, body: String) -> Response {
    let Some(tools) = catalog.lock().unwrap().clone() else {
        return (StatusCode::UNAUTHORIZED, [("www-authenticate", "Bearer")]).into_response();
    };
    let request: Value = serde_json::from_str(&body).unwrap();
    // Notifications have no id and get no answer.
    let Some(id) = request.get("id") else {
        return StatusCode::ACCEPTED.into_response();
    };
    let result = match request["method"].as_str() {
        Some("initialize") => json!({"protocolVersion":"2025-06-18",
            "capabilities":{"tools":{}}, "serverInfo":{"name":"fake", "version":"1"}}),
        Some("tools/call") => {
            let tool = request["params"]["name"].as_str().unwrap();
            let ran = format!("ran {server}/{tool}");
            json!({"content":[{"type":"text", "text":ran}]})
        }
        _ => json!({ "tools": tools }),
    };
    axum::Json(json!({"jsonrpc":"2.0", "id":id, "result":result})).into_response()
}

impl McpServer {
    pub async fn attached_to(talk: &Talk, title: &str) -> Self {
        let catalog = Catalog::default();
        let router = axum::Router::new()
            .route("/mcp", axum::routing::post(serve))
            .with_state((title.to_string(), catalog.clone()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let config = json!({"kind":"mcp", "server_kind":"http", "server_target":url,
            "auth":"oauth"});
        let pool = &talk.world.state.pool;
        let row = attached_integration(pool, &talk.id, "mcp", title, config).await;
        Self { row, url, catalog }
    }

    /// Has Saturn connect while the server offers `tools`, or asks for
    /// authorization.
    pub async fn connect(&self, world: &World, tools: Option<&[&str]>) {
        let tool = |name: &&str| json!({"name":name, "inputSchema":{"type":"object"}});
        let catalog = tools.map(|names| names.iter().map(tool).collect());
        *self.catalog.lock().unwrap() = catalog;
        let spec = RemoteSpec {
            integration_id: self.row.id.clone(),
            url: self.url.clone(),
            auth: RemoteAuthMode::OAuth,
            credential_key: (*world.state.credential_key).clone(),
            url_secrets: Default::default(),
        };
        let connected = world.state.mcp.register_remote(spec).await;
        assert_eq!(connected.is_ok(), tools.is_some(), "{connected:?}");
    }
}

/// Whatever happened since the last turn, the tool list is as it was.
async fn step(talk: &mut Talk) {
    talk.turn("next", vec![text("ok")]).await;
    verdict(talk, &[]);
}

#[tokio::test]
async fn s07_mcp_connects_late_asks_for_authorization_and_is_renamed_v9_v21() {
    for wire in WIRES {
        let world = World::new(wire).await;
        let pool = &world.state.pool;
        let mut talk = world.agent("Connected").await;
        let server = McpServer::attached_to(&talk, "notes").await;
        step(&mut talk).await;
        let tools = ["list", "read", "old_list"];
        server.connect(&world, Some(&tools)).await;
        step(&mut talk).await;
        server.connect(&world, None).await;
        step(&mut talk).await;
        let tools = ["old_list", "read", "list"];
        server.connect(&world, Some(&tools)).await;
        step(&mut talk).await;

        // Two servers that both offer a name leave it with neither.
        let rival = McpServer::attached_to(&talk, "notes_old").await;
        rival.connect(&world, Some(&["list"])).await;
        step(&mut talk).await;
        let renamed = db::update_integration(pool, &server.row.id, Some("journal"), None, None);
        assert!(renamed.await.unwrap().is_some());
        step(&mut talk).await;
        told(&talk, &[], "mcp_notes_list", 1);
    }
}

/// Whether the attachment table is out of reach.
async fn parked(pool: &SqlitePool) -> bool {
    let sql = "SELECT COUNT(*) FROM sqlite_master WHERE name = 'parked'";
    scalar::<i64>(pool, sql, &[]).await == 1
}

async fn repair(pool: &SqlitePool) {
    if parked(pool).await {
        exec(pool, "ALTER TABLE parked RENAME TO agent_integrations", &[]).await;
    }
}

#[tokio::test]
async fn s07_a_failed_integration_read_v22() {
    for wire in WIRES {
        let world = World::new(wire).await;
        let pool = &world.state.pool;
        let mut talk = world.agent("Unlucky").await;
        attached_integration(pool, &talk.id, "http", "ping", http_tool("ping_board")).await;
        step(&mut talk).await;
        exec(pool, "ALTER TABLE agent_integrations RENAME TO parked", &[]).await;
        let (answered, waiting, id) = (pool.clone(), pool.clone(), talk.id.clone());
        // A turn that retries the read waits for the repair instead.
        let retried = tokio::spawn(async move {
            while parked(&waiting).await
                && agent_row(&waiting, &id).await.status != AgentStatus::Reconnecting
            {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            repair(&waiting).await;
        });
        let reply = text("ok").after(async move { repair(&answered).await });
        talk.turn("during a database hiccup", vec![reply]).await;
        retried.await.unwrap();
        step(&mut talk).await;

        let (failing, failed) = (pool.clone(), pool.clone());
        let ping = call("ping_board", json!({})).after(async move {
            let park = "ALTER TABLE agent_integrations RENAME TO parked";
            exec(&failing, park, &[]).await;
        });
        let reply = text("ok").after(async move { repair(&failed).await });
        talk.turn("ping", vec![ping, reply]).await;
        verdict(&mut talk, &[]);
        let result = talk.canon().messages.last().unwrap().to_string();
        assert!(result.contains("could not be read just now"), "{result}");
        // The same call resolves again; the rule keeps it from being sent.
        deny(pool, "auto", "^ping_board").await;
        let result = result_of(&mut talk, "ping_board", json!({})).await;
        assert!(result.contains("deny rule"), "{result}");
    }
}

/// What is attached mid-epoch is not sent, so its size cannot stop a turn.
#[tokio::test]
async fn s07_a_tool_list_too_big_to_send_fails_no_turn_of_a_stored_epoch() {
    for wire in WIRES {
        let world = World::new(wire).await;
        let mut talk = world.agent("Hoarder").await;
        step(&mut talk).await;
        let tool = |n: usize| {
            json!({"name":format!("tool_{n}"), "inputSchema":{"type":"object"},
                "description":"Fills a page. ".repeat(2_000)})
        };
        let catalog = json!((0..200).map(tool).collect::<Vec<_>>()).to_string();
        let config = json!({"tool_definitions":catalog, "status":"connected"});
        attached_integration(&world.state.pool, &talk.id, "mcp", "big", config).await;
        let before = talk.last().body.to_string().len();
        step(&mut talk).await;
        told(&talk, &[], "`tool:mcp_big_tool_199`", 1);
        let grown = talk.last().body.to_string().len() - before;
        assert!(grown < 20_000, "{grown}");
    }
}

/// Has the agent call `tool`; returns the message with its result.
async fn result_of(talk: &mut Talk, tool: &str, args: Value) -> String {
    let replies = vec![call(tool, args), text("ok")];
    talk.turn("use it", replies).await;
    verdict(talk, &[]);
    talk.canon().messages.last().unwrap().to_string()
}

/// What `name` answers by its own name and through `use_tool`.
async fn both(talk: &mut Talk, name: &str) -> [String; 2] {
    let wrapped = json!({"name":format!("tool:{name}"), "arguments":{}});
    [
        result_of(talk, name, json!({})).await,
        result_of(talk, "use_tool", wrapped).await,
    ]
}

async fn deny(pool: &SqlitePool, mode: &str, pattern: &str) {
    let rules = json!({"deny":[pattern]}).to_string();
    for (key, value) in [("mode", mode), ("rules", rules.as_str())] {
        let key = format!("tool_approval_{key}");
        db::set_setting(pool, &key, value).await.unwrap();
    }
}

#[track_caller]
fn all(answers: &[String], text: &str) {
    for answer in answers {
        assert!(answer.contains(text), "{text}: {answer}");
    }
}

const NAME: &str = "mcp_notes_list";

/// An agent whose server `notes` came after its tool list was fixed.
async fn late(world: &Arc<World>) -> (Talk, McpServer) {
    let mut talk = world.agent("Late").await;
    step(&mut talk).await;
    let server = McpServer::attached_to(&talk, "notes").await;
    server.connect(world, Some(&["list", "old_list"])).await;
    (talk, server)
}

/// The calls of history entries, by the names and with the arguments shown.
fn shown(entries: &[Value]) -> Vec<(&str, &Value)> {
    let parts = entries
        .iter()
        .filter_map(|entry| entry["content"].as_array());
    let calls = parts.flatten().filter_map(|part| part.get("ToolCall"));
    calls
        .map(|call| (call["fn_name"].as_str().unwrap(), &call["fn_arguments"]))
        .collect()
}

/// Approval sees the tool and not the way it was called; a package of its name,
/// or one that a backup names like the call, is another thing; and history
/// shows the tool that ran.
#[tokio::test]
async fn s07_a_late_tool_is_judged_and_shown_as_itself() {
    for wire in WIRES {
        let world = World::new(wire).await;
        let pool = &world.state.pool;
        let package = "INSERT INTO tool_packages (name, revision, description, input_schema, \
                       requirements, idle_since, archive) \
                       VALUES (?1, ?1, 'A namesake.', '{}', '{}', unixepoch(), X'00')";
        for name in [NAME, "tool:mcp_notes_list"] {
            exec(pool, package, &[name]).await;
        }
        let (mut talk, _server) = late(&world).await;
        all(&both(&mut talk, NAME).await, "ran notes/list");
        told(&talk, &[], "- `tool:mcp_notes_list`", 1);
        let schema = result_of(&mut talk, "use_tool", json!({"name":"tool:mcp_notes_list"}));
        let schema = schema.await;
        assert!(schema.contains("input_schema"), "{schema}");
        let listed = json!({"name":"tool:read_file", "arguments":{"path":"x"}});
        let refused = result_of(&mut talk, "use_tool", listed).await;
        assert!(refused.contains("call it directly"), "{refused}");

        let mut tap = Tap::new(&world.state.events, &[&talk.id]);
        let args = json!({"text":"hi"});
        let wrapped = json!({"name":"tool:mcp_notes_list", "arguments":args});
        result_of(&mut talk, "use_tool", wrapped).await;
        let live = tap.drain_history();
        assert_eq!(shown(&live), [(NAME, &args)]);
        let uri = format!("/api/v1/agents/{}/history?limit=100&order=asc", talk.id);
        let stored = world.api.get(&uri).await.ok();
        let stored = shown(stored.as_array().unwrap());
        assert_eq!(stored.last(), Some(&(NAME, &args)));

        let package = json!({"name":NAME, "arguments":{}});
        deny(pool, "auto", "^use_tool").await;
        all(&both(&mut talk, NAME).await, "auto mode: classifier");
        let refused = result_of(&mut talk, "use_tool", package.clone()).await;
        assert!(refused.contains("deny rule"), "{refused}");
        deny(pool, "auto", "^mcp_notes_list").await;
        all(&both(&mut talk, NAME).await, "deny rule");
        let refused = result_of(&mut talk, "use_tool", package.clone()).await;
        assert!(refused.contains("call it as `tool:"), "{refused}");
        deny(pool, "off", "^$").await;
        let refused = result_of(&mut talk, "use_tool", package).await;
        assert!(refused.contains("call it as `tool:"), "{refused}");
    }
}

#[tokio::test]
async fn s07_a_late_tool_follows_the_connection_of_its_server() {
    for wire in WIRES {
        let world = World::new(wire).await;
        let pool = &world.state.pool;
        let (mut talk, server) = late(&world).await;
        server.connect(&world, None).await;
        all(&both(&mut talk, NAME).await, "needs authorization");
        world.state.mcp.deregister(&server.row.id).await;
        let set = db::set_mcp_status(pool, &server.row.id, "connecting", None);
        set.await.unwrap();
        all(&both(&mut talk, NAME).await, "is not connected");
        // An epoch that starts now offers what the server last did.
        let mut other = world.agent("Reader").await;
        let attached = db::create_agent_integration(pool, &other.id, &server.row.id);
        attached.await.unwrap();
        step(&mut other).await;
        assert!(other.canon().tools.to_string().contains(NAME));
        server.connect(&world, Some(&["list"])).await;
        for talk in [&mut talk, &mut other] {
            all(&both(talk, NAME).await, "ran notes/list");
        }
    }
}

/// A name an agent was given means the same tool until the tool is gone.
#[tokio::test]
async fn s07_a_late_tool_survives_a_rename_and_ends_with_its_attachment() {
    for wire in WIRES {
        let world = World::new(wire).await;
        let pool = &world.state.pool;
        let (mut talk, server) = late(&world).await;
        all(&both(&mut talk, NAME).await, "ran notes/list");
        let mut other = world.agent("Reader").await;
        let attached = db::create_agent_integration(pool, &other.id, &server.row.id);
        attached.await.unwrap();
        step(&mut other).await;

        let renamed = db::update_integration(pool, &server.row.id, Some("journal"), None, None);
        assert!(renamed.await.unwrap().is_some());
        for talk in [&mut talk, &mut other] {
            all(&both(talk, NAME).await, "ran notes/list");
            all(
                &both(talk, "mcp_notes_old_list").await,
                "ran notes/old_list",
            );
        }

        let rival = McpServer::attached_to(&other, "journal_old").await;
        rival.connect(&world, Some(&["list"])).await;
        let mut third = world.agent("Borrower").await;
        step(&mut third).await;
        let foreign = both(&mut third, "mcp_journal_old_list").await;
        all(&foreign, "Unknown tool: mcp_journal_old_list");
        let attach = call("attach_integration", json!({"integration_id":rival.row.id}));
        let list = json!({"name":"tool:mcp_journal_old_list", "arguments":{}});
        let replies = vec![attach, call("use_tool", list), text("ok")];
        third.turn("borrow it", replies).await;
        verdict(&mut third, &[]);
        let result = third.canon().messages.last().unwrap().to_string();
        assert!(result.contains("ran journal_old/list"), "{result}");
        told(&third, &[], "- `tool:mcp_journal_old_list`", 1);
        all(
            &both(&mut other, "mcp_notes_old_list").await,
            "of the same name",
        );
        all(&both(&mut other, NAME).await, "ran notes/list");

        exec(pool, "DELETE FROM agent_integrations", &[]).await;
        all(&both(&mut other, NAME).await, "not authorized to call it");
        all(&both(&mut talk, NAME).await, "Unknown tool: mcp_notes_list");
        told(&talk, &[], "No longer available: `mcp_notes_list`", 1);
    }
}

#[tokio::test]
async fn s07_a_call_does_not_outlive_the_attachment_of_its_tool() {
    for wire in WIRES {
        let world = World::new(wire).await;
        let pool = &world.state.pool;
        let (mut talk, _server) = late(&world).await;
        attached_integration(pool, &talk.id, "http", "ping", http_tool("ping_board")).await;
        let detach = "CREATE TRIGGER detach AFTER UPDATE OF workstream ON agents
                      BEGIN DELETE FROM agent_integrations; END";
        exec(pool, detach, &[]).await;
        let wait = ("enter_workstream", json!({"workstream_id":"w"}));
        let both = calls(vec![wait, (NAME, json!({})), ("ping_board", json!({}))]);
        talk.turn("use them", vec![both, text("ok")]).await;
        verdict(&mut talk, &[]);
        let sent = talk.canon().text();
        assert_eq!(
            sent.matches("not authorized to call it").count(),
            2,
            "{sent}"
        );
        assert!(!sent.contains("ran notes/list"), "{sent}");
    }
}

#[tokio::test]
async fn s07_an_approval_does_not_outlive_the_attachment_of_its_tool() {
    allow_local_urls();
    for wire in WIRES {
        let world = World::new(wire).await;
        world.tune(move |ctx| Arc::make_mut(&mut ctx.resolved_tiers).cheap = wire.model().into());
        let pool = &world.state.pool;
        let board = MockServer::start().await;
        let mut talk = world.agent("Poster").await;
        let mut config = http_tool("ping_board");
        config["url"] = json!(board.uri());
        attached_integration(pool, &talk.id, "http", "Board", config).await;
        deny(pool, "auto", "^$").await;
        world.allow_after(async {});
        result_of(&mut talk, "ping_board", json!({})).await;
        assert_eq!(board.received_requests().await.unwrap().len(), 1);

        for (lost, refusal) in [
            (
                "ALTER TABLE agent_integrations RENAME TO parked",
                "could not be read just now",
            ),
            (
                "DELETE FROM agent_integrations",
                "not authorized to call it",
            ),
        ] {
            let stored = pool.clone();
            world.allow_after(async move {
                exec(&stored, lost, &[]).await;
            });
            let refused = result_of(&mut talk, "ping_board", json!({})).await;
            assert!(refused.contains(refusal), "{refused}");
            repair(pool).await;
        }
        assert_eq!(board.received_requests().await.unwrap().len(), 1);
    }
}

#[tokio::test]
async fn s07_a_late_tool_works_in_a_fork_and_in_the_next_epoch() {
    for wire in WIRES {
        let world = World::new(wire).await;
        let pool = &world.state.pool;
        let (mut talk, _server) = late(&world).await;
        all(&both(&mut talk, NAME).await, "ran notes/list");
        let target = agent_row(pool, &talk.id).await;
        let last = db::get_latest_history_rowid(pool, &talk.id).await;
        let id = fork(pool, "Late", &target, last.unwrap()).await.id;
        all(
            &both(&mut talk.continued_by(&id), NAME).await,
            "ran notes/list",
        );

        assert!(!talk.canon().tools.to_string().contains(NAME));
        let uri = format!("/api/v1/agents/{}", talk.id);
        let edit = json!({"system_prompt":"Answer in haiku."});
        world.api.put(&uri, edit).await.ok();
        world.allow_new_prompt();
        all(&both(&mut talk, NAME).await, "ran notes/list");
        assert!(talk.canon().tools.to_string().contains(NAME));
    }
}

#[tokio::test]
async fn s07_an_interrupted_late_tool_is_answered_by_its_name() {
    let world = World::new(Wire::Anthropic).await;
    let pool = &world.state.pool;
    let (mut talk, _server) = late(&world).await;
    let uri = format!("/api/v1/agents/{}/priority", talk.id);
    let (api, stored) = (world.api.clone(), pool.clone());
    let barge_in = async move {
        // Once the calls are stored, their round runs.
        tokio::spawn(async move {
            let sql = "SELECT COUNT(*) FROM agent_history WHERE message_json LIKE '%sleep 30%'";
            wait_until("the calls", WAIT_DEADLINE, || async {
                scalar::<i64>(&stored, sql, &[]).await == 1
            })
            .await;
            api.post(&uri, json!({"payload":"urgent-news"})).await
        });
    };
    let list = json!({"name":"tool:mcp_notes_list", "arguments":{}});
    let round = calls(vec![
        ("bash", json!({"command":"sleep 30"})),
        ("use_tool", list),
    ]);
    talk.turn("wait, then list", vec![round.after(barge_in)])
        .await;
    talk.turn("go on", vec![text("on it")]).await;
    verdict(&mut talk, &[]);
    let sent = json!(talk.canon().messages).to_string();
    let answer = "Tool 'mcp_notes_list' was interrupted by";
    assert!(sent.contains(answer), "{sent}");
}

fn allow_local_urls() {
    // SAFETY: never unset, and no test in this binary expects the SSRF guard
    // to reject a URL.
    unsafe { std::env::set_var(saturn::tools::ssrf_guard::TEST_BYPASS_ENV, "1") };
}

/// Method, path, `Authorization` and body of every request `server` got.
async fn requests(server: &MockServer) -> Vec<[String; 4]> {
    let requests = server.received_requests().await.unwrap();
    let parts = |it: &wiremock::Request| {
        [
            it.method.to_string(),
            it.url.path().to_string(),
            it.headers["authorization"].to_str().unwrap().to_string(),
            String::from_utf8(it.body.clone()).unwrap(),
        ]
    };
    requests.iter().map(parts).collect()
}

/// It sends one and the same request, credential included, and is refused for
/// the same reasons.
#[tokio::test]
async fn s07_a_late_http_tool_is_called_through_use_tool_as_itself() {
    allow_local_urls();
    for wire in WIRES {
        let world = World::new(wire).await;
        let pool = &world.state.pool;
        let board = MockServer::start().await;
        let pong = ResponseTemplate::new(200).set_body_string("pong");
        let served = Mock::given(method("POST")).respond_with(pong);
        served.mount(&board).await;
        let mut talk = world.agent("Poster").await;
        step(&mut talk).await;

        let secret = credentials::encrypt(&world.state.credential_key, "board-secret");
        let user = db::create_or_get_user_by_name(pool, "keeper");
        let user = user.await.unwrap().id;
        let made = db::create_credential(pool, &user, "BOARD", secret);
        made.await.unwrap();
        let mut config = http_tool("ping_board");
        config["url"] = json!(format!("{}/ping", board.uri()));
        config["auth_kind"] = json!("bearer");
        config["credential_lookup_name"] = json!("BOARD");
        let row = attached_integration(pool, &talk.id, "http", "Board", config.clone()).await;

        let sent = ["POST", "/ping", "Bearer board-secret", "{}"].map(String::from);
        let answers = both(&mut talk, "ping_board").await;
        all(&answers, "pong");
        assert!(answers.iter().all(|it| !it.contains("board-secret")));
        assert_eq!(requests(&board).await, vec![sent.clone(); 2]);
        config["tool_name"] = json!("notify_board");
        let config = config.to_string();
        let renamed = db::update_integration(pool, &row.id, None, Some(&config), None);
        assert!(renamed.await.unwrap().is_some());
        all(&both(&mut talk, "ping_board").await, "pong");
        assert_eq!(requests(&board).await, vec![sent; 4]);

        deny(pool, "auto", "^notify_board").await;
        all(&both(&mut talk, "ping_board").await, "deny rule");
        deny(pool, "off", "^$").await;
        exec(pool, "DELETE FROM credentials", &[]).await;
        all(&both(&mut talk, "ping_board").await, "it doesn't exist yet");
        exec(pool, "DELETE FROM agent_integrations", &[]).await;
        all(&both(&mut talk, "ping_board").await, "Unknown tool");
        assert_eq!(requests(&board).await.len(), 4);
    }
}

/// Has `talk` start over with the skill tools listed as in builds that offered
/// the inline mode, as it was before the upgrade: told of nothing newer.
async fn begin_with_the_inline_mode(talk: &mut Talk) {
    let pool = &talk.world.state.pool.clone();
    talk.turn("hello", vec![text("hi")]).await;
    let row = db::get_prefix(pool, &talk.id).await.unwrap().unwrap();
    let mut body: Value = serde_json::from_str(&row.tools).unwrap();
    for tool in body["tools"].as_array_mut().unwrap() {
        if tool["name"] == "use_skill" {
            let modes = json!(["isolated", "contextual", "inline"]);
            tool["schema"]["properties"]["mode"]["enum"] = modes;
            tool["description"] = json!("Runs a skill. \"inline\": in your OWN context.");
        } else if tool["name"] == "read_skill" {
            let inputs = tool["schema"]["properties"].as_object_mut().unwrap();
            inputs.remove("file").unwrap();
        }
    }
    let body = body.to_string();
    let digest = format!("inline-{}", talk.id);
    let sql = "INSERT INTO prefix_blobs VALUES (?, ?)";
    exec(pool, sql, &[&digest, &body]).await;
    let sql = "UPDATE agent_prefix SET tools_digest = ?, sent_adapter = NULL, sent_len = NULL,
               sent_chain = NULL WHERE agent_id = ?";
    exec(pool, sql, &[&digest, &talk.id]).await;

    // What the newer build says of its tools, for the older one to know already.
    talk.turn("probe", vec![text("ok")]).await;
    let sql = "SELECT json_extract(notice, '$.value') FROM agent_history
               WHERE agent_id = ? AND notice IS NOT NULL ORDER BY seq DESC LIMIT 1";
    let known = scalar::<String>(pool, sql, &[&talk.id]).await;
    let sql = "DELETE FROM agent_history WHERE agent_id = ?";
    exec(pool, sql, &[&talk.id]).await;
    let sql = "UPDATE agent_prefix SET baked = json_set(baked, '$.tools', json(?)),
               sent_adapter = NULL, sent_len = NULL, sent_chain = NULL WHERE agent_id = ?";
    exec(pool, sql, &[&known, &talk.id]).await;
    talk.seen.clear();
    talk.judged = 0;
}

#[tokio::test]
async fn s66_a_conversation_that_lists_the_inline_mode_keeps_its_list_until_a_new_prompt() {
    for wire in WIRES {
        let world = World::new(wire).await;
        let pool = &world.state.pool;
        let mut talk = world.agent("Veteran").await;
        pin_skill(pool, &talk.id, "tidy").await;
        let dir = std::path::Path::new(&world.state.config.skills.dir).join("tidy");
        std::fs::create_dir(&dir).unwrap();
        let markdown = "---\nname: tidy\ndescription: d\n---\nSweep the floor.\n";
        std::fs::write(dir.join("SKILL.md"), markdown).unwrap();
        std::fs::write(dir.join("rooms.md"), "Kitchen first.").unwrap();
        begin_with_the_inline_mode(&mut talk).await;
        talk.turn("before the upgrade", vec![text("ok")]).await;
        let listed = talk.canon().tools;
        assert!(listed.to_string().contains("inline"), "{wire:?}");
        told(&talk, &[], "Your tools changed", 0);

        let sql = "UPDATE agent_prefix SET baked = json_remove(baked, '$.tools')
                   WHERE agent_id = ?";
        exec(pool, sql, &[&talk.id]).await;
        world.restart();
        let inline = call("use_skill", json!({"name":"tidy", "mode":"inline"}));
        let read = call("read_skill", json!({"name":"tidy"}));
        let open = call("read_skill", json!({"name":"tidy", "file":"rooms.md"}));
        talk.turn("tidy up", vec![inline, text("oh")]).await;
        let sent = talk.canon();
        let refusal = sent.messages.last().unwrap().to_string();
        assert!(refusal.contains("read_skill"), "{refusal}");
        assert!(!refusal.contains("Sweep"), "{refusal}");
        let asked = talk.seen.len();
        let replies = vec![read, open, text("swept")];
        talk.turn("then read it", replies).await;
        let sent = talk.canon();
        let steps = sent.text();
        assert!(steps.contains("Sweep the floor."), "{steps}");
        assert!(steps.contains("Kitchen first."), "{steps}");
        let forks = "SELECT COUNT(*) FROM agents WHERE ephemeral_parent_id = ?";
        assert_eq!(scalar::<i64>(pool, forks, &[&talk.id]).await, 0);
        assert_eq!(sent.tools, listed, "{wire:?}");
        verdict(&mut talk, &[]);
        for news in [
            "Your tools changed",
            "- `use_skill`: \"Run a procedural skill in a fork",
            "- `read_skill`: \"Show a skill's full procedure",
            "Return only this supporting file's text",
        ] {
            told(&talk, &[], news, 1);
        }

        let latest = db::get_latest_history_rowid(pool, &talk.id).await.unwrap();
        let host = agent_row(pool, &talk.id).await;
        let copy = fork(pool, "Veteran", &host, latest).await;
        let mut copy = talk.continued_by(&copy.id);
        copy.turn("carry on", vec![text("ok")]).await;
        verdict(&mut copy, &[]);
        told(&copy, &[], "Your tools changed", 1);
        rewind(&mut talk, "then read it", asked).await;
        talk.turn("read it later", vec![text("ok")]).await;
        verdict(&mut talk, &[]);
        told(&talk, &[], "Your tools changed", 1);
        assert_eq!(talk.canon().tools, listed, "{wire:?}");

        db::set_setting(pool, "system_prompt_addendum", "edited")
            .await
            .unwrap();
        world.allow_new_prompt();
        talk.turn("go on", vec![text("ok")]).await;
        let offers = |tools: &Value| tools.to_string().contains("in your OWN context");
        assert!(offers(&listed) && !offers(&talk.canon().tools), "{wire:?}");
        verdict(&mut talk, &[]);
    }
}
