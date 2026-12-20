//! Remote MCP over Streamable HTTP with OAuth 2.1, end to end against a mock
//! authorization server and a mock MCP server (both wiremock on loopback).

use std::sync::{Arc, Mutex};

use axum::http::{Method, StatusCode};
use base64::Engine as _;
use saturn::db;
use saturn::events::SystemEvent;
use saturn::mcp::remote::{oauth::Grant, waiters};
use saturn::mcp::remote::{RemoteAuthMode, RemoteSpec};
use saturn::mcp::{McpError, McpSupervisor, McpTiming};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tower::ServiceExt;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

use crate::common;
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

struct TokenEndpoint(Provider);

impl Respond for TokenEndpoint {
    fn respond(&self, req: &Request) -> ResponseTemplate {
        let form: std::collections::HashMap<String, String> =
            url::form_urlencoded::parse(&req.body)
                .into_owned()
                .collect();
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
                issue("at-2", "rt-2").set_delay(std::time::Duration::from_millis(150))
            }
            _ => ResponseTemplate::new(400).set_body_json(json!({"error": "invalid_grant"})),
        }
    }
}

struct RevokeEndpoint(Provider);

impl Respond for RevokeEndpoint {
    fn respond(&self, req: &Request) -> ResponseTemplate {
        let form: std::collections::HashMap<String, String> =
            url::form_urlencoded::parse(&req.body)
                .into_owned()
                .collect();
        if let Some(token) = form.get("token") {
            self.0.revoked.lock().unwrap().push(token.clone());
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
    let agent =
        common::create_test_agent(pool, &format!("linear-user-{}", uuid::Uuid::new_v4()), None)
            .await;
    let config = json!({
        "kind": "mcp", "server_target": url, "server_kind": "http",
        "available_tools": [], "status": "connecting",
        "credential_status": "n_a", "auth": "oauth"
    });
    let row = db::create_attached_integration(
        pool,
        &db::NewAttachedIntegration::by_agent("mcp", "linear", &config.to_string(), &agent.id),
    )
    .await
    .unwrap();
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

/// POST authorize; returns (authorization URL, browser nonce cookie pair).
async fn authorize(app: &axum::Router, cookie: &str, id: &str) -> (url::Url, String) {
    read_authorization(authorize_request(app, cookie, id, None).await).await
}

async fn authorize_request(
    app: &axum::Router,
    cookie: &str,
    id: &str,
    agent_id: Option<&str>,
) -> axum::response::Response {
    let mut url = format!("/api/v1/integrations/{id}/mcp/authorize");
    if let Some(agent_id) = agent_id {
        url.push_str(&format!("?agent_id={agent_id}"));
    }
    app.clone()
        .oneshot(common::req(Method::POST, &url, cookie))
        .await
        .unwrap()
}

async fn read_authorization(response: axum::response::Response) -> (url::Url, String) {
    assert_eq!(response.headers()["cache-control"], "no-store");
    let set_cookie = response
        .headers()
        .get("set-cookie")
        .map(|v| v.to_str().unwrap().to_string());
    let status = response.status();
    let body = common::body_json(response).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let nonce = set_cookie.expect("nonce cookie");
    assert!(
        nonce.contains("HttpOnly") && nonce.contains("SameSite=Lax"),
        "{nonce}"
    );
    let pair = nonce.split(';').next().unwrap().to_string();
    (
        url::Url::parse(body["authorization_url"].as_str().unwrap()).unwrap(),
        pair,
    )
}

fn param(url: &url::Url, key: &str) -> String {
    url.query_pairs()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.into_owned())
        .unwrap_or_default()
}

async fn callback(app: &axum::Router, cookie: &str, query: &str) -> (StatusCode, String) {
    let response = app
        .clone()
        .oneshot(common::get_req(
            &format!("/api/v1/mcp/oauth/callback?{query}"),
            cookie,
        ))
        .await
        .unwrap();
    let status = response.status();
    let bytes = http_body_util::BodyExt::collect(response.into_body())
        .await
        .unwrap()
        .to_bytes();
    (status, String::from_utf8_lossy(&bytes).to_string())
}

async fn status_of(pool: &sqlx::SqlitePool, id: &str) -> String {
    db::get_integration(pool, id).await.unwrap().unwrap().config["status"]
        .as_str()
        .unwrap_or_default()
        .to_string()
}

#[tokio::test]
async fn oauth_flow_discovers_registers_exchanges_refreshes_and_revokes() {
    let mocks = mocks(None).await;
    let (app, state) = common::test_app_with_config_and_state(common::test_config()).await;
    let cookie = common::make_test_cookie(&app, "owner").await.unwrap();
    let pool = state.pool.clone();
    let (agent, row) = remote_row(&pool, &mocks.mcp_url).await;

    let (events, mut rx) = tokio::sync::broadcast::channel(32);
    let announcing = McpSupervisor::with_events(pool.clone(), Default::default(), events);
    let parked = announcing
        .register_remote(spec(&row.id, &mocks.mcp_url))
        .await;
    assert!(matches!(parked, Err(McpError::NeedsAuthorization(ref m)) if m.contains("Authorize")));
    assert_eq!(status_of(&pool, &row.id).await, "needs_authorization");
    let mut announced = false;
    while let Ok(event) = rx.try_recv() {
        if let SystemEvent::IntegrationAuthorizationRequired {
            id,
            agent_id,
            integration_name: name,
            inline,
        } = event
        {
            assert_eq!(
                (id.as_str(), agent_id.as_str(), name.as_str()),
                (row.id.as_str(), agent.id.as_str(), "linear")
            );
            assert!(!inline);
            announced = true;
        }
    }
    assert!(
        announced,
        "integration.authorization_required must be emitted"
    );
    let listed = common::body_json(
        app.clone()
            .oneshot(common::get_req(
                &format!("/api/v1/integrations/{}", row.id),
                &cookie,
            ))
            .await
            .unwrap(),
    )
    .await;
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
    *mocks.provider.challenge.lock().unwrap() = Some(param(&auth_url, "code_challenge"));
    let state_param = param(&auth_url, "state");

    let (status, page) = callback(
        &app,
        &format!("{cookie}; {nonce}"),
        &format!("code=good-code&state={state_param}"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(status_of(&pool, &row.id).await, "connected");
    let tools = state.mcp.list_tools(&row.id).await.unwrap();
    assert_eq!(tools[0].name, "echo");
    assert!(db::get_next_message(&pool, &agent.id, None)
        .await
        .unwrap()
        .is_none());

    let blob = db::get_mcp_oauth_record(&pool, &row.id)
        .await
        .unwrap()
        .unwrap()
        .0;
    let raw = String::from_utf8_lossy(&blob);
    assert!(!raw.contains("at-1") && !raw.contains("rt-1") && !raw.contains("client-1"));
    let plain = saturn::credentials::decrypt(&common::test_credential_key(), &blob).unwrap();
    assert!(
        plain.contains("at-1"),
        "record must hold the grant, encrypted"
    );

    let replay = callback(
        &app,
        &format!("{cookie}; {nonce}"),
        &format!("code=good-code&state={state_param}"),
    )
    .await;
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
    let plain = saturn::credentials::decrypt(
        &common::test_credential_key(),
        &db::get_mcp_oauth_record(&pool, &row.id)
            .await
            .unwrap()
            .unwrap()
            .0,
    )
    .unwrap();
    assert!(plain.contains("at-2") && plain.contains("rt-2"));

    let surfaces = [
        db::get_integration(&pool, &row.id)
            .await
            .unwrap()
            .unwrap()
            .config
            .to_string(),
        shown,
        common::body_json(
            app.clone()
                .oneshot(common::get_req(
                    &format!("/api/v1/integrations/{}", row.id),
                    &cookie,
                ))
                .await
                .unwrap(),
        )
        .await
        .to_string(),
    ];
    for surface in surfaces {
        for secret in ["at-1", "at-2", "rt-1", "rt-2", &state_param] {
            assert!(!surface.contains(secret), "{secret} leaked into {surface}");
        }
    }

    let deleted = app
        .clone()
        .oneshot(common::req(
            Method::DELETE,
            &format!("/api/v1/integrations/{}", row.id),
            &cookie,
        ))
        .await
        .unwrap();
    assert!(deleted.status().is_success(), "{}", deleted.status());
    let revoked = mocks.provider.revoked.lock().unwrap().clone();
    assert_eq!(revoked, vec!["rt-2".to_string(), "at-2".to_string()]);
    assert!(db::get_mcp_oauth_record(&pool, &row.id)
        .await
        .unwrap()
        .is_none());
}

async fn app_with_announcing_mcp() -> (axum::Router, saturn::api::AppState) {
    let (_, mut state) = common::test_app_with_config_and_state(common::test_config()).await;
    state.mcp =
        McpSupervisor::with_events(state.pool.clone(), Default::default(), state.events.clone());
    (saturn::api::router(state.clone()), state)
}

async fn record_waiters(pool: &sqlx::SqlitePool, integration: &str, agents: &[&str]) {
    let mut tx = pool.begin().await.unwrap();
    for agent in agents {
        waiters::record(&mut tx, agent, integration).await.unwrap();
    }
    tx.commit().await.unwrap();
}

async fn waiter_count(pool: &sqlx::SqlitePool, integration: &str) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM mcp_authorization_waiters WHERE integration_id = ?")
        .bind(integration)
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn inline_oauth_requires_same_viewer_and_current_persistent_agent_reach() {
    let mocks = mocks(None).await;
    let (app, state) = app_with_announcing_mcp().await;
    let owner = common::make_test_cookie(&app, "owner").await.unwrap();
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
    assert_eq!(
        authorize_request(&app, &owner, &row.id, Some(&agent.id))
            .await
            .status(),
        StatusCode::CONFLICT,
    );
    let mut events = state.events.subscribe();
    assert!(matches!(
        state
            .mcp
            .register_remote_for_tool(spec(&row.id, &mocks.mcp_url))
            .await,
        Err(McpError::NeedsAuthorization(_))
    ));
    assert!(std::iter::from_fn(|| events.try_recv().ok()).any(|event| matches!(
        event, SystemEvent::IntegrationAuthorizationRequired { id, inline: true, .. } if id == row.id
    )));
    assert!(matches!(
        state.mcp.call_tool_for_agent(&row.id, "echo", None).await,
        Err(McpError::NeedsAuthorization(_))
    ));
    assert!(matches!(
        state.mcp.call_tool_for_agent("missing", "echo", None).await,
        Err(McpError::NotRegistered(_))
    ));
    let without_operator = owner.split(';').next().unwrap();
    let denied = authorize_request(&app, without_operator, &row.id, Some(&agent.id)).await;
    assert_eq!(denied.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        common::body_json(denied).await["code"],
        "human_authority_required"
    );
    for denied in [&offscope.id, &fork.id] {
        assert_eq!(
            authorize_request(&app, &owner, &row.id, Some(denied))
                .await
                .status(),
            StatusCode::NOT_FOUND,
        );
    }
    let (auth, nonce) =
        read_authorization(authorize_request(&app, &owner, &row.id, Some(&agent.id)).await).await;
    *mocks.provider.challenge.lock().unwrap() = Some(param(&auth, "code_challenge"));
    let query = format!("code=good-code&state={}", param(&auth, "state"));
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
    sqlx::query(
        "CREATE TRIGGER require_replayable_grant BEFORE UPDATE ON mcp_oauth
        WHEN (SELECT json_extract(config, '$.status') FROM integrations
              WHERE id = NEW.integration_id) != 'connecting'
        BEGIN SELECT RAISE(ABORT, 'grant would be skipped after restart'); END",
    )
    .execute(pool)
    .await
    .unwrap();
    let (status, page) = callback(&app, &format!("{owner}; {nonce}"), &query).await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(status_of(pool, &row.id).await, "connected");
    assert_eq!(waiter_count(pool, &row.id).await, 0);
    assert!(db::get_next_message(pool, &agent.id, None)
        .await
        .unwrap()
        .is_some());
    assert_eq!(
        authorize_request(&app, &owner, &row.id, Some(&agent.id))
            .await
            .status(),
        StatusCode::CONFLICT,
    );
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
    assert_eq!(
        second
            .clone()
            .oneshot(common::get_req("/api/v1/me", &cookie))
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );

    let (agent, row) = remote_row(&state.pool, &mocks.mcp_url).await;
    assert!(matches!(
        state
            .mcp
            .register_remote_for_tool(spec(&row.id, &mocks.mcp_url))
            .await,
        Err(McpError::NeedsAuthorization(_))
    ));
    assert_eq!(
        authorize_request(&second, &cookie, &row.id, Some(&agent.id))
            .await
            .status(),
        StatusCode::NOT_FOUND
    );
    let (auth, nonce) =
        read_authorization(authorize_request(&first, &cookie, &row.id, Some(&agent.id)).await)
            .await;
    *mocks.provider.challenge.lock().unwrap() = Some(param(&auth, "code_challenge"));
    let query = format!("code=good-code&state={}", param(&auth, "state"));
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
        let (_, state) = app_with_announcing_mcp().await;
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
        assert_eq!(inline, has_waiter && !detach);
        assert_eq!(status_of(pool, &row.id).await, "needs_authorization");
    }
}

#[tokio::test]
async fn inline_callback_does_not_keep_a_waiter_if_saving_the_grant_fails() {
    let mocks = mocks(None).await;
    let (app, state) = common::test_app_with_config_and_state(common::test_config()).await;
    let cookie = common::make_test_cookie(&app, "owner").await.unwrap();
    let pool = &state.pool;
    let (agent, row) = remote_row(pool, &mocks.mcp_url).await;
    assert!(matches!(
        state
            .mcp
            .register_remote_for_tool(spec(&row.id, &mocks.mcp_url))
            .await,
        Err(McpError::NeedsAuthorization(_))
    ));
    let (auth, nonce) =
        read_authorization(authorize_request(&app, &cookie, &row.id, Some(&agent.id)).await).await;
    *mocks.provider.challenge.lock().unwrap() = Some(param(&auth, "code_challenge"));
    let query = format!("code=good-code&state={}", param(&auth, "state"));
    sqlx::query(
        "CREATE TRIGGER refuse_grant BEFORE UPDATE ON mcp_oauth
                BEGIN SELECT RAISE(ABORT, 'injected grant write failure'); END",
    )
    .execute(pool)
    .await
    .unwrap();
    let (status, _) = callback(&app, &format!("{cookie}; {nonce}"), &query).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(waiter_count(pool, &row.id).await, 0);
    assert_eq!(status_of(pool, &row.id).await, "needs_authorization");
    assert!(db::get_next_message(pool, &agent.id, None)
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn authorization_waiters_drain_only_after_connection_and_preserve_workstream() {
    let mocks = mocks(None).await;
    let (app, state) = common::test_app_with_config_and_state(common::test_config()).await;
    quick(&state.mcp);
    let cookie = common::make_test_cookie(&app, "owner").await.unwrap();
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
    assert!(matches!(
        state
            .mcp
            .register_remote_for_tool(spec(&row.id, &mocks.mcp_url))
            .await,
        Err(McpError::NeedsAuthorization(_))
    ));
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
    *mocks.provider.challenge.lock().unwrap() = Some(param(&auth, "code_challenge"));
    *mocks.provider.mcp_unavailable.lock().unwrap() = true;
    let query = format!("code=good-code&state={}", param(&auth, "state"));
    let (status, page) = callback(&app, &format!("{cookie}; {nonce}"), &query).await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert!(page.contains("connecting failed"), "{page}");
    state.mcp.notify_authorization_waiters(&row.id).await;
    assert!(db::get_next_message(pool, &agent.id, Some("work"))
        .await
        .unwrap()
        .is_none());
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
    let notice = db::get_next_message(pool, &agent.id, Some("work"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(notice.sender, db::MessageSender::System);
    assert_eq!(notice.msg_type, db::MessageType::System);
    assert_eq!(notice.urgency, db::Urgency::Normal);
    assert_eq!(notice.workstream.as_deref(), Some("work"));
    assert!(notice.payload.contains(&row.id));
    assert!(notice.payload.contains("No earlier tool call was retried"));
    for agent in [&detached, &terminated, &newcomer] {
        assert!(db::get_next_message(pool, &agent.id, None)
            .await
            .unwrap()
            .is_none());
    }

    record_waiters(pool, &row.id, &[&newcomer.id, &newcomer.id]).await;
    sqlx::query(
        "CREATE TRIGGER refuse_waiter_drain BEFORE DELETE ON mcp_authorization_waiters
                BEGIN SELECT RAISE(ABORT, 'injected waiter deletion failure'); END",
    )
    .execute(pool)
    .await
    .unwrap();
    state.mcp.notify_authorization_waiters(&row.id).await;
    assert_eq!(waiter_count(pool, &row.id).await, 1);
    assert!(db::get_next_message(pool, &newcomer.id, None)
        .await
        .unwrap()
        .is_none());
    sqlx::query("DROP TRIGGER refuse_waiter_drain")
        .execute(pool)
        .await
        .unwrap();
    state.mcp.notify_authorization_waiters(&row.id).await;
    state.mcp.notify_authorization_waiters(&row.id).await;
    assert_eq!(waiter_count(pool, &row.id).await, 0);
    let notice = db::get_next_message(pool, &newcomer.id, None)
        .await
        .unwrap()
        .unwrap();
    db::mark_message_processed(pool, &notice.id).await.unwrap();
    assert!(db::get_next_message(pool, &newcomer.id, None)
        .await
        .unwrap()
        .is_none());
    let requests = mocks._mcp.received_requests().await.unwrap();
    assert!(!requests
        .iter()
        .filter_map(|request| serde_json::from_slice::<Value>(&request.body).ok())
        .any(|body| body["method"] == "tools/call"));
}

#[tokio::test]
async fn callbacks_with_wrong_expired_or_foreign_state_are_refused() {
    let mocks = mocks(None).await;
    let (app, state) = common::test_app_with_config_and_state(common::test_config()).await;
    let cookie = common::make_test_cookie(&app, "owner").await.unwrap();
    let pool = state.pool.clone();
    let (_, row) = remote_row(&pool, &mocks.mcp_url).await;
    let granted = || async {
        let blob = db::get_mcp_oauth_record(&pool, &row.id)
            .await
            .unwrap()
            .unwrap()
            .0;
        saturn::credentials::decrypt(&common::test_credential_key(), &blob)
            .unwrap()
            .contains("at-1")
    };

    let (auth_url, nonce) = authorize(&app, &cookie, &row.id).await;
    *mocks.provider.challenge.lock().unwrap() = Some(param(&auth_url, "code_challenge"));
    let state_param = param(&auth_url, "state");

    let (status, page) = callback(
        &app,
        &format!("{cookie}; {nonce}"),
        "code=good-code&state=forged",
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(page.contains("unknown"), "{page}");

    let (status, page) = callback(
        &app,
        &cookie,
        &format!("code=good-code&state={state_param}"),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "missing browser nonce");
    assert!(page.contains("different browser"), "{page}");
    let (status, page) = callback(
        &app,
        &cookie,
        &format!("error=redirect_uri_mismatch&state={state_param}"),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(page.contains("exact redirect URI"));

    let (status, _) = callback(&app, &nonce, &format!("code=good-code&state={state_param}")).await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "callback needs launcher authority"
    );
    assert!(!granted().await, "no refused callback may mint a grant");

    let (status, page) = callback(
        &app,
        &format!("{cookie}; {nonce}"),
        &format!("code=good-code&state={state_param}"),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "a foreign browser must not burn the owner's link: {page}"
    );
    assert!(granted().await);

    let (auth_url, nonce) = authorize(&app, &cookie, &row.id).await;
    sqlx::query("UPDATE mcp_oauth_states SET expires_at = 0")
        .execute(&pool)
        .await
        .unwrap();
    let (status, page) = callback(
        &app,
        &format!("{cookie}; {nonce}"),
        &format!("code=good-code&state={}", param(&auth_url, "state")),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(page.contains("expired"), "{page}");
}

#[tokio::test]
async fn metadata_pointing_at_private_addresses_is_refused() {
    let mocks = mocks(Some("https://169.254.169.254/")).await;
    let (app, state) = common::test_app_with_config_and_state(common::test_config()).await;
    let cookie = common::make_test_cookie(&app, "owner").await.unwrap();
    let (_, row) = remote_row(&state.pool, &mocks.mcp_url).await;
    let response = app
        .clone()
        .oneshot(common::req(
            Method::POST,
            &format!("/api/v1/integrations/{}/mcp/authorize", row.id),
            &cookie,
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    let body = common::body_json(response).await;
    assert!(
        body["error"]
            .as_str()
            .unwrap()
            .contains("not a public address"),
        "{body}"
    );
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
    let (app, pool, cookie) = common::test_app_authed().await;
    let agent = common::create_test_agent(&pool, "a", None).await;
    let config = json!({"kind": "mcp", "server_target": "https://mcp.example/mcp",
        "server_kind": "http", "status": "pending_credentials",
        "credential_status": "missing", "auth": "bearer"});
    let row = db::create_attached_integration(
        &pool,
        &db::NewAttachedIntegration::by_agent("mcp", "b", &config.to_string(), &agent.id),
    )
    .await
    .unwrap();
    let response = app
        .oneshot(common::req(
            Method::POST,
            &format!("/api/v1/integrations/{}/mcp/authorize", row.id),
            &cookie,
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CONFLICT);
}

async fn connect_with_grant(
    mocks: &Mocks,
) -> (axum::Router, saturn::api::AppState, db::Integration) {
    let (app, state) = app_with_announcing_mcp().await;
    let cookie = common::make_test_cookie(&app, "owner").await.unwrap();
    let (_, row) = remote_row(&state.pool, &mocks.mcp_url).await;
    let (auth_url, nonce) = authorize(&app, &cookie, &row.id).await;
    *mocks.provider.challenge.lock().unwrap() = Some(param(&auth_url, "code_challenge"));
    let (status, page) = callback(
        &app,
        &format!("{cookie}; {nonce}"),
        &format!("code=good-code&state={}", param(&auth_url, "state")),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{page}");
    (app, state, row)
}

#[tokio::test]
async fn concurrent_tool_calls_see_the_same_parked_authorization_state() {
    let mocks = mocks(None).await;
    let (_app, state, row) = connect_with_grant(&mocks).await;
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
    let announcements: Vec<_> = std::iter::from_fn(|| events.try_recv().ok())
        .filter_map(|event| match event {
            SystemEvent::IntegrationAuthorizationRequired { id, inline, .. } if id == row.id => {
                Some(inline)
            }
            _ => None,
        })
        .collect();
    assert_eq!(announcements, [true]);
}

#[tokio::test]
async fn concurrent_refreshes_rotate_the_refresh_token_once() {
    let mocks = mocks(None).await;
    let (_app, state, row) = connect_with_grant(&mocks).await;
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
    assert!(db::put_mcp_oauth_record(&pool, &row.id, b"a", None)
        .await
        .unwrap());
    assert!(!db::put_mcp_oauth_record(&pool, &row.id, b"b", None)
        .await
        .unwrap());
    let (_, version) = db::get_mcp_oauth_record(&pool, &row.id)
        .await
        .unwrap()
        .unwrap();
    assert!(
        db::put_mcp_oauth_record(&pool, &row.id, b"c", Some(version))
            .await
            .unwrap()
    );
    assert!(
        !db::put_mcp_oauth_record(&pool, &row.id, b"d", Some(version))
            .await
            .unwrap(),
        "a stale writer must not clobber a newer grant"
    );
    let (blob, _) = db::get_mcp_oauth_record(&pool, &row.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(blob, b"c");
}

async fn refused_authorization(mocks: &Mocks) -> String {
    let (app, state) = common::test_app_with_config_and_state(common::test_config()).await;
    let cookie = common::make_test_cookie(&app, "owner").await.unwrap();
    let (_, row) = remote_row(&state.pool, &mocks.mcp_url).await;
    let response = app
        .oneshot(common::req(
            Method::POST,
            &format!("/api/v1/integrations/{}/mcp/authorize", row.id),
            &cookie,
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    common::body_json(response).await["error"]
        .as_str()
        .unwrap_or_default()
        .to_string()
}

#[tokio::test]
async fn metadata_must_bind_issuer_resource_and_pkce_and_split_origins_need_iss() {
    let elsewhere = MockServer::start().await;
    let elsewhere_uri = elsewhere.uri();

    let mixup = mocks_with(None, |meta, _| {
        meta["authorization_endpoint"] = json!(format!("{elsewhere_uri}/authorize"));
    })
    .await;
    let error = refused_authorization(&mixup).await;
    assert!(error.contains("does not send `iss`"), "{error}");
    let split_token = mocks_with(None, |meta, _| {
        meta["token_endpoint"] = json!(format!("{elsewhere_uri}/token"));
    })
    .await;
    let error = refused_authorization(&split_token).await;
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
    let (app, state) = common::test_app_with_config_and_state(common::test_config()).await;
    let cookie = common::make_test_cookie(&app, "owner").await.unwrap();
    let (_, row) = remote_row(&state.pool, &split.mcp_url).await;
    let (auth_url, nonce) = authorize(&app, &cookie, &row.id).await;
    *split.provider.challenge.lock().unwrap() = Some(param(&auth_url, "code_challenge"));
    let (status, page) = callback(
        &app,
        &format!("{cookie}; {nonce}"),
        &format!(
            "code=good-code&state={}&iss={}",
            param(&auth_url, "state"),
            split._auth.uri()
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{page}");
    let blob = db::get_mcp_oauth_record(&state.pool, &row.id)
        .await
        .unwrap()
        .unwrap()
        .0;
    let plain = saturn::credentials::decrypt(&common::test_credential_key(), &blob).unwrap();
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
    *plain_mocks.provider.challenge.lock().unwrap() = Some(param(&auth_url, "code_challenge"));
    let (status, page) = callback(
        &app,
        &format!("{cookie}; {nonce}"),
        &format!(
            "code=good-code&state={}&iss=https://evil.example",
            param(&auth_url, "state")
        ),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "a present wrong iss is refused"
    );
    assert!(page.contains("different authorization server"), "{page}");

    let other_issuer = mocks_with(None, |meta, _| meta["issuer"] = json!(elsewhere_uri)).await;
    let error = refused_authorization(&other_issuer).await;
    assert!(error.contains("claims issuer"), "{error}");

    let other_resource = mocks_with(None, |_, prm| {
        prm["resource"] = json!("https://other.example/mcp");
    })
    .await;
    let error = refused_authorization(&other_resource).await;
    assert!(error.contains("not this server"), "{error}");

    let no_pkce = mocks_with(None, |meta, _| {
        meta["code_challenge_methods_supported"] = json!(["plain"]);
    })
    .await;
    let error = refused_authorization(&no_pkce).await;
    assert!(error.contains("S256"), "{error}");
}

#[tokio::test]
async fn callback_issuer_must_name_the_bound_authorization_server() {
    let mocks = mocks_with(None, |meta, _| {
        meta["authorization_response_iss_parameter_supported"] = json!(true);
    })
    .await;
    let (app, state) = common::test_app_with_config_and_state(common::test_config()).await;
    let cookie = common::make_test_cookie(&app, "owner").await.unwrap();
    let (_, row) = remote_row(&state.pool, &mocks.mcp_url).await;
    let issuer = mocks._auth.uri();
    for (iss, expected) in [
        (None, StatusCode::BAD_REQUEST),
        (Some("https://evil.example"), StatusCode::BAD_REQUEST),
        (Some(issuer.as_str()), StatusCode::OK),
    ] {
        let (auth_url, nonce) = authorize(&app, &cookie, &row.id).await;
        *mocks.provider.challenge.lock().unwrap() = Some(param(&auth_url, "code_challenge"));
        let mut query = format!("code=good-code&state={}", param(&auth_url, "state"));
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
    slow: Option<(&'static str, std::time::Duration)>,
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
        handshake: std::time::Duration::from_secs(1),
        call: std::time::Duration::from_secs(1),
        retry_backoff: vec![std::time::Duration::from_millis(100)],
    });
}

async fn wait_for_status(pool: &sqlx::SqlitePool, id: &str, wanted: &str) {
    for _ in 0..100 {
        if status_of(pool, id).await == wanted {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    panic!("{id} never reached {wanted}: {}", status_of(pool, id).await);
}

#[tokio::test]
async fn a_hung_tool_listing_or_call_is_bounded() {
    let slow = std::time::Duration::from_secs(10);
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
    assert!(started.elapsed() < std::time::Duration::from_secs(5));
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
    assert!(started.elapsed() < std::time::Duration::from_secs(5));
}

#[tokio::test]
async fn oversized_messages_are_refused() {
    let (_server, url) = open_server(OpenMcp {
        huge_call: true,
        ..Default::default()
    })
    .await;
    let pool = common::test_pool().await;
    let supervisor = McpSupervisor::new(pool.clone(), Default::default());
    supervisor.set_timing(McpTiming {
        call: std::time::Duration::from_secs(60),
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
    assert!(err.contains("exceeds"), "{err}");
}

#[tokio::test]
async fn an_oversized_sse_event_is_refused() {
    let (_server, url) = open_server(OpenMcp {
        huge_sse: true,
        ..Default::default()
    })
    .await;
    let pool = common::test_pool().await;
    let supervisor = McpSupervisor::new(pool.clone(), Default::default());
    supervisor.set_timing(McpTiming {
        call: std::time::Duration::from_secs(60),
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
    assert!(err.contains("exceeds"), "{err}");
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
    assert_eq!(supervisor.list_tools(&row.id).await.unwrap().len(), 1);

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
    let bearer = db::create_attached_integration(
        &pool,
        &db::NewAttachedIntegration::by_agent("mcp", "static", &config.to_string(), &agent.id),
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
        &format!("mcp:{}:MCP_BEARER_TOKEN", bearer.id),
        saturn::credentials::encrypt(&key, "static-1"),
    )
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
        slow: Some(("initialize", std::time::Duration::from_secs(30))),
        ..Default::default()
    })
    .await;
    let (_open, open_url) = open_server(OpenMcp::default()).await;
    let pool = common::test_pool().await;
    let (_, hung) = remote_row(&pool, &hung_url).await;
    let agent = common::create_test_agent(&pool, "other-user", None).await;
    let config = json!({"kind": "mcp", "server_target": open_url, "server_kind": "http",
        "status": "connecting", "credential_status": "n_a", "auth": "oauth"});
    let open = db::create_attached_integration(
        &pool,
        &db::NewAttachedIntegration::by_agent("mcp", "open", &config.to_string(), &agent.id),
    )
    .await
    .unwrap();
    let supervisor = McpSupervisor::new(pool.clone(), Default::default());
    supervisor.set_timing(McpTiming {
        handshake: std::time::Duration::from_secs(20),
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
        slow: Some(("initialize", std::time::Duration::from_millis(500))),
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
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    db::delete_integration(&pool, &row.id).await.unwrap();
    assert!(connecting.await.unwrap().is_err());
    assert!(matches!(
        supervisor.list_tools(&row.id).await,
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
async fn streamed_oversized_oauth_metadata_is_cut_off() {
    let url = endless_body_server(64).await;
    let (app, state) = common::test_app_with_config_and_state(common::test_config()).await;
    let cookie = common::make_test_cookie(&app, "owner").await.unwrap();
    let (_, row) = remote_row(&state.pool, &url).await;
    let response = app
        .oneshot(common::req(
            Method::POST,
            &format!("/api/v1/integrations/{}/mcp/authorize", row.id),
            &cookie,
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    let error = common::body_json(response).await["error"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    assert!(error.contains("exceeds"), "{error}");
}

#[tokio::test]
async fn a_link_from_before_the_registration_changed_cannot_be_redeemed() {
    let mocks = mocks(None).await;
    let (app, state) = common::test_app_with_config_and_state(common::test_config()).await;
    let cookie = common::make_test_cookie(&app, "owner").await.unwrap();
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

    *mocks.provider.challenge.lock().unwrap() = Some(param(&stale_url, "code_challenge"));
    let (status, page) = callback(
        &app,
        &format!("{cookie}; {stale_nonce}"),
        &format!("code=good-code&state={}", param(&stale_url, "state")),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(page.contains("changed"), "{page}");
}

#[tokio::test]
async fn an_unavailable_token_endpoint_does_not_force_reauthorization() {
    let mocks = mocks(None).await;
    let (_app, state, row) = connect_with_grant(&mocks).await;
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
        retry_backoff: vec![std::time::Duration::from_secs(3600)],
        ..McpTiming::default()
    });
    let (_, row) = remote_row(&pool, &url).await;
    assert!(supervisor
        .register_remote(spec(&row.id, &url))
        .await
        .is_err());
    assert!(supervisor.is_retrying(&row.id));
    supervisor.deregister(&row.id).await;
    for _ in 0..50 {
        if !supervisor.is_retrying(&row.id) {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    panic!("retry loop still running after deregister");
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
    let (app, state) = app_with_announcing_mcp().await;
    let cookie = common::make_test_cookie(&app, "owner").await.unwrap();
    let (agent, mut row) = remote_row(&state.pool, &mocks.mcp_url).await;
    row.config["oauth_guide"] = json!({
        "client_url":"https://example.com/clients", "steps":["Create a web client"],
        "recommended_scopes":["labels.readonly"]
    });
    db::update_integration(
        &state.pool,
        &row.id,
        None,
        Some(&row.config.to_string()),
        None,
    )
    .await
    .unwrap();
    assert!(matches!(
        state
            .mcp
            .register_remote_for_tool(spec(&row.id, &mocks.mcp_url))
            .await,
        Err(McpError::NeedsAuthorization(_))
    ));
    let response = authorize_request(&app, &cookie, &row.id, Some(&agent.id)).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["cache-control"], "no-store");
    assert!(!response.headers().contains_key("set-cookie"));
    let setup = &common::body_json(response).await["setup"];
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
    let post = |input: &Value| {
        app.clone()
            .oneshot(common::json_req(Method::POST, &url, &cookie, input))
    };
    let mut input = public_client_input(setup, "labels.readonly");
    for (field, value) in [
        ("scopes", json!(["labels.readonly send"])),
        ("scopes", json!(["other"])),
        ("token_endpoint", json!("https://other.example/token")),
        ("redirect_uri", json!("https://other.example/callback")),
        ("unexpected_field", json!(true)),
    ] {
        let mut invalid = input.clone();
        invalid[field] = value;
        let response = post(&invalid).await.unwrap();
        assert!(!response.status().is_success(), "{field}");
        assert!(!common::body_json(response)
            .await
            .to_string()
            .contains("unexpected_field"));
    }
    assert!(db::get_mcp_oauth_record(&state.pool, &row.id)
        .await
        .unwrap()
        .is_none());
    let (auth, _) = read_authorization(post(&input).await.unwrap()).await;
    assert_eq!(param(&auth, "scope"), "labels.readonly");
    assert_eq!(param(&auth, "redirect_uri"), setup["redirect_uri"]);
    let retry =
        common::body_json(authorize_request(&app, &cookie, &row.id, Some(&agent.id)).await).await;
    assert_eq!(retry["setup"]["client_saved"], true);
    assert!(!retry.to_string().contains("client-1"));
    input.as_object_mut().unwrap().remove("client_id");
    let (auth, nonce) = read_authorization(post(&input).await.unwrap()).await;
    *mocks.provider.challenge.lock().unwrap() = Some(param(&auth, "code_challenge"));
    let (status, page) = callback(
        &app,
        &format!("{cookie}; {nonce}"),
        &format!("code=good-code&state={}", param(&auth, "state")),
    )
    .await;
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
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    assert!(common::body_json(response).await.get("setup").is_none());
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
    let (app, state) = app_with_announcing_mcp().await;
    let cookie = common::make_test_cookie(&app, "owner").await.unwrap();
    let (_, row) = remote_row(&state.pool, &mocks.mcp_url).await;
    let body = common::body_json(authorize_request(&app, &cookie, &row.id, None).await).await;
    let setup = &body["setup"];
    assert_eq!(setup["secret_required"], true);
    assert_eq!(setup["secret_supported"], true);
    assert!(body.get("authorization_url").is_none());
    let request = common::json_req(
        Method::POST,
        &format!("/api/v1/integrations/{}/mcp/authorize", row.id),
        &cookie,
        &public_client_input(
            setup,
            "https://www.googleapis.com/auth/gmail.labels.readonly",
        ),
    );
    let response = app.oneshot(request).await.unwrap();
    assert!(!response.status().is_success());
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
        assert!(refused_authorization(&mocks).await.contains("scope list"));
    }
}

#[tokio::test]
async fn desktop_launch_binds_the_provider_callback_to_the_external_browser() {
    let mocks = mocks(None).await;
    let (app, state) = app_with_announcing_mcp().await;
    let owner = common::make_test_cookie(&app, "owner").await.unwrap();
    let (agent, row) = remote_row(&state.pool, &mocks.mcp_url).await;
    assert!(matches!(
        state
            .mcp
            .register_remote_for_tool(spec(&row.id, &mocks.mcp_url))
            .await,
        Err(McpError::NeedsAuthorization(_))
    ));
    let path = format!(
        "/api/v1/integrations/{}/mcp/authorize?desktop=true&agent_id={}",
        row.id, agent.id
    );
    let start = app
        .clone()
        .oneshot(common::req(Method::POST, &path, &owner))
        .await
        .unwrap();
    assert_eq!(start.status(), StatusCode::OK);
    assert!(!start.headers().contains_key("set-cookie"));
    assert_eq!(start.headers()["cache-control"], "no-store");
    let start = common::body_json(start).await;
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
    let landing = app
        .clone()
        .oneshot(common::get_req(launch, ""))
        .await
        .unwrap();
    assert_eq!(landing.status(), StatusCode::OK);
    assert_eq!(landing.headers()["referrer-policy"], "no-referrer");
    assert_eq!(landing.headers()["cache-control"], "no-store");
    assert!(!landing.headers().contains_key("set-cookie"));
    let redeem = |cookie: &str| {
        app.clone().oneshot(common::json_req(
            Method::POST,
            launch,
            cookie,
            &json!({"ticket": ticket}),
        ))
    };
    let mut foreign = common::json_req(Method::POST, launch, "", &json!({"ticket": ticket}));
    foreign
        .headers_mut()
        .insert("origin", "https://foreign.example".parse().unwrap());
    assert_eq!(
        app.clone().oneshot(foreign).await.unwrap().status(),
        StatusCode::FORBIDDEN
    );
    let response = redeem("").await.unwrap();
    assert_eq!(response.headers().get_all("set-cookie").iter().count(), 1);
    let (auth, nonce) = read_authorization(response).await;
    assert!(nonce.starts_with(&format!("saturn_mcp_oauth_{}=", row.id)));
    assert_eq!(
        app.clone()
            .oneshot(common::req(Method::POST, &path, &nonce))
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(redeem("").await.unwrap().status(), StatusCode::GONE);
    assert!(auth
        .as_str()
        .starts_with(&format!("{}/authorize?", mocks._auth.uri())));
    *mocks.provider.challenge.lock().unwrap() = Some(param(&auth, "code_challenge"));
    let query = format!("code=good-code&state={}", param(&auth, "state"));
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
