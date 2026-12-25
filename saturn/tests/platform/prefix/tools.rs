//! The tool list is fixed for the epoch.

use super::kit::{call, search, text, Talk, World};
use super::{cause, told, verdict, Cause, Part, WIRES};
use crate::common::{agent_row, exec, scalar, ToolResultExt, ToolRig};
use crate::support::attached_integration;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use saturn::db::{self, AgentStatus, Integration};
use saturn::mcp::remote::{RemoteAuthMode, RemoteSpec};
use serde_json::{json, Value};
use sqlx::SqlitePool;
use std::sync::{Arc, Mutex};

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
        let listed = cause("V8", Part::Tools, "ping_board");
        let create = call("create_http_integration", http_tool("ping_board"));
        talk.turn("add it", vec![create, search(), text("added")])
            .await;
        verdict(&mut talk, &[listed]);
        told(&talk, &["V8"], "ping_board", 1);

        let row = db::get_integrations_for_agent(pool, &talk.id).await;
        let id = row.unwrap().remove(0).id;
        let volume = json!({"type":"object", "properties":{"volume":{"type":"integer"}}});
        let edit = json!({"config_patch":{"kind":"http", "body_schema":volume}});
        let uri = format!("/api/v1/agents/{}/integrations/{id}", talk.id);
        world.api.put(&uri, edit).await.ok();
        talk.turn("the user edited it", vec![text("ok")]).await;
        verdict(&mut talk, &[cause("V21", Part::Tools, "volume")]);
        told(&talk, &["V21"], "volume", 1);

        let detach = format!("{uri}/attachment");
        world.api.delete(&detach).await.ok();
        talk.turn("the user detached it", vec![text("ok")]).await;
        verdict(&mut talk, &[listed]);
        told(&talk, &["V8", "V21"], "ping_board", 3);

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
        verdict(&mut talk, &[cause("V8", Part::Tools, "relay")]);
        told(&talk, &["V8"], "relay", 2);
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
        verdict(&mut talk, &[cause("V21", Part::Tools, "reply_to")]);
    }
}

type Catalog = Arc<Mutex<Option<Vec<Value>>>>;

/// A remote MCP server attached to one agent; without a catalog it answers 401.
pub(super) struct McpServer {
    pub row: Integration,
    url: String,
    catalog: Catalog,
}

async fn serve(State(catalog): State<Catalog>, body: String) -> Response {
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
        _ => json!({ "tools": tools }),
    };
    axum::Json(json!({"jsonrpc":"2.0", "id":id, "result":result})).into_response()
}

impl McpServer {
    pub async fn attached_to(talk: &Talk, title: &str) -> Self {
        let catalog = Catalog::default();
        let router = axum::Router::new()
            .route("/mcp", axum::routing::post(serve))
            .with_state(catalog.clone());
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

async fn step(talk: &mut Talk, causes: &[Cause]) {
    talk.turn("next", vec![text("ok")]).await;
    verdict(talk, causes);
}

#[tokio::test]
async fn s07_mcp_connects_late_asks_for_authorization_and_is_renamed_v9_v21() {
    for wire in WIRES {
        let world = World::new(wire).await;
        let pool = &world.state.pool;
        let mut talk = world.agent("Connected").await;
        let server = McpServer::attached_to(&talk, "notes").await;
        let listed = cause("V9", Part::Tools, "mcp_notes_list");
        step(&mut talk, &[]).await;
        let tools = ["list", "read", "old_list"];
        server.connect(&world, Some(&tools)).await;
        step(&mut talk, &[listed]).await;
        server.connect(&world, None).await;
        step(&mut talk, &[listed]).await;
        let tools = ["old_list", "read", "list"];
        server.connect(&world, Some(&tools)).await;
        step(&mut talk, &[listed]).await;

        // Two servers that both offer a name leave it with neither.
        let rival = McpServer::attached_to(&talk, "notes_old").await;
        rival.connect(&world, Some(&["list"])).await;
        let ambiguous = cause("V21", Part::Tools, "mcp_notes_old_list");
        step(&mut talk, &[ambiguous]).await;
        let renamed = db::update_integration(pool, &server.row.id, Some("journal"), None, None);
        assert!(renamed.await.unwrap().is_some());
        step(&mut talk, &[cause("V21", Part::Tools, "mcp_journal")]).await;
        told(&talk, &["V9", "V21"], "mcp_notes_list", 1);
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
        step(&mut talk, &[]).await;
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
        step(&mut talk, &[cause("V22", Part::Tools, "ping_board")]).await;
    }
}
