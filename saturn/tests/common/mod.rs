// Many of the helpers below are used by some test binaries but not others.
// Cargo treats each integration test as its own crate, so the unused-in-this-binary
// helpers trip dead_code warnings even though every helper is used somewhere.
// Suppress at module level — these helpers are intentionally shared.
#![allow(dead_code)]

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use axum::Router;
use axum_extra::extract::cookie::Key;
use http_body_util::BodyExt;
use saturn::api::{router, AppState};
use saturn::config::Config;
use saturn::credentials::CredentialKey;
use saturn::db::{self, Callback, MessageType};
use saturn::events::SystemEvent;
use saturn::mcp::McpSupervisor;
use sha2::{Digest, Sha512};
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use sqlx::SqlitePool;
use std::sync::Arc;
use tokio::sync::broadcast;
use tower::ServiceExt;

/// `kill -0 <pid>` exits 0 while the process exists (signalable), nonzero once
/// it's gone. Portable liveness probe without a `libc` dev-dependency.
pub fn pid_alive(pid: i32) -> bool {
    std::process::Command::new("kill")
        .args(["-0", &pid.to_string()])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// Standard create-payload for an `http` integration used by the integrations
/// REST suites.
pub fn http_create_body(name: &str, url: &str) -> serde_json::Value {
    serde_json::json!({
        "kind": "http",
        "name": name,
        "url": url,
        "method": "POST",
        "headers": {},
        "body_schema": { "type": "object" },
        "auth_kind": "none",
        "tool_name": "post_thing",
        "tool_description": "Post a thing"
    })
}

/// Fake session secret used by test helpers. 64 chars; content is irrelevant
/// since tests build their own keyed AppState anyway.
const TEST_SESSION_SECRET: &str =
    "test_secret_test_secret_test_secret_test_secret_test_secret_0000";

/// Fake credential-encryption secret used by test helpers. 64 chars; content
/// is irrelevant since tests build their own keyed AppState.
pub const TEST_CREDENTIAL_KEY: &str =
    "test_cred_key_test_cred_key_test_cred_key_test_cred_key_00000000";

fn test_session_key() -> Key {
    Key::from(&Sha512::digest(TEST_SESSION_SECRET.as_bytes()))
}

pub fn test_credential_key() -> Arc<CredentialKey> {
    Arc::new(CredentialKey::from_secret(TEST_CREDENTIAL_KEY))
}

/// Empty `InterruptMap` for tests that exercise `scheduler::tick` or any
/// other path that takes an interrupt map but doesn't need it populated.
pub fn empty_interrupt_map() -> saturn::InterruptMap {
    Arc::new(std::sync::Mutex::new(std::collections::HashMap::new()))
}

fn test_config() -> Config {
    let mut cfg = Config::default();
    cfg.session.secret = Some(TEST_SESSION_SECRET.to_string());
    cfg.credentials.key = Some(TEST_CREDENTIAL_KEY.to_string());
    cfg
}

/// Create an in-memory SQLite pool and run migrations.
pub async fn test_pool() -> SqlitePool {
    let options = SqliteConnectOptions::new()
        .filename(":memory:")
        .create_if_missing(true)
        .foreign_keys(true);

    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(options)
        .await
        .expect("failed to create in-memory pool");

    db::run_migrations(&pool)
        .await
        .expect("failed to run migrations");

    // Seed the sentinel `system` user so BYOK DB ops work in tests that
    // touch only the pool. Idempotent; matches production startup order.
    db::ensure_system_user(&pool)
        .await
        .expect("failed to ensure_system_user");

    pool
}

/// Internal: build the AppState-backed router and return everything callers
/// might want. The five public `test_app*` fns are thin projections over this.
///
/// If `config` is `None`, a default test config is used. Otherwise the supplied
/// config is taken as-is, but missing session/credential secrets are filled in
/// with test defaults so the API stays functional.
async fn build_app(
    config: Option<Config>,
) -> (
    Router,
    SqlitePool,
    broadcast::Sender<SystemEvent>,
    saturn::watcher::WatcherRuntime,
) {
    let mut cfg = config.unwrap_or_else(test_config);
    if cfg.session.secret.is_none() {
        cfg.session.secret = Some(TEST_SESSION_SECRET.to_string());
    }
    if cfg.credentials.key.is_none() {
        cfg.credentials.key = Some(TEST_CREDENTIAL_KEY.to_string());
    }
    let pool = test_pool().await;
    let (events_tx, _) = broadcast::channel::<SystemEvent>(1024);
    let cfg = Arc::new(cfg);
    let tiers = saturn::db::get_tier_settings(&pool, &cfg)
        .await
        .expect("get_tier_settings must succeed on a fresh test DB");
    let watcher = saturn::watcher::WatcherRuntime::new();
    let state = AppState {
        pool: pool.clone(),
        config: cfg,
        events: events_tx.clone(),
        interrupt_map: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
        session_key: test_session_key(),
        credential_key: test_credential_key(),
        mcp: McpSupervisor::new(pool.clone(), Default::default()),
        watcher: watcher.clone(),
        dispatcher_control: Arc::new(std::sync::Mutex::new(Default::default())),
        provider_keys: Arc::new(std::sync::RwLock::new(
            saturn::provider_keys::ProviderKeys::empty(),
        )),
        tiers: Arc::new(std::sync::RwLock::new(tiers)),
        models_overrides: Arc::new(std::sync::RwLock::new(
            saturn::config::ModelOverridesMap::new(),
        )),
    };
    (router(state), pool, events_tx, watcher)
}

/// Build the API router backed by an isolated in-memory DB.
pub async fn test_app() -> (Router, SqlitePool) {
    let (router, pool, _, _) = build_app(None).await;
    (router, pool)
}

/// Build the API router + broadcast sender for SSE testing.
pub async fn test_app_with_events() -> (Router, SqlitePool, broadcast::Sender<SystemEvent>) {
    let (router, pool, events, _) = build_app(None).await;
    (router, pool, events)
}

/// Build the API router + the `WatcherRuntime` instance its `AppState` holds, so
/// a test can `tick` that runtime (spawning a real poll) and then assert the
/// REST delete path cancels it. The router and the returned runtime share the
/// same Arc-backed maps.
pub async fn test_app_with_watcher() -> (Router, SqlitePool, saturn::watcher::WatcherRuntime) {
    let (router, pool, _, watcher) = build_app(None).await;
    (router, pool, watcher)
}

/// Build the API router with a custom config.
pub async fn test_app_with_config(config: Config) -> (Router, SqlitePool) {
    let (router, pool, _, _) = build_app(Some(config)).await;
    (router, pool)
}

/// Build the API router with a custom config AND return the events broadcaster
/// so tests can subscribe and assert on emitted SSE events.
pub async fn test_app_with_config_and_events(
    config: Config,
) -> (Router, SqlitePool, broadcast::Sender<SystemEvent>) {
    let (router, pool, events, _) = build_app(Some(config)).await;
    (router, pool, events)
}

/// Read a response body into a `serde_json::Value`.
pub async fn body_json(response: axum::response::Response) -> serde_json::Value {
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("failed to read body")
        .to_bytes();
    serde_json::from_slice(&bytes).expect("body is not valid JSON")
}

/// Build a `GET` request carrying a session cookie. Shared by the HTTP test
/// binaries (each integration test is its own crate, so this lives here rather
/// than being copy-pasted per file).
pub fn get_req(uri: &str, cookie: &str) -> Request<Body> {
    Request::builder()
        .method("GET")
        .uri(uri)
        .header("Cookie", cookie)
        .body(Body::empty())
        .unwrap()
}

/// Insert an agent directly via the DB layer.
pub async fn create_test_agent(pool: &SqlitePool, title: &str, role: Option<&str>) -> db::Agent {
    db::create_agent(pool, title, role, None, None, None, None, None, false)
        .await
        .expect("failed to create test agent")
}

/// Insert a message directly via the DB layer.
pub async fn create_test_message(pool: &SqlitePool, to: &str, payload: &str) -> db::Message {
    db::create_message(
        pool,
        &db::MessageSender::System,
        to,
        MessageType::Standard,
        None,
        payload,
        None,
        None,
    )
    .await
    .expect("failed to create test message")
}

/// Insert a basic agent-to-agent (or agent-to-user) callback with no question,
/// options, purpose, target user, or purpose_ref. The vast majority of tests
/// don't care about those fields and used to spell `None, None, None, None, None`
/// inline — this helper folds that boilerplate.
///
/// For tests that DO need any of the optional fields, call `db::create_callback`
/// directly.
pub async fn create_test_callback(
    pool: &SqlitePool,
    from_agent: &str,
    to_agent: Option<&str>,
    expected_wait_secs: u64,
) -> Callback {
    db::create_callback(
        pool,
        &saturn::db::MessageSender::Agent(from_agent.to_string()),
        to_agent,
        expected_wait_secs,
        None,
        None,
        None,
        None,
        None,
        None,
    )
    .await
    .expect("failed to create test callback")
}

/// Build the API router, log in a default test user via `POST /api/v1/login`,
/// and return the app, pool, and a ready-to-use `Cookie` header value.
///
/// Most authed tests should use this helper and thread the returned cookie
/// into every request via `.header("Cookie", &cookie)`.
pub async fn test_app_authed() -> (Router, SqlitePool, String) {
    let (app, pool) = test_app().await;
    make_test_cookie(&app, "test_user")
        .await
        .map(|c| (app, pool, c))
        .unwrap()
}

/// Mint a `Cookie:` header value carrying a signed `saturn_session` cookie
/// for an arbitrary user id, WITHOUT hitting `POST /login`. Exercises the
/// `require_auth` auto-create branch: the cookie verifies (HMAC matches the
/// test session secret) but no `users` row exists for `id` until the
/// middleware provisions one.
///
/// Returns the `saturn_session=<signed-value>` substring suitable for
/// `.header("Cookie", value)`.
pub fn mint_signed_session_cookie(id: &str) -> String {
    use cookie::{Cookie, CookieJar};
    let key = test_session_key();
    let mut jar = CookieJar::new();
    jar.signed_mut(&key)
        .add(Cookie::new("saturn_session", id.to_string()));
    let signed = jar
        .get("saturn_session")
        .expect("expected signed cookie in jar");
    format!("saturn_session={}", signed.value())
}

/// Log in a user against an existing router and return the `Cookie` header
/// value. Useful for tests that need multiple logged-in users against the
/// same app, or that build the app via `test_app_with_events`.
pub async fn make_test_cookie(app: &Router, display_name: &str) -> Result<String, String> {
    let body = format!(r#"{{"display_name":"{}"}}"#, display_name);
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/v1/login")
                .header("content-type", "application/json")
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .map_err(|e| format!("login oneshot failed: {e}"))?;
    if resp.status() != StatusCode::OK {
        return Err(format!("login returned {}", resp.status()));
    }
    let set_cookie = resp
        .headers()
        .get("set-cookie")
        .ok_or("no set-cookie header")?
        .to_str()
        .map_err(|e| format!("set-cookie not utf8: {e}"))?;
    // Take everything up to the first `;` — that's `saturn_session=<value>`.
    Ok(set_cookie.split(';').next().unwrap().to_string())
}
