//! Remote MCP over Streamable HTTP with OAuth 2.1, end to end against a mock
//! authorization server and a mock MCP server (both wiremock on loopback).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::http::{Method, StatusCode};
use base64::Engine as _;
use saturn::api::AppState;
use saturn::db;
use saturn::events::{EventBus, SystemEvent};
use saturn::mcp::remote::{oauth::Grant, waiters};
use saturn::mcp::remote::{RemoteAuthMode, RemoteSpec};
use saturn::mcp::{McpError, McpSupervisor, McpTiming};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

use super::support::{seed_attached, status_of};
use crate::common::{self, drain, exec, scalar, Api, Reply};
mod google;

#[derive(Clone, Default)]
struct Provider {
    valid: Arc<Mutex<Vec<String>>>,
    challenge: Arc<Mutex<Option<String>>>,
    revoked: Arc<Mutex<Vec<String>>>,
    refreshes: Arc<Mutex<u32>>,
    unavailable: Arc<Mutex<bool>>,
    mcp_unavailable: Arc<Mutex<bool>>,
}

struct McpEndpoint {
    provider: Provider,
    resource_metadata: String,
}

impl Respond for McpEndpoint {
    fn respond(&self, req: &Request) -> ResponseTemplate {
        if *self.provider.mcp_unavailable.lock().unwrap() {
            return ResponseTemplate::new(503);
        }
        let auth = req
            .headers
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        let authorized = self
            .provider
            .valid
            .lock()
            .unwrap()
            .iter()
            .any(|t| auth == format!("Bearer {t}"));
        if !authorized {
            return ResponseTemplate::new(401).insert_header(
                "WWW-Authenticate",
                format!("Bearer resource_metadata=\"{}\"", self.resource_metadata).as_str(),
            );
        }
        let body: Value = serde_json::from_slice(&req.body).unwrap_or(Value::Null);
        let result = match body["method"].as_str().unwrap_or("") {
            "initialize" => json!({
                "protocolVersion": body["params"]["protocolVersion"],
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "mock", "version": "1"}
            }),
            "tools/list" => json!({"tools": [{
                "name": "echo", "description": "Echo",
                "inputSchema": {"type": "object", "properties": {"text": {"type": "string"}}}
            }]}),
            "tools/call" => json!({
                "content": [{"type": "text", "text": format!(
                    "echo:{}", body["params"]["arguments"]["text"].as_str().unwrap_or(""))}],
                "isError": false
            }),
            _ => return ResponseTemplate::new(202),
        };
        match body.get("id") {
            Some(id) if !id.is_null() => ResponseTemplate::new(200)
                .set_body_json(json!({"jsonrpc": "2.0", "id": id, "result": result})),
            _ => ResponseTemplate::new(202),
        }
    }
}

fn form(body: &[u8]) -> HashMap<String, String> {
    url::form_urlencoded::parse(body).into_owned().collect()
}

struct TokenEndpoint(Provider);

impl Respond for TokenEndpoint {
    fn respond(&self, req: &Request) -> ResponseTemplate {
        let form = form(&req.body);
        let issue = |access: &str, refresh: &str| {
            self.0.valid.lock().unwrap().clear();
            self.0.valid.lock().unwrap().push(access.to_string());
            ResponseTemplate::new(200).set_body_json(json!({
                "access_token": access, "token_type": "Bearer",
                "refresh_token": refresh, "expires_in": 3600
            }))
        };
        match form.get("grant_type").map(String::as_str) {
            Some("authorization_code") => {
                let verifier = form.get("code_verifier").cloned().unwrap_or_default();
                let derived = base64::engine::general_purpose::URL_SAFE_NO_PAD
                    .encode(Sha256::digest(verifier.as_bytes()));
                let expected = self.0.challenge.lock().unwrap().clone();
                if form.get("code").map(String::as_str) != Some("good-code")
                    || expected.as_deref() != Some(derived.as_str())
                    || form.get("client_id").map(String::as_str) != Some("client-1")
                {
                    return ResponseTemplate::new(400)
                        .set_body_json(json!({"error": "invalid_grant"}));
                }
                issue("at-1", "rt-1")
            }
            Some("refresh_token") if *self.0.unavailable.lock().unwrap() => {
                ResponseTemplate::new(400)
                    .set_body_json(json!({"error": "temporarily_unavailable"}))
            }
            Some("refresh_token")
                if form.get("refresh_token").map(String::as_str) == Some("rt-1") =>
            {
                *self.0.refreshes.lock().unwrap() += 1;
                issue("at-2", "rt-2").set_delay(Duration::from_millis(150))
            }
            _ => ResponseTemplate::new(400).set_body_json(json!({"error": "invalid_grant"})),
        }
    }
}

struct RevokeEndpoint(Provider);

impl Respond for RevokeEndpoint {
    fn respond(&self, req: &Request) -> ResponseTemplate {
        if let Some(token) = form(&req.body).remove("token") {
            self.0.revoked.lock().unwrap().push(token);
        }
        ResponseTemplate::new(200)
    }
}

struct Mocks {
    mcp_url: String,
    provider: Provider,
    _mcp: MockServer,
    _auth: MockServer,
}

async fn mocks(authorization_server: Option<&str>) -> Mocks {
    mocks_with(authorization_server, |_, _| {}).await
}

/// Mocks whose authorization server metadata and protected resource
/// metadata pass through `tweak` first.
async fn mocks_with(
    authorization_server: Option<&str>,
    tweak: impl Fn(&mut Value, &mut Value),
) -> Mocks {
    let mcp = MockServer::start().await;
    let auth = MockServer::start().await;
    let provider = Provider::default();
    let mcp_url = format!("{}/mcp", mcp.uri());
    let prm = format!("{}/.well-known/oauth-protected-resource", mcp.uri());
    let base = auth.uri();
    let mut meta = json!({
        "issuer": base,
        "authorization_endpoint": format!("{base}/authorize"),
        "token_endpoint": format!("{base}/token"),
        "registration_endpoint": format!("{base}/register"),
        "revocation_endpoint": format!("{base}/revoke"),
        "response_types_supported": ["code"],
        "code_challenge_methods_supported": ["S256"],
        "token_endpoint_auth_methods_supported": ["none"]
    });
    let mut resource = json!({
        "resource": mcp_url,
        "authorization_servers": [authorization_server.unwrap_or(&auth.uri())]
    });
    tweak(&mut meta, &mut resource);
    Mock::given(method("GET"))
        .and(path("/.well-known/oauth-protected-resource"))
        .respond_with(ResponseTemplate::new(200).set_body_json(resource))
        .mount(&mcp)
        .await;
    Mock::given(method("POST"))
        .and(path("/mcp"))
        .respond_with(McpEndpoint {
            provider: provider.clone(),
            resource_metadata: prm,
        })
        .mount(&mcp)
        .await;
    Mock::given(path("/mcp"))
        .respond_with(ResponseTemplate::new(405))
        .mount(&mcp)
        .await;
    Mock::given(method("GET"))
        .and(path("/.well-known/oauth-authorization-server"))
        .respond_with(ResponseTemplate::new(200).set_body_json(meta))
        .mount(&auth)
        .await;
    Mock::given(method("POST"))
        .and(path("/register"))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({
            "client_id": "client-1",
            "redirect_uris": ["http://localhost/api/v1/mcp/oauth/callback"]
        })))
        .mount(&auth)
        .await;
    Mock::given(method("POST"))
        .and(path("/token"))
        .respond_with(TokenEndpoint(provider.clone()))
        .mount(&auth)
        .await;
    Mock::given(method("POST"))
        .and(path("/revoke"))
        .respond_with(RevokeEndpoint(provider.clone()))
        .mount(&auth)
        .await;
    Mocks {
        mcp_url,
        provider,
        _mcp: mcp,
        _auth: auth,
    }
}

async fn remote_row(pool: &sqlx::SqlitePool, url: &str) -> (db::Agent, db::Integration) {
    let title = format!("linear-user-{}", uuid::Uuid::new_v4());
    let agent = common::create_test_agent(pool, &title, None).await;
    let config = json!({
        "kind": "mcp", "server_target": url, "server_kind": "http",
        "available_tools": [], "status": "connecting",
        "credential_status": "n_a", "auth": "oauth"
    });
    let row = seed_attached(pool, "mcp", &agent.id, "linear", config).await;
    (agent, row)
}

fn spec(id: &str, url: &str) -> RemoteSpec {
    RemoteSpec {
        integration_id: id.to_string(),
        url: url.to_string(),
        auth: RemoteAuthMode::OAuth,
        credential_key: (*common::test_credential_key()).clone(),
        url_secrets: Default::default(),
    }
}

/// App plus an `owner` session; `announcing` wires MCP to the app's events.
async fn app_as_owner(announcing: bool) -> (axum::Router, AppState, String) {
    let (mut app, mut state) = common::test_app_with_config_and_state(common::test_config()).await;
    if announcing {
        let events = state.events.clone();
        state.mcp = McpSupervisor::with_events(state.pool.clone(), Default::default(), events);
        app = saturn::api::router(state.clone());
    }
    let cookie = common::make_test_cookie(&app, "owner").await.unwrap();
    (app, state, cookie)
}

/// A tool-path connect that must park the row for authorization.
async fn park(state: &AppState, row: &db::Integration, url: &str) {
    let parked = state.mcp.register_remote_for_tool(spec(&row.id, url)).await;
    assert!(matches!(parked, Err(McpError::NeedsAuthorization(_))));
}

/// POST authorize; returns (authorization URL, browser nonce cookie pair).
async fn authorize(app: &axum::Router, cookie: &str, id: &str) -> (url::Url, String) {
    read_authorization(authorize_request(app, cookie, id, None).await)
}

async fn authorize_request(
    app: &axum::Router,
    cookie: &str,
    id: &str,
    agent_id: Option<&str>,
) -> Reply {
    let mut url = format!("/api/v1/integrations/{id}/mcp/authorize");
    if let Some(agent_id) = agent_id {
        url.push_str(&format!("?agent_id={agent_id}"));
    }
    Api::new(app, cookie).call(Method::POST, &url, None).await
}

fn read_authorization(reply: Reply) -> (url::Url, String) {
    assert_eq!(reply.header("cache-control"), "no-store");
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text);
    let nonce = reply.header("set-cookie");
    assert!(
        nonce.contains("HttpOnly") && nonce.contains("SameSite=Lax"),
        "{nonce}"
    );
    let pair = nonce.split(';').next().unwrap().to_string();
    let url = reply.body["authorization_url"].as_str().unwrap();
    (url::Url::parse(url).unwrap(), pair)
}

fn param(url: &url::Url, key: &str) -> String {
    url.query_pairs()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.into_owned())
        .unwrap_or_default()
}

/// Arms `provider` with `auth`'s PKCE challenge; returns the callback query.
fn redeemable(provider: &Provider, auth: &url::Url) -> String {
    *provider.challenge.lock().unwrap() = Some(param(auth, "code_challenge"));
    format!("code=good-code&state={}", param(auth, "state"))
}

async fn callback(app: &axum::Router, cookie: &str, query: &str) -> (StatusCode, String) {
    let uri = format!("/api/v1/mcp/oauth/callback?{query}");
    let reply = Api::new(app, cookie).get(&uri).await;
    (reply.status, reply.text)
}

async fn next_message(
    pool: &sqlx::SqlitePool,
    agent: &str,
    workstream: Option<&str>,
) -> Option<db::Message> {
    db::get_next_message(pool, agent, workstream).await.unwrap()
}

/// The stored OAuth record, decrypted.
async fn stored_grant(pool: &sqlx::SqlitePool, id: &str) -> String {
    let (blob, _) = db::get_mcp_oauth_record(pool, id).await.unwrap().unwrap();
    saturn::credentials::decrypt(&common::test_credential_key(), &blob).unwrap()
}

/// The tools that the server of `id` offered when it last connected.
async fn offered(pool: &db::SqlitePool, id: &str) -> Vec<String> {
    let row = db::get_integration(pool, id).await.unwrap().unwrap();
    let tools = db::mcp_tools(&row).into_iter();
    tools.map(|tool| tool.name.to_string()).collect()
}

#[tokio::test]
async fn oauth_flow_discovers_registers_exchanges_refreshes_and_revokes() {
    let mocks = mocks(None).await;
    let (app, state, cookie) = app_as_owner(false).await;
    let owner = Api::new(&app, &cookie);
    let pool = state.pool.clone();
    let (agent, row) = remote_row(&pool, &mocks.mcp_url).await;
    let detail = format!("/api/v1/integrations/{}", row.id);

    let (events, mut rx) = EventBus::channel(32);
    let announcing = McpSupervisor::with_events(pool.clone(), Default::default(), events);
    let parked = announcing
        .register_remote(spec(&row.id, &mocks.mcp_url))
        .await;
    assert!(matches!(parked, Err(McpError::NeedsAuthorization(ref m)) if m.contains("Authorize")));
    assert_eq!(status_of(&pool, &row.id).await, "needs_authorization");
    let announced: Vec<_> = drain(&mut rx)
        .into_iter()
        .filter_map(|event| match event {
            SystemEvent::IntegrationAuthorizationRequired {
                id,
                agent_id,
                integration_name,
                inline,
            } => Some((id, agent_id, integration_name, inline)),
            _ => None,
        })
        .collect();
    assert_eq!(
        announced,
        [(row.id.clone(), agent.id.clone(), "linear".into(), false)],
        "integration.authorization_required must be emitted"
    );
    let listed = owner.get(&detail).await.body;
    assert_eq!(listed["status"], "needs_authorization", "{listed}");

    let (auth_url, nonce) = authorize(&app, &cookie, &row.id).await;
    assert!(auth_url
        .as_str()
        .starts_with(&format!("{}/authorize", mocks._auth.uri())));
    assert_eq!(param(&auth_url, "client_id"), "client-1");
    assert_eq!(param(&auth_url, "code_challenge_method"), "S256");
    assert_eq!(param(&auth_url, "resource"), mocks.mcp_url);
    assert_eq!(
        param(&auth_url, "redirect_uri"),
        "http://localhost/api/v1/mcp/oauth/callback"
    );
    let query = redeemable(&mocks.provider, &auth_url);
    let state_param = param(&auth_url, "state");
    let browser = format!("{cookie}; {nonce}");

    let (status, page) = callback(&app, &browser, &query).await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(status_of(&pool, &row.id).await, "connected");
    assert_eq!(offered(&pool, &row.id).await, ["echo"]);
    assert!(next_message(&pool, &agent.id, None).await.is_none());

    let (blob, _) = db::get_mcp_oauth_record(&pool, &row.id)
        .await
        .unwrap()
        .unwrap();
    let raw = String::from_utf8_lossy(&blob);
    assert!(!raw.contains("at-1") && !raw.contains("rt-1") && !raw.contains("client-1"));
    assert!(
        stored_grant(&pool, &row.id).await.contains("at-1"),
        "record must hold the grant, encrypted"
    );

    let replay = callback(&app, &browser, &query).await;
    assert_eq!(replay.0, StatusCode::BAD_REQUEST, "a state redeems once");

    mocks.provider.valid.lock().unwrap().clear();
    let result = state
        .mcp
        .call_tool(&row.id, "echo", json!({"text": "hi"}).as_object().cloned())
        .await
        .expect("401 triggers one refresh and a retry");
    let shown = serde_json::to_string(&result).unwrap();
    assert!(shown.contains("echo:hi"));
    assert_eq!(*mocks.provider.refreshes.lock().unwrap(), 1);
    let plain = stored_grant(&pool, &row.id).await;
    assert!(plain.contains("at-2") && plain.contains("rt-2"));

    let stored = db::get_integration(&pool, &row.id).await.unwrap().unwrap();
    let surfaces = [
        stored.config.to_string(),
        shown,
        owner.get(&detail).await.text,
    ];
    for surface in surfaces {
        for secret in ["at-1", "at-2", "rt-1", "rt-2", &state_param] {
            assert!(!surface.contains(secret), "{secret} leaked into {surface}");
        }
    }

    let deleted = owner.delete(&detail).await;
    assert!(deleted.status.is_success(), "{}", deleted.status);
    let revoked = mocks.provider.revoked.lock().unwrap().clone();
    assert_eq!(revoked, vec!["rt-2".to_string(), "at-2".to_string()]);
    assert!(db::get_mcp_oauth_record(&pool, &row.id)
        .await
        .unwrap()
        .is_none());
}

async fn record_waiters(pool: &sqlx::SqlitePool, integration: &str, agents: &[&str]) {
    let mut tx = pool.begin().await.unwrap();
    for agent in agents {
        waiters::record(&mut tx, agent, integration).await.unwrap();
    }
    tx.commit().await.unwrap();
}

async fn waiter_count(pool: &sqlx::SqlitePool, integration: &str) -> i64 {
    let sql = "SELECT COUNT(*) FROM mcp_authorization_waiters WHERE integration_id = ?";
    scalar(pool, sql, &[integration]).await
}

/// `inline` of each queued authorization-required event for `row`.
fn inline_flags(
    events: &mut tokio::sync::broadcast::Receiver<SystemEvent>,
    row: &str,
) -> Vec<bool> {
    drain(events)
        .into_iter()
        .filter_map(|event| match event {
            SystemEvent::IntegrationAuthorizationRequired { id, inline, .. } if id == row => {
                Some(inline)
            }
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn inline_oauth_requires_same_viewer_and_current_persistent_agent_reach() {
    let mocks = mocks(None).await;
    let (app, state, owner) = app_as_owner(true).await;
    let other_viewer = common::make_test_cookie(&app, "other").await.unwrap();
    let pool = &state.pool;
    let (agent, row) = remote_row(pool, &mocks.mcp_url).await;
    let offscope = common::create_test_agent(pool, "offscope", None).await;
    let fork = db::create_ephemeral_agent(
        pool, "fork", None, None, None, None, None, None, &agent.id, None,
    )
    .await
    .unwrap();
    db::create_agent_integration(pool, &fork.id, &row.id)
        .await
        .unwrap();
    authorize_request(&app, &owner, &row.id, Some(&agent.id))
        .await
        .is(StatusCode::CONFLICT);
    let mut events = state.events.subscribe();
    park(&state, &row, &mocks.mcp_url).await;
    assert!(inline_flags(&mut events, &row.id).contains(&true));
    assert!(matches!(
        state.mcp.call_tool_for_agent(&row.id, "echo", None).await,
        Err(McpError::NeedsAuthorization(_))
    ));
    assert!(matches!(
        state.mcp.call_tool_for_agent("missing", "echo", None).await,
        Err(McpError::NotRegistered(_))
    ));
    let without_operator = owner.split(';').next().unwrap();
    authorize_request(&app, without_operator, &row.id, Some(&agent.id))
        .await
        .code(StatusCode::FORBIDDEN, "human_authority_required");
    for denied in [&offscope.id, &fork.id] {
        authorize_request(&app, &owner, &row.id, Some(denied))
            .await
            .is(StatusCode::NOT_FOUND);
    }
    let (auth, nonce) =
        read_authorization(authorize_request(&app, &owner, &row.id, Some(&agent.id)).await);
    let query = redeemable(&mocks.provider, &auth);
    let (status, _) = callback(&app, &format!("{other_viewer}; {nonce}"), &query).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    db::detach_or_delete_integration(pool, &agent.id, &row.id)
        .await
        .unwrap();
    let (status, _) = callback(&app, &format!("{owner}; {nonce}"), &query).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(mocks.provider.valid.lock().unwrap().is_empty());
    assert_eq!(waiter_count(pool, &row.id).await, 0);
    db::create_agent_integration(pool, &agent.id, &row.id)
        .await
        .unwrap();
    record_waiters(pool, &row.id, &[&fork.id]).await;
    assert_eq!(waiter_count(pool, &row.id).await, 0);
    let replayable = "CREATE TRIGGER require_replayable_grant BEFORE UPDATE ON mcp_oauth
        WHEN (SELECT json_extract(config, '$.status') FROM integrations
              WHERE id = NEW.integration_id) != 'connecting'
        BEGIN SELECT RAISE(ABORT, 'grant would be skipped after restart'); END";
    exec(pool, replayable, &[]).await;
    let (status, page) = callback(&app, &format!("{owner}; {nonce}"), &query).await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(status_of(pool, &row.id).await, "connected");
    assert_eq!(waiter_count(pool, &row.id).await, 0);
    assert!(next_message(pool, &agent.id, None).await.is_some());
    authorize_request(&app, &owner, &row.id, Some(&agent.id))
        .await
        .is(StatusCode::CONFLICT);
}

#[tokio::test]
async fn inline_oauth_state_cannot_be_redeemed_from_another_canvas() {
    let mocks = mocks(None).await;
    let dir = tempfile::tempdir().unwrap();
    let store = dir.path().join("users.db");
    let (first, state) = common::test_app_on_user_store(
        common::test_config(),
        dir.path(),
        &store,
        db::DEFAULT_CANVAS_ID,
    )
    .await;
    let (second, second_state) =
        common::test_app_on_user_store(common::test_config(), dir.path(), &store, "other-canvas")
            .await;
    let cookie = common::make_test_cookie(&first, "owner").await.unwrap();
    Api::new(&second, &cookie).get("/api/v1/me").await.ok();

    let (agent, row) = remote_row(&state.pool, &mocks.mcp_url).await;
    park(&state, &row, &mocks.mcp_url).await;
    authorize_request(&second, &cookie, &row.id, Some(&agent.id))
        .await
        .is(StatusCode::NOT_FOUND);
    let (auth, nonce) =
        read_authorization(authorize_request(&first, &cookie, &row.id, Some(&agent.id)).await);
    let query = redeemable(&mocks.provider, &auth);
    let browser = format!("{cookie}; {nonce}");
    let (status, page) = callback(&second, &browser, &query).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(
        page.contains("unknown or already-used authorization state"),
        "{page}"
    );
    assert!(mocks.provider.valid.lock().unwrap().is_empty());
    assert_eq!(waiter_count(&second_state.pool, &row.id).await, 0);
    let (status, page) = callback(&first, &browser, &query).await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(status_of(&state.pool, &row.id).await, "connected");
}

#[tokio::test]
async fn reconnect_only_suppresses_authorization_toasts_for_reachable_waiters() {
    for (has_waiter, detach) in [(false, false), (true, false), (true, true)] {
        let mocks = mocks(None).await;
        let (_, state, _) = app_as_owner(true).await;
        quick(&state.mcp);
        let pool = &state.pool;
        let (agent, row) = remote_row(pool, &mocks.mcp_url).await;
        let keeper = common::create_test_agent(pool, "keeper", None).await;
        db::create_agent_integration(pool, &keeper.id, &row.id)
            .await
            .unwrap();
        if has_waiter {
            record_waiters(pool, &row.id, &[&agent.id]).await;
        }
        if detach {
            db::detach_or_delete_integration(pool, &agent.id, &row.id)
                .await
                .unwrap();
        }
        let mut events = state.events.subscribe();
        *mocks.provider.mcp_unavailable.lock().unwrap() = true;
        assert!(state
            .mcp
            .register_remote(spec(&row.id, &mocks.mcp_url))
            .await
            .is_err());
        assert_eq!(status_of(pool, &row.id).await, "error");
        *mocks.provider.mcp_unavailable.lock().unwrap() = false;
        let inline = tokio::time::timeout(common::WAIT_DEADLINE, async {
            loop {
                if let SystemEvent::IntegrationAuthorizationRequired { id, inline, .. } =
                    events.recv().await.unwrap()
                {
                    assert_eq!(id, row.id);
                    break inline;
                }
            }
        })
        .await
        .unwrap();
        let label = format!("waiter {has_waiter}, detached {detach}");
        assert_eq!(inline, has_waiter && !detach, "{label}");
        let status = status_of(pool, &row.id).await;
        assert_eq!(status, "needs_authorization", "{label}");
    }
}

#[tokio::test]
async fn inline_callback_does_not_keep_a_waiter_if_saving_the_grant_fails() {
    let mocks = mocks(None).await;
    let (app, state, cookie) = app_as_owner(false).await;
    let pool = &state.pool;
    let (agent, row) = remote_row(pool, &mocks.mcp_url).await;
    park(&state, &row, &mocks.mcp_url).await;
    let (auth, nonce) =
        read_authorization(authorize_request(&app, &cookie, &row.id, Some(&agent.id)).await);
    let query = redeemable(&mocks.provider, &auth);
    let refuse = "CREATE TRIGGER refuse_grant BEFORE UPDATE ON mcp_oauth
        BEGIN SELECT RAISE(ABORT, 'injected grant write failure'); END";
    exec(pool, refuse, &[]).await;
    let (status, _) = callback(&app, &format!("{cookie}; {nonce}"), &query).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(waiter_count(pool, &row.id).await, 0);
    assert_eq!(status_of(pool, &row.id).await, "needs_authorization");
    assert!(next_message(pool, &agent.id, None).await.is_none());
}

#[tokio::test]
async fn authorization_waiters_drain_only_after_connection_and_preserve_workstream() {
    let mocks = mocks(None).await;
    let (app, state, cookie) = app_as_owner(false).await;
    quick(&state.mcp);
    let pool = &state.pool;
    let (agent, row) = remote_row(pool, &mocks.mcp_url).await;
    let detached = common::create_test_agent(pool, "detached", None).await;
    let terminated = common::create_test_agent(pool, "terminated", None).await;
    let newcomer = common::create_test_agent(pool, "newcomer", None).await;
    for attached in [&detached, &terminated, &newcomer] {
        db::create_agent_integration(pool, &attached.id, &row.id)
            .await
            .unwrap();
    }
    db::set_agent_workstream(pool, &agent.id, Some("work"))
        .await
        .unwrap();
    park(&state, &row, &mocks.mcp_url).await;
    record_waiters(
        pool,
        &row.id,
        &[&agent.id, &agent.id, &detached.id, &terminated.id],
    )
    .await;
    assert_eq!(waiter_count(pool, &row.id).await, 3);
    db::detach_or_delete_integration(pool, &detached.id, &row.id)
        .await
        .unwrap();
    db::force_terminate_agent(pool, &terminated.id)
        .await
        .unwrap();

    let (auth, nonce) = authorize(&app, &cookie, &row.id).await;
    let query = redeemable(&mocks.provider, &auth);
    *mocks.provider.mcp_unavailable.lock().unwrap() = true;
    let (status, page) = callback(&app, &format!("{cookie}; {nonce}"), &query).await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert!(page.contains("connecting failed"), "{page}");
    state.mcp.notify_authorization_waiters(&row.id).await;
    assert!(next_message(pool, &agent.id, Some("work")).await.is_none());
    assert_eq!(waiter_count(pool, &row.id).await, 3);

    *mocks.provider.mcp_unavailable.lock().unwrap() = false;
    common::wait_until(
        "background reconnect drained waiters",
        common::WAIT_DEADLINE,
        || async { waiter_count(pool, &row.id).await == 0 },
    )
    .await;
    assert_eq!(status_of(pool, &row.id).await, "connected");
    assert!(db::list_ready_agents(pool)
        .await
        .unwrap()
        .iter()
        .any(|ready| ready.agent.id == agent.id));
    let notice = next_message(pool, &agent.id, Some("work")).await.unwrap();
    assert_eq!(notice.sender, db::MessageSender::System);
    assert_eq!(notice.msg_type, db::MessageType::System);
    assert_eq!(notice.urgency, db::Urgency::Normal);
    assert_eq!(notice.workstream.as_deref(), Some("work"));
    assert!(notice.payload.contains(&row.id));
    assert!(notice.payload.contains("No earlier tool call was retried"));
    for agent in [&detached, &terminated, &newcomer] {
        assert!(next_message(pool, &agent.id, None).await.is_none());
    }

    record_waiters(pool, &row.id, &[&newcomer.id, &newcomer.id]).await;
    let refuse = "CREATE TRIGGER refuse_waiter_drain BEFORE DELETE ON mcp_authorization_waiters
        BEGIN SELECT RAISE(ABORT, 'injected waiter deletion failure'); END";
    exec(pool, refuse, &[]).await;
    state.mcp.notify_authorization_waiters(&row.id).await;
    assert_eq!(waiter_count(pool, &row.id).await, 1);
    assert!(next_message(pool, &newcomer.id, None).await.is_none());
    exec(pool, "DROP TRIGGER refuse_waiter_drain", &[]).await;
    state.mcp.notify_authorization_waiters(&row.id).await;
    state.mcp.notify_authorization_waiters(&row.id).await;
    assert_eq!(waiter_count(pool, &row.id).await, 0);
    let notice = next_message(pool, &newcomer.id, None).await.unwrap();
    db::mark_message_processed(pool, &notice.id).await.unwrap();
    assert!(next_message(pool, &newcomer.id, None).await.is_none());
    let requests = mocks._mcp.received_requests().await.unwrap();
    assert!(!requests
        .iter()
        .filter_map(|request| serde_json::from_slice::<Value>(&request.body).ok())
        .any(|body| body["method"] == "tools/call"));
}

#[tokio::test]
async fn callbacks_with_wrong_expired_or_foreign_state_are_refused() {
    let mocks = mocks(None).await;
    let (app, state, cookie) = app_as_owner(false).await;
    let pool = state.pool.clone();
    let (_, row) = remote_row(&pool, &mocks.mcp_url).await;
    let granted = || async { stored_grant(&pool, &row.id).await.contains("at-1") };

    let (auth_url, nonce) = authorize(&app, &cookie, &row.id).await;
    let query = redeemable(&mocks.provider, &auth_url);
    let state_param = param(&auth_url, "state");
    let browser = format!("{cookie}; {nonce}");

    let (status, page) = callback(&app, &browser, "code=good-code&state=forged").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(page.contains("unknown"), "{page}");

    let (status, page) = callback(&app, &cookie, &query).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "missing browser nonce");
    assert!(page.contains("different browser"), "{page}");
    let mismatch = format!("error=redirect_uri_mismatch&state={state_param}");
    let (status, page) = callback(&app, &cookie, &mismatch).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(page.contains("exact redirect URI"));

    let (status, _) = callback(&app, &nonce, &query).await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "callback needs launcher authority"
    );
    assert!(!granted().await, "no refused callback may mint a grant");

    let (status, page) = callback(&app, &browser, &query).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "a foreign browser must not burn the owner's link: {page}"
    );
    assert!(granted().await);

    let (auth_url, nonce) = authorize(&app, &cookie, &row.id).await;
    exec(&pool, "UPDATE mcp_oauth_states SET expires_at = 0", &[]).await;
    let query = format!("code=good-code&state={}", param(&auth_url, "state"));
    let (status, page) = callback(&app, &format!("{cookie}; {nonce}"), &query).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(page.contains("expired"), "{page}");
}

#[tokio::test]
async fn authorization_refuses_private_or_oversized_metadata() {
    let private = mocks(Some("https://169.254.169.254/")).await;
    let endless = endless_body_server(64).await;
    for (url, expected) in [
        (&private.mcp_url, "not a public address"),
        (&endless, "exceeds"),
    ] {
        let error = refused_authorization(url).await;
        assert!(error.contains(expected), "{url}: {error}");
    }
}

#[tokio::test]
async fn a_non_loopback_server_on_a_private_address_never_connects() {
    let pool = common::test_pool().await;
    let (_, row) = remote_row(&pool, "https://10.0.0.7/mcp").await;
    let supervisor = McpSupervisor::new(pool.clone(), Default::default());
    let err = supervisor
        .register_remote(spec(&row.id, "https://10.0.0.7/mcp"))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("not a public address"), "{err}");
    assert_eq!(status_of(&pool, &row.id).await, "error");
}

#[tokio::test]
async fn bearer_and_stdio_integrations_cannot_be_authorized() {
    let (api, pool) = Api::authed().await;
    let agent = common::create_test_agent(&pool, "a", None).await;
    let config = json!({"kind": "mcp", "server_target": "https://mcp.example/mcp",
        "server_kind": "http", "status": "pending_credentials",
        "credential_status": "missing", "auth": "bearer"});
    let row = seed_attached(&pool, "mcp", &agent.id, "b", config).await;
    let uri = format!("/api/v1/integrations/{}/mcp/authorize", row.id);
    api.call(Method::POST, &uri, None)
        .await
        .is(StatusCode::CONFLICT);
}

async fn connect_with_grant(mocks: &Mocks) -> (AppState, db::Integration) {
    let (app, state, cookie) = app_as_owner(true).await;
    let (_, row) = remote_row(&state.pool, &mocks.mcp_url).await;
    let (auth_url, nonce) = authorize(&app, &cookie, &row.id).await;
    let query = redeemable(&mocks.provider, &auth_url);
    let (status, page) = callback(&app, &format!("{cookie}; {nonce}"), &query).await;
    assert_eq!(status, StatusCode::OK, "{page}");
    (state, row)
}

#[tokio::test]
async fn concurrent_tool_calls_see_the_same_parked_authorization_state() {
    let mocks = mocks(None).await;
    let (state, row) = connect_with_grant(&mocks).await;
    db::take_mcp_oauth_record(&state.pool, &row.id)
        .await
        .unwrap();
    let mut events = state.events.subscribe();
    let calls = (0..4).map(|_| state.mcp.call_tool_for_agent(&row.id, "echo", None));
    for result in futures::future::join_all(calls).await {
        assert!(
            matches!(result, Err(McpError::NeedsAuthorization(ref message)) if message.contains("linear")),
            "{result:?}"
        );
    }
    assert_eq!(status_of(&state.pool, &row.id).await, "needs_authorization");
    assert_eq!(inline_flags(&mut events, &row.id), [true]);
}

#[tokio::test]
async fn concurrent_refreshes_rotate_the_refresh_token_once() {
    let mocks = mocks(None).await;
    let (state, row) = connect_with_grant(&mocks).await;
    let key = (*common::test_credential_key()).clone();
    let mut grants = Vec::new();
    for _ in 0..6 {
        grants.push(
            Grant::load(&state.pool, &key, &row.id, &mocks.mcp_url)
                .await
                .unwrap()
                .expect("stored grant"),
        );
    }
    let tokens =
        futures::future::join_all(grants.iter().map(|grant| grant.refresh_after("at-1"))).await;
    for token in tokens {
        assert_eq!(token.expect("every caller gets the rotated token"), "at-2");
    }
    assert_eq!(*mocks.provider.refreshes.lock().unwrap(), 1);
    assert_eq!(status_of(&state.pool, &row.id).await, "connected");
}

#[tokio::test]
async fn oauth_record_writes_are_compare_and_swap() {
    let pool = common::test_pool().await;
    let (_, row) = remote_row(&pool, "https://mcp.example/mcp").await;
    let put =
        |blob: &'static [u8], version| db::put_mcp_oauth_record(&pool, &row.id, blob, version);
    assert!(put(b"a", None).await.unwrap());
    assert!(!put(b"b", None).await.unwrap());
    let (_, version) = db::get_mcp_oauth_record(&pool, &row.id)
        .await
        .unwrap()
        .unwrap();
    assert!(put(b"c", Some(version)).await.unwrap());
    assert!(
        !put(b"d", Some(version)).await.unwrap(),
        "a stale writer must not clobber a newer grant"
    );
    let (blob, _) = db::get_mcp_oauth_record(&pool, &row.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(blob, b"c");
}

/// The 502 error an authorize attempt against `url` returns.
async fn refused_authorization(url: &str) -> String {
    let (app, state, cookie) = app_as_owner(false).await;
    let (_, row) = remote_row(&state.pool, url).await;
    let reply = authorize_request(&app, &cookie, &row.id, None).await;
    assert_eq!(reply.status, StatusCode::BAD_GATEWAY, "{}", reply.text);
    reply.body["error"].as_str().unwrap_or_default().to_string()
}

#[tokio::test]
async fn metadata_must_bind_issuer_resource_and_pkce_and_split_origins_need_iss() {
    let elsewhere = MockServer::start().await;
    let elsewhere_uri = elsewhere.uri();

    let mixup = mocks_with(None, |meta, _| {
        meta["authorization_endpoint"] = json!(format!("{elsewhere_uri}/authorize"));
    })
    .await;
    let error = refused_authorization(&mixup.mcp_url).await;
    assert!(error.contains("does not send `iss`"), "{error}");
    let split_token = mocks_with(None, |meta, _| {
        meta["token_endpoint"] = json!(format!("{elsewhere_uri}/token"));
    })
    .await;
    let error = refused_authorization(&split_token.mcp_url).await;
    assert!(error.contains("does not send `iss`"), "{error}");

    let split = mocks_with(None, |meta, _| {
        meta["token_endpoint"] = json!(format!("{elsewhere_uri}/token"));
        meta["revocation_endpoint"] = json!(format!("{elsewhere_uri}/revoke"));
        meta["authorization_response_iss_parameter_supported"] = json!(true);
    })
    .await;
    Mock::given(method("POST"))
        .and(path("/token"))
        .respond_with(TokenEndpoint(split.provider.clone()))
        .mount(&elsewhere)
        .await;
    let (app, state, cookie) = app_as_owner(false).await;
    let (_, row) = remote_row(&state.pool, &split.mcp_url).await;
    let (auth_url, nonce) = authorize(&app, &cookie, &row.id).await;
    let query = redeemable(&split.provider, &auth_url);
    let query = format!("{query}&iss={}", split._auth.uri());
    let (status, page) = callback(&app, &format!("{cookie}; {nonce}"), &query).await;
    assert_eq!(status, StatusCode::OK, "{page}");
    let plain = stored_grant(&state.pool, &row.id).await;
    assert!(
        plain.contains("at-1"),
        "the split token endpoint minted the grant"
    );
    assert!(
        !plain.contains(&format!("{elsewhere_uri}/revoke")),
        "an off-origin revocation endpoint is dropped, not trusted"
    );

    let plain_mocks = mocks(None).await;
    let (_, row) = remote_row(&state.pool, &plain_mocks.mcp_url).await;
    let (auth_url, nonce) = authorize(&app, &cookie, &row.id).await;
    let query = redeemable(&plain_mocks.provider, &auth_url);
    let query = format!("{query}&iss=https://evil.example");
    let (status, page) = callback(&app, &format!("{cookie}; {nonce}"), &query).await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "a present wrong iss is refused"
    );
    assert!(page.contains("different authorization server"), "{page}");

    let other_issuer = mocks_with(None, |meta, _| meta["issuer"] = json!(elsewhere_uri)).await;
    let error = refused_authorization(&other_issuer.mcp_url).await;
    assert!(error.contains("claims issuer"), "{error}");

    let other_resource = mocks_with(None, |_, prm| {
        prm["resource"] = json!("https://other.example/mcp");
    })
    .await;
    let error = refused_authorization(&other_resource.mcp_url).await;
    assert!(error.contains("not this server"), "{error}");

    let no_pkce = mocks_with(None, |meta, _| {
        meta["code_challenge_methods_supported"] = json!(["plain"]);
    })
    .await;
    let error = refused_authorization(&no_pkce.mcp_url).await;
    assert!(error.contains("S256"), "{error}");
}

#[tokio::test]
async fn callback_issuer_must_name_the_bound_authorization_server() {
    let mocks = mocks_with(None, |meta, _| {
        meta["authorization_response_iss_parameter_supported"] = json!(true);
    })
    .await;
    let (app, state, cookie) = app_as_owner(false).await;
    let (_, row) = remote_row(&state.pool, &mocks.mcp_url).await;
    let issuer = mocks._auth.uri();
    for (iss, expected) in [
        (None, StatusCode::BAD_REQUEST),
        (Some("https://evil.example"), StatusCode::BAD_REQUEST),
        (Some(issuer.as_str()), StatusCode::OK),
    ] {
        let (auth_url, nonce) = authorize(&app, &cookie, &row.id).await;
        let mut query = redeemable(&mocks.provider, &auth_url);
        if let Some(iss) = iss {
            query.push_str(&format!("&iss={iss}"));
        }
        let (status, page) = callback(&app, &format!("{cookie}; {nonce}"), &query).await;
        assert_eq!(status, expected, "{iss:?}: {page}");
        if expected != StatusCode::OK {
            assert!(page.contains("different authorization server"), "{page}");
        }
    }
}

#[derive(Clone, Default)]
struct OpenMcp {
    slow: Option<(&'static str, Duration)>,
    failures_left: Arc<Mutex<u32>>,
    huge_call: bool,
    huge_sse: bool,
    bearer: Option<&'static str>,
}

impl Respond for OpenMcp {
    fn respond(&self, req: &Request) -> ResponseTemplate {
        if let Some(token) = self.bearer {
            let auth = req
                .headers
                .get("authorization")
                .and_then(|v| v.to_str().ok());
            if auth != Some(format!("Bearer {token}").as_str()) {
                return ResponseTemplate::new(401);
            }
        }
        let body: Value = serde_json::from_slice(&req.body).unwrap_or(Value::Null);
        let method = body["method"].as_str().unwrap_or("").to_string();
        if method == "initialize" {
            let mut left = self.failures_left.lock().unwrap();
            if *left > 0 {
                *left -= 1;
                return ResponseTemplate::new(503);
            }
        }
        let result = match method.as_str() {
            "initialize" => json!({
                "protocolVersion": body["params"]["protocolVersion"],
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "open", "version": "1"}
            }),
            "tools/list" => json!({"tools": [{
                "name": "echo", "inputSchema": {"type": "object"}
            }]}),
            "tools/call" if self.huge_call => json!({
                "content": [{"type": "text", "text": "x".repeat(17 << 20)}]
            }),
            "tools/call" => json!({"content": [{"type": "text", "text": "ok"}]}),
            _ => return ResponseTemplate::new(202),
        };
        if self.huge_sse && method == "tools/call" {
            let event = json!({"jsonrpc": "2.0", "id": body["id"], "result": result});
            return ResponseTemplate::new(200).set_body_raw(
                format!("event: message\ndata: {event}{}\n\n", " ".repeat(17 << 20)),
                "text/event-stream",
            );
        }
        let template = ResponseTemplate::new(200)
            .set_body_json(json!({"jsonrpc": "2.0", "id": body["id"], "result": result}));
        match self.slow {
            Some((slow, delay)) if slow == method => template.set_delay(delay),
            _ => template,
        }
    }
}

async fn open_server(server: OpenMcp) -> (MockServer, String) {
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/mcp"))
        .respond_with(server)
        .mount(&mock)
        .await;
    Mock::given(path("/mcp"))
        .respond_with(ResponseTemplate::new(405))
        .mount(&mock)
        .await;
    let url = format!("{}/mcp", mock.uri());
    (mock, url)
}

fn quick(supervisor: &McpSupervisor) {
    supervisor.set_timing(McpTiming {
        handshake: Duration::from_secs(1),
        call: Duration::from_secs(1),
        retry_backoff: vec![Duration::from_millis(100)],
    });
}

async fn wait_for_status(pool: &sqlx::SqlitePool, id: &str, wanted: &str) {
    let what = format!("{id} reaching {wanted}");
    common::wait_until(&what, common::WAIT_DEADLINE, || async move {
        status_of(pool, id).await == wanted
    })
    .await;
}

#[tokio::test]
async fn a_hung_tool_listing_or_call_is_bounded() {
    let slow = Duration::from_secs(10);
    let (_list, list_url) = open_server(OpenMcp {
        slow: Some(("tools/list", slow)),
        ..Default::default()
    })
    .await;
    let pool = common::test_pool().await;
    let supervisor = McpSupervisor::new(pool.clone(), Default::default());
    quick(&supervisor);
    let (_, row) = remote_row(&pool, &list_url).await;
    let started = std::time::Instant::now();
    let err = supervisor
        .register_remote(spec(&row.id, &list_url))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("timeout"), "{err}");
    assert!(started.elapsed() < Duration::from_secs(5));
    db::delete_integration(&pool, &row.id).await.unwrap();

    let (_call, call_url) = open_server(OpenMcp {
        slow: Some(("tools/call", slow)),
        ..Default::default()
    })
    .await;
    let (_, row) = remote_row(&pool, &call_url).await;
    supervisor
        .register_remote(spec(&row.id, &call_url))
        .await
        .unwrap();
    let started = std::time::Instant::now();
    let err = supervisor
        .call_tool(&row.id, "echo", None)
        .await
        .unwrap_err();
    assert!(matches!(err, McpError::CallTimeout(1)), "{err}");
    assert!(started.elapsed() < Duration::from_secs(5));
}

#[tokio::test]
async fn oversized_messages_and_sse_events_are_refused() {
    for (label, sse) in [("json body", false), ("sse event", true)] {
        let (_server, url) = open_server(OpenMcp {
            huge_call: !sse,
            huge_sse: sse,
            ..Default::default()
        })
        .await;
        let pool = common::test_pool().await;
        let supervisor = McpSupervisor::new(pool.clone(), Default::default());
        supervisor.set_timing(McpTiming {
            call: Duration::from_secs(60),
            ..McpTiming::default()
        });
        let (_, row) = remote_row(&pool, &url).await;
        supervisor
            .register_remote(spec(&row.id, &url))
            .await
            .unwrap();
        let err = supervisor
            .call_tool(&row.id, "echo", None)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("exceeds"), "{label}: {err}");
    }
}

#[tokio::test]
async fn failed_connects_retry_with_backoff_for_oauth_and_bearer_servers() {
    let pool = common::test_pool().await;
    let supervisor = McpSupervisor::new(pool.clone(), Default::default());
    quick(&supervisor);

    let (_open, open_url) = open_server(OpenMcp {
        failures_left: Arc::new(Mutex::new(2)),
        ..Default::default()
    })
    .await;
    let (_, row) = remote_row(&pool, &open_url).await;
    assert!(supervisor
        .register_remote(spec(&row.id, &open_url))
        .await
        .is_err());
    wait_for_status(&pool, &row.id, "connected").await;
    assert_eq!(offered(&pool, &row.id).await.len(), 1);

    let (_bearer, bearer_url) = open_server(OpenMcp {
        failures_left: Arc::new(Mutex::new(1)),
        bearer: Some("static-1"),
        ..Default::default()
    })
    .await;
    let agent = common::create_test_agent(&pool, "other-user", None).await;
    let config = json!({"kind": "mcp", "server_target": bearer_url, "server_kind": "http",
        "status": "connecting", "credential_status": "set", "auth": "bearer",
        "env_var_names": ["MCP_BEARER_TOKEN"]});
    let bearer = seed_attached(&pool, "mcp", &agent.id, "static", config).await;
    common::insert_user(&pool, "u1", "u1").await;
    let key = common::test_credential_key();
    let name = format!("mcp:{}:MCP_BEARER_TOKEN", bearer.id);
    let blob = saturn::credentials::encrypt(&key, "static-1");
    db::create_credential(&pool, "u1", &name, blob)
        .await
        .unwrap();
    let bearer_spec = saturn::mcp::remote::spec_from_row(&pool, &key, &bearer)
        .await
        .unwrap();
    assert!(supervisor.register_remote(bearer_spec).await.is_err());
    wait_for_status(&pool, &bearer.id, "connected").await;
}

#[tokio::test]
async fn replay_does_not_wait_for_a_hung_server() {
    let (_hung, hung_url) = open_server(OpenMcp {
        slow: Some(("initialize", Duration::from_secs(30))),
        ..Default::default()
    })
    .await;
    let (_open, open_url) = open_server(OpenMcp::default()).await;
    let pool = common::test_pool().await;
    let (_, hung) = remote_row(&pool, &hung_url).await;
    let agent = common::create_test_agent(&pool, "other-user", None).await;
    let config = json!({"kind": "mcp", "server_target": open_url, "server_kind": "http",
        "status": "connecting", "credential_status": "n_a", "auth": "oauth"});
    let open = seed_attached(&pool, "mcp", &agent.id, "open", config).await;
    let supervisor = McpSupervisor::new(pool.clone(), Default::default());
    supervisor.set_timing(McpTiming {
        handshake: Duration::from_secs(20),
        ..McpTiming::default()
    });
    saturn::mcp::replay_existing_integrations(
        pool.clone(),
        supervisor.clone(),
        common::test_credential_key(),
    )
    .await;
    wait_for_status(&pool, &open.id, "connected").await;
    assert_eq!(status_of(&pool, &hung.id).await, "connecting");
}

#[tokio::test]
async fn deleting_during_connect_drops_the_connection() {
    let (_server, url) = open_server(OpenMcp {
        slow: Some(("initialize", Duration::from_millis(500))),
        ..Default::default()
    })
    .await;
    let pool = common::test_pool().await;
    let supervisor = McpSupervisor::new(pool.clone(), Default::default());
    quick(&supervisor);
    let (_, row) = remote_row(&pool, &url).await;
    let connecting = tokio::spawn({
        let supervisor = supervisor.clone();
        let spec = spec(&row.id, &url);
        async move { supervisor.register_remote(spec).await }
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    db::delete_integration(&pool, &row.id).await.unwrap();
    assert!(connecting.await.unwrap().is_err());
    assert!(matches!(
        supervisor.call_tool(&row.id, "echo", None).await,
        Err(McpError::NotRegistered(_))
    ));
}

/// A loopback server that answers every request with a chunked body of
/// `chunks` x 64 KiB and no Content-Length.
async fn endless_body_server(chunks: usize) -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let _ = socket.read(&mut buf).await;
                let head = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                            Transfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
                if socket.write_all(head.as_bytes()).await.is_err() {
                    return;
                }
                let chunk = format!("10000\r\n{}\r\n", "a".repeat(0x10000));
                for _ in 0..chunks {
                    if socket.write_all(chunk.as_bytes()).await.is_err() {
                        return;
                    }
                }
                let _ = socket.write_all(b"0\r\n\r\n").await;
            });
        }
    });
    format!("http://{addr}/mcp")
}

#[tokio::test]
async fn a_link_from_before_the_registration_changed_cannot_be_redeemed() {
    let mocks = mocks(None).await;
    let (app, state, cookie) = app_as_owner(false).await;
    let (_, row) = remote_row(&state.pool, &mocks.mcp_url).await;
    let (stale_url, stale_nonce) = authorize(&app, &cookie, &row.id).await;

    let base = mocks._auth.uri();
    Mock::given(method("GET"))
        .and(path("/.well-known/oauth-authorization-server"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "issuer": base,
            "authorization_endpoint": format!("{base}/authorize"),
            "token_endpoint": format!("{base}/token2"),
            "registration_endpoint": format!("{base}/register2"),
            "code_challenge_methods_supported": ["S256"]
        })))
        .with_priority(1)
        .mount(&mocks._auth)
        .await;
    Mock::given(method("POST"))
        .and(path("/register2"))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({"client_id": "client-2"})))
        .mount(&mocks._auth)
        .await;
    authorize(&app, &cookie, &row.id).await;

    let query = redeemable(&mocks.provider, &stale_url);
    let (status, page) = callback(&app, &format!("{cookie}; {stale_nonce}"), &query).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(page.contains("changed"), "{page}");
}

#[tokio::test]
async fn an_unavailable_token_endpoint_does_not_force_reauthorization() {
    let mocks = mocks(None).await;
    let (state, row) = connect_with_grant(&mocks).await;
    let key = (*common::test_credential_key()).clone();
    let grant = Grant::load(&state.pool, &key, &row.id, &mocks.mcp_url)
        .await
        .unwrap()
        .unwrap();
    *mocks.provider.unavailable.lock().unwrap() = true;
    assert!(matches!(
        grant.refresh_after("at-1").await,
        Err(saturn::mcp::remote::oauth::GrantError::Transient(_))
    ));
    *mocks.provider.unavailable.lock().unwrap() = false;
    assert_eq!(grant.refresh_after("at-1").await.unwrap(), "at-2");
}

#[tokio::test]
async fn deleting_stops_the_retry_loop_at_once() {
    let (_server, url) = open_server(OpenMcp {
        failures_left: Arc::new(Mutex::new(u32::MAX)),
        ..Default::default()
    })
    .await;
    let pool = common::test_pool().await;
    let supervisor = McpSupervisor::new(pool.clone(), Default::default());
    supervisor.set_timing(McpTiming {
        retry_backoff: vec![Duration::from_secs(3600)],
        ..McpTiming::default()
    });
    let (_, row) = remote_row(&pool, &url).await;
    assert!(supervisor
        .register_remote(spec(&row.id, &url))
        .await
        .is_err());
    assert!(supervisor.is_retrying(&row.id));
    supervisor.deregister(&row.id).await;
    let stopped = || async { !supervisor.is_retrying(&row.id) };
    common::wait_until(
        "retry loop stops on deregister",
        Duration::from_secs(1),
        stopped,
    )
    .await;
}

fn public_client_input(setup: &Value, scope: &str) -> Value {
    json!({
        "server": setup["server"], "issuer": setup["issuer"],
        "authorization_endpoint": setup["authorization_endpoint"],
        "token_endpoint": setup["token_endpoint"],
        "redirect_uri": setup["redirect_uri"],
        "scopes": [scope], "client_id": "client-1"
    })
}

#[tokio::test]
async fn pre_registered_public_client_grants_only_selected_scope_and_reconnects() {
    let mocks = mocks_with(None, |meta, resource| {
        meta.as_object_mut()
            .unwrap()
            .remove("registration_endpoint");
        resource["scopes_supported"] = json!(["labels.readonly", "send", "delete"]);
    })
    .await;
    let (app, state, cookie) = app_as_owner(true).await;
    let owner = Api::new(&app, &cookie);
    let (agent, mut row) = remote_row(&state.pool, &mocks.mcp_url).await;
    row.config["oauth_guide"] = json!({
        "client_url":"https://example.com/clients", "steps":["Create a web client"],
        "recommended_scopes":["labels.readonly"]
    });
    let config = row.config.to_string();
    db::update_integration(&state.pool, &row.id, None, Some(&config), None)
        .await
        .unwrap();
    park(&state, &row, &mocks.mcp_url).await;
    let response = authorize_request(&app, &cookie, &row.id, Some(&agent.id)).await;
    assert_eq!(response.header("cache-control"), "no-store");
    assert!(!response.headers.contains_key("set-cookie"));
    let setup = response.ok()["setup"].clone();
    assert_eq!(setup["server"], mocks.mcp_url);
    assert_eq!(setup["issuer"], format!("{}/", mocks._auth.uri()));
    assert_eq!(
        setup["redirect_uri"],
        "http://localhost/api/v1/mcp/oauth/callback"
    );
    assert_eq!(setup["secret_required"], false);
    assert_eq!(setup["client_saved"], false);
    assert_eq!(setup["guide"], row.config["oauth_guide"]);
    assert!(setup["scopes"]
        .as_array()
        .unwrap()
        .contains(&json!("delete")));
    let url = format!(
        "/api/v1/integrations/{}/mcp/authorize?agent_id={}",
        row.id, agent.id
    );
    let mut input = public_client_input(&setup, "labels.readonly");
    for (field, value) in [
        ("scopes", json!(["labels.readonly send"])),
        ("scopes", json!(["other"])),
        ("token_endpoint", json!("https://other.example/token")),
        ("redirect_uri", json!("https://other.example/callback")),
        ("unexpected_field", json!(true)),
    ] {
        let mut invalid = input.clone();
        invalid[field] = value;
        let response = owner.post(&url, invalid).await;
        assert!(!response.status.is_success(), "{field}");
        assert!(!response.text.contains("unexpected_field"), "{field}");
    }
    assert!(db::get_mcp_oauth_record(&state.pool, &row.id)
        .await
        .unwrap()
        .is_none());
    let (auth, _) = read_authorization(owner.post(&url, input.clone()).await);
    assert_eq!(param(&auth, "scope"), "labels.readonly");
    assert_eq!(param(&auth, "redirect_uri"), setup["redirect_uri"]);
    let retry = authorize_request(&app, &cookie, &row.id, Some(&agent.id)).await;
    assert_eq!(retry.body["setup"]["client_saved"], true);
    assert!(!retry.text.contains("client-1"));
    input.as_object_mut().unwrap().remove("client_id");
    let (auth, nonce) = read_authorization(owner.post(&url, input).await);
    let query = redeemable(&mocks.provider, &auth);
    let (status, page) = callback(&app, &format!("{cookie}; {nonce}"), &query).await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(status_of(&state.pool, &row.id).await, "connected");
    mocks.provider.valid.lock().unwrap().clear();
    state.mcp.call_tool(&row.id, "echo", None).await.unwrap();
    assert_eq!(*mocks.provider.refreshes.lock().unwrap(), 1);
    let requests = mocks._auth.received_requests().await.unwrap();
    assert!(requests.iter().all(|req| req.url.path() != "/register"));

    Mock::given(method("GET"))
        .and(path("/.well-known/oauth-protected-resource"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "resource": mocks.mcp_url, "authorization_servers": [mocks._auth.uri()]
        })))
        .with_priority(1)
        .mount(&mocks._mcp)
        .await;
    let response = authorize_request(&app, &cookie, &row.id, None).await;
    assert!(response.is(StatusCode::BAD_GATEWAY).get("setup").is_none());
}

#[tokio::test]
async fn confidential_client_setup_requires_credentials_and_never_registers() {
    let mocks = mocks_with(None, |meta, resource| {
        meta.as_object_mut()
            .unwrap()
            .remove("registration_endpoint");
        meta["token_endpoint_auth_methods_supported"] =
            json!(["client_secret_post", "client_secret_basic"]);
        resource["scopes_supported"] = json!([
            "https://www.googleapis.com/auth/gmail.labels.readonly",
            "https://mail.google.com/"
        ]);
    })
    .await;
    let (app, state, cookie) = app_as_owner(true).await;
    let (_, row) = remote_row(&state.pool, &mocks.mcp_url).await;
    let body = authorize_request(&app, &cookie, &row.id, None).await.body;
    let setup = &body["setup"];
    assert_eq!(setup["secret_required"], true);
    assert_eq!(setup["secret_supported"], true);
    assert!(body.get("authorization_url").is_none());
    let scope = "https://www.googleapis.com/auth/gmail.labels.readonly";
    let uri = format!("/api/v1/integrations/{}/mcp/authorize", row.id);
    let response = Api::new(&app, &cookie)
        .post(&uri, public_client_input(setup, scope))
        .await;
    assert!(!response.status.is_success());
    assert!(mocks
        ._auth
        .received_requests()
        .await
        .unwrap()
        .iter()
        .all(|req| req.method == Method::GET));
    assert!(db::get_mcp_oauth_record(&state.pool, &row.id)
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn malformed_scope_metadata_cannot_offer_default_access() {
    for bad in [
        json!(null),
        json!(true),
        json!([123]),
        json!(["read", null]),
    ] {
        let mocks = mocks_with(None, |meta, resource| {
            meta.as_object_mut()
                .unwrap()
                .remove("registration_endpoint");
            resource["scopes_supported"] = bad.clone();
        })
        .await;
        let error = refused_authorization(&mocks.mcp_url).await;
        assert!(error.contains("scope list"), "{bad}: {error}");
    }
}

#[tokio::test]
async fn desktop_launch_binds_the_provider_callback_to_the_external_browser() {
    let mocks = mocks(None).await;
    let (app, state, owner) = app_as_owner(true).await;
    let (agent, row) = remote_row(&state.pool, &mocks.mcp_url).await;
    park(&state, &row, &mocks.mcp_url).await;
    let path = format!(
        "/api/v1/integrations/{}/mcp/authorize?desktop=true&agent_id={}",
        row.id, agent.id
    );
    let anon = Api::anon(&app);
    let start = Api::new(&app, &owner).call(Method::POST, &path, None).await;
    assert!(!start.headers.contains_key("set-cookie"));
    assert_eq!(start.header("cache-control"), "no-store");
    let start = start.ok();
    let (launch, ticket) = start["authorization_url"]
        .as_str()
        .unwrap()
        .split_once('#')
        .unwrap();
    assert_eq!(launch, "/api/v1/mcp/oauth/launch");
    assert_eq!(ticket.len(), 64);
    assert!(ticket
        .bytes()
        .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()));
    assert_eq!(start["server"], "127.0.0.1");
    let landing = anon.get(launch).await;
    assert_eq!(landing.status, StatusCode::OK);
    assert_eq!(landing.header("referrer-policy"), "no-referrer");
    assert_eq!(landing.header("cache-control"), "no-store");
    assert!(!landing.headers.contains_key("set-cookie"));
    let redeem = || common::json_req(Method::POST, launch, "", &json!({"ticket": ticket}));
    let mut foreign = redeem();
    foreign
        .headers_mut()
        .insert("origin", "https://foreign.example".parse().unwrap());
    anon.send(foreign).await.is(StatusCode::FORBIDDEN);
    let response = anon.send(redeem()).await;
    assert_eq!(response.headers.get_all("set-cookie").iter().count(), 1);
    let (auth, nonce) = read_authorization(response);
    assert!(nonce.starts_with(&format!("saturn_mcp_oauth_{}=", row.id)));
    Api::new(&app, &nonce)
        .call(Method::POST, &path, None)
        .await
        .is(StatusCode::UNAUTHORIZED);
    anon.send(redeem()).await.is(StatusCode::GONE);
    assert!(auth
        .as_str()
        .starts_with(&format!("{}/authorize?", mocks._auth.uri())));
    let query = redeemable(&mocks.provider, &auth);
    assert_eq!(
        callback(&app, &owner, &query).await.0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(callback(&app, "", &query).await.0, StatusCode::FORBIDDEN);
    assert_eq!(callback(&app, &nonce, &query).await.0, StatusCode::OK);
    assert_eq!(
        callback(&app, &nonce, &query).await.0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(status_of(&state.pool, &row.id).await, "connected");
}
