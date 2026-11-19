// Unused per test binary (each test is its own crate); allow dead_code module-wide.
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
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use sqlx::SqlitePool;
use std::sync::Arc;
use tokio::sync::broadcast;
use tower::ServiceExt;

/// `kill -0 <pid>` probes liveness (0 = alive) without a `libc` dev-dependency.
pub fn pid_alive(pid: i32) -> bool {
    std::process::Command::new("kill")
        .args(["-0", &pid.to_string()])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// Standard `http`-integration create payload for REST test suites.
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

/// Fake session secret; tests build their own keyed AppState.
const TEST_SESSION_SECRET: &str =
    "test_secret_test_secret_test_secret_test_secret_test_secret_0000";

pub const TEST_OPERATOR_TOKEN: &str = "test_operator_token_00000000000000000000000000000000";
pub const TEST_ORIGIN: &str = "http://localhost";

/// Fake credential-encryption secret; tests build their own keyed AppState.
pub const TEST_CREDENTIAL_KEY: &str =
    "test_cred_key_test_cred_key_test_cred_key_test_cred_key_00000000";

pub fn test_session_key() -> Key {
    saturn::config::derive_session_key(TEST_SESSION_SECRET)
}

pub fn test_credential_key() -> Arc<CredentialKey> {
    Arc::new(CredentialKey::from_secret(TEST_CREDENTIAL_KEY))
}

/// Empty `InterruptMap` for tests that need one but don't need it populated.
pub fn empty_interrupt_map() -> saturn::InterruptMap {
    Arc::new(std::sync::Mutex::new(std::collections::HashMap::new()))
}

pub fn test_config() -> Config {
    let mut cfg = Config::default();
    cfg.session.secret = Some(TEST_SESSION_SECRET.to_string());
    cfg.credentials.key = Some(TEST_CREDENTIAL_KEY.to_string());
    cfg.selfhost.operator_token = Some(TEST_OPERATOR_TOKEN.to_string());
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

    // Seed the sentinel `system` user so BYOK ops work in pool-only tests.
    db::ensure_system_user(&pool)
        .await
        .expect("failed to ensure_system_user");

    pool
}

/// Builds the AppState-backed router; the `test_app*` fns wrap this. `None`
/// uses test defaults; a supplied config gets missing secrets backfilled.
async fn build_app(
    config: Option<Config>,
) -> (
    Router,
    SqlitePool,
    broadcast::Sender<SystemEvent>,
    saturn::watcher::WatcherRuntime,
    AppState,
) {
    build_app_on(config, None).await
}

/// [`build_app`] over a caller-supplied pool; one with a user store attached
/// gets the cross-runtime credential refresh, as in `main.rs`.
async fn build_app_on(
    config: Option<Config>,
    pool: Option<SqlitePool>,
) -> (
    Router,
    SqlitePool,
    broadcast::Sender<SystemEvent>,
    saturn::watcher::WatcherRuntime,
    AppState,
) {
    let mut cfg = config.unwrap_or_else(test_config);
    if cfg.session.secret.is_none() {
        cfg.session.secret = Some(TEST_SESSION_SECRET.to_string());
    }
    if cfg.credentials.key.is_none() {
        cfg.credentials.key = Some(TEST_CREDENTIAL_KEY.to_string());
    }
    if cfg.selfhost.operator_token.is_none() {
        cfg.selfhost.operator_token = Some(TEST_OPERATOR_TOKEN.to_string());
    }
    // Keep tests hermetic: a key POST for a discovery-capable provider spawns
    // a background model discovery — never let it reach the real API. Tests
    // that exercise discovery override this with a local mock URL.
    if cfg.discovery == saturn::config::DiscoveryConfig::default() {
        cfg.discovery.anthropic_models_url = "http://127.0.0.1:1/unroutable".to_string();
        cfg.discovery.gemini_models_url = "http://127.0.0.1:1/unroutable".to_string();
        cfg.discovery.openai_models_url = "http://127.0.0.1:1/unroutable".to_string();
        cfg.discovery.deepseek_models_url = "http://127.0.0.1:1/unroutable".to_string();
    }
    let pool = match pool {
        Some(pool) => pool,
        None => test_pool().await,
    };
    let (events_tx, _) = broadcast::channel::<SystemEvent>(1024);
    let cfg = Arc::new(cfg);
    let tiers = saturn::db::get_tier_settings(&pool, &cfg, &Vec::new(), &Default::default())
        .await
        .expect("get_tier_settings must succeed on a fresh test DB");
    let dispatcher_cap = saturn::db::get_dispatcher_cap(&pool, &cfg)
        .await
        .expect("get_dispatcher_cap must succeed on a fresh test DB");
    let test_merged_models = cfg.merged_models();
    let watcher = saturn::watcher::WatcherRuntime::new();
    let provider_keys = Arc::new(std::sync::RwLock::new(
        saturn::provider_keys::ProviderKeys::empty(),
    ));
    let models_overrides = Arc::new(std::sync::RwLock::new(
        saturn::config::build_models_overrides(&test_merged_models),
    ));
    let github_reconcile = saturn::github_reconcile::ReconcileCache::new();
    let github_pat_reconcile = saturn::github_reconcile::PatReconcileCache::new();
    let user_store = saturn::user_store_sync::UserStoreSync::for_pool(
        &pool,
        &test_credential_key(),
        &cfg,
        &provider_keys,
        &models_overrides,
        &github_reconcile,
        &github_pat_reconcile,
    )
    .await
    .expect("user store probe must succeed");
    let state = AppState {
        pool: pool.clone(),
        config: cfg,
        events: events_tx.clone(),
        interrupt_map: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
        session_key: test_session_key(),
        credential_key: test_credential_key(),
        mcp: McpSupervisor::new(pool.clone(), Default::default()),
        demos: Default::default(),
        watcher: watcher.clone(),
        dispatcher_control: Arc::new(std::sync::Mutex::new(Default::default())),
        dispatcher_cap: Arc::new(std::sync::atomic::AtomicUsize::new(dispatcher_cap)),
        provider_keys,
        tiers: Arc::new(std::sync::RwLock::new(tiers)),
        // Mirror main.rs: built-in overlays (e.g. kimi → Moonshot BYOK slot)
        // must be present or dispatchability checks route kimi to OpenAI.
        models_overrides,
        model_context: Arc::new(std::sync::RwLock::new(
            saturn::config::ModelContextOverrides::new(),
        )),
        model_context_write: Arc::new(tokio::sync::Mutex::new(())),
        discovered_models: Arc::new(std::sync::RwLock::new(Vec::new())),
        github_reconcile,
        github_pat_reconcile,
        user_store,
        codex_login: saturn::api::auth_codex::CodexLoginState::default(),
        // Hermetic: a limits reconcile must never reach the real Claude API.
    };
    let app = router(state.clone()).layer(axum::middleware::from_fn(synthetic_browser_metadata));
    (app, pool, events_tx, watcher, state)
}

async fn synthetic_browser_metadata(
    mut request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let headers = request.headers_mut();
    if !headers.contains_key("host")
        && !headers.contains_key("origin")
        && !headers.contains_key("sec-fetch-site")
    {
        headers.insert("host", "localhost".parse().unwrap());
        headers.insert("origin", TEST_ORIGIN.parse().unwrap());
    }
    next.run(request).await
}

/// Build the API router backed by an isolated in-memory DB.
pub async fn test_app() -> (Router, SqlitePool) {
    let (router, pool, _, _, _) = build_app(None).await;
    (router, pool)
}

/// Build the API router + broadcast sender for SSE testing.
pub async fn test_app_with_events() -> (Router, SqlitePool, broadcast::Sender<SystemEvent>) {
    let (router, pool, events, _, _) = build_app(None).await;
    (router, pool, events)
}

/// Build the API router + `WatcherRuntime`, so a test can `tick()` and
/// assert REST delete cancels it.
pub async fn test_app_with_watcher() -> (Router, SqlitePool, saturn::watcher::WatcherRuntime) {
    let (router, pool, _, watcher, _) = build_app(None).await;
    (router, pool, watcher)
}

/// Build the API router with a custom config.
pub async fn test_app_with_config(config: Config) -> (Router, SqlitePool) {
    let (router, pool, _, _, _) = build_app(Some(config)).await;
    (router, pool)
}

/// Build the API router with a custom config + events broadcaster for SSE.
pub async fn test_app_with_config_and_events(
    config: Config,
) -> (Router, SqlitePool, broadcast::Sender<SystemEvent>) {
    let (router, pool, events, _, _) = build_app(Some(config)).await;
    (router, pool, events)
}

/// Build the API router with a custom config, exposing the full `AppState`
/// (e.g. to seed or observe the discovered-models store).
pub async fn test_app_with_config_and_state(config: Config) -> (Router, AppState) {
    let (router, _, _, _, state) = build_app(Some(config)).await;
    (router, state)
}

/// One canvas runtime over the user store at `store`: its own canvas DB in
/// `dir`, the same boot sequence as `main.rs`. Runtimes built over one store
/// share login, credentials and the skills catalog.
pub async fn test_app_on_user_store(
    mut config: Config,
    dir: &std::path::Path,
    store: &std::path::Path,
    canvas_id: &str,
) -> (Router, AppState) {
    let database = saturn::config::DatabaseConfig {
        path: dir.join(format!("{canvas_id}.db")).display().to_string(),
        ..Default::default()
    };
    let pool = db::user_store::open(&database, store.to_str(), canvas_id)
        .await
        .expect("user store boot");
    db::ensure_system_user(&pool).await.unwrap();
    config.skills.canvas_id = canvas_id.to_string();
    config.paths.canvas_id = canvas_id.to_string();
    config.github.canvas_id = canvas_id.to_string();
    let (router, _, _, _, state) = build_app_on(Some(config), Some(pool)).await;
    (router, state)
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

/// Build a `GET` request carrying a session cookie; shared since each
/// integration test is its own crate.
pub fn get_req(uri: &str, cookie: &str) -> Request<Body> {
    req(Method::GET, uri, cookie)
}

/// Build a bodyless request of any method carrying a session cookie.
pub fn req(method: Method, uri: &str, cookie: &str) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(uri)
        .header("Cookie", cookie)
        .header("Host", "localhost")
        .header("Origin", TEST_ORIGIN)
        .body(Body::empty())
        .unwrap()
}

/// Build a JSON-body request of any method carrying a session cookie.
pub fn json_req(
    method: Method,
    uri: &str,
    cookie: &str,
    body: &serde_json::Value,
) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(uri)
        .header("Cookie", cookie)
        .header("Host", "localhost")
        .header("Origin", TEST_ORIGIN)
        .header("Content-Type", "application/json")
        .body(Body::from(body.to_string()))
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
        saturn::db::Urgency::Normal,
        None,
        payload,
        None,
        None,
    )
    .await
    .expect("failed to create test message")
}

/// Basic callback with no question/options/purpose (folds the 5-`None`
/// boilerplate); use `db::create_callback` for those.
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

/// Build the API router, log in a default test user; returns app, pool, cookie.
pub async fn test_app_authed() -> (Router, SqlitePool, String) {
    let (app, pool) = test_app().await;
    make_test_cookie(&app, "test_user")
        .await
        .map(|c| (app, pool, c))
        .unwrap()
}

/// Session cookie name on the wire (sync with `saturn::api::auth::COOKIE_NAME`).
#[cfg(feature = "hosted")]
pub const SESSION_COOKIE_NAME: &str = "__Host-saturn_session";

/// Mint a signed session cookie without `POST /login` — exercises
/// `require_auth`'s auto-create branch (HMAC verifies, no `users` row yet).
/// Value shape is `<identity>:<nonce>` (edge-style, fresh nonce per call).
#[cfg(feature = "hosted")]
pub fn mint_signed_session_cookie(id: &str) -> String {
    mint_signed_session_cookie_with_nonce(id, &format!("testnonce{}", rand_suffix()))
}

/// Same as `mint_signed_session_cookie` but with a caller-pinned nonce, for
/// revocation/expiry tests that need to target the sessions row.
#[cfg(feature = "hosted")]
pub fn mint_signed_session_cookie_with_nonce(id: &str, nonce: &str) -> String {
    mint_signed_session_cookie_raw_value(&format!("{id}:{nonce}"))
}

/// Sign an arbitrary raw cookie value (e.g. a nonce-less legacy shape).
#[cfg(feature = "hosted")]
pub fn mint_signed_session_cookie_raw_value(value: &str) -> String {
    use cookie::{Cookie, CookieJar};
    let key = test_session_key();
    let mut jar = CookieJar::new();
    jar.signed_mut(&key)
        .add(Cookie::new(SESSION_COOKIE_NAME, value.to_string()));
    let signed = jar
        .get(SESSION_COOKIE_NAME)
        .expect("expected signed cookie in jar");
    format!(
        "{SESSION_COOKIE_NAME}={}; {}",
        signed.value(),
        mint_operator_cookie()
    )
}

#[cfg(feature = "hosted")]
fn rand_suffix() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    format!("{:08x}", COUNTER.fetch_add(1, Ordering::Relaxed))
}

pub fn mint_operator_cookie() -> String {
    use cookie::{Cookie, CookieJar};
    use sha2::{Digest, Sha256};
    let mut jar = CookieJar::new();
    let value = serde_json::json!({
        "origin": TEST_ORIGIN,
        "expires": chrono::Utc::now().timestamp() + 3600,
        "token_hash": hex::encode(Sha256::digest(TEST_OPERATOR_TOKEN.as_bytes())),
    });
    jar.signed_mut(&test_session_key())
        .add(Cookie::new("saturn_operator", value.to_string()));
    format!(
        "saturn_operator={}",
        jar.get("saturn_operator").unwrap().value()
    )
}

/// Log in a user on an existing router; returns the `Cookie` header value
/// (multi-user tests / routers built via `test_app_with_events`).
pub async fn make_test_cookie(app: &Router, display_name: &str) -> Result<String, String> {
    // `existing: true` = "log in as, or create, this name" in both auth modes.
    let body = format!(r#"{{"display_name":"{}","existing":true}}"#, display_name);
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
    let identity = set_cookie.split(';').next().unwrap().to_string();
    let response = app
        .clone()
        .oneshot(json_req(
            Method::POST,
            "/api/v1/operator/session",
            &identity,
            &serde_json::json!({ "token": TEST_OPERATOR_TOKEN }),
        ))
        .await
        .map_err(|e| e.to_string())?;
    if response.status() != StatusCode::NO_CONTENT {
        return Err(format!("operator exchange returned {}", response.status()));
    }
    let operator = response
        .headers()
        .get("set-cookie")
        .unwrap()
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap();
    Ok(format!("{identity}; {operator}"))
}

/// Generous bound for `wait_until`/`wait_for`: only a failing test waits it out.
pub const WAIT_DEADLINE: std::time::Duration = std::time::Duration::from_secs(10);

/// Polls `probe` until it yields `Some`, panicking with `what` once `deadline`
/// of wall-clock time passes. The deadline is wall-clock so a paused tokio
/// clock cannot auto-advance past it while real IO is still in flight.
pub async fn wait_for<T, F, Fut>(what: &str, deadline: std::time::Duration, mut probe: F) -> T
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Option<T>>,
{
    let give_up = std::time::Instant::now() + deadline;
    loop {
        if let Some(value) = probe().await {
            return value;
        }
        assert!(
            std::time::Instant::now() < give_up,
            "condition not reached within {deadline:?}: {what}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
}

/// `wait_for` for a boolean condition.
pub async fn wait_until<F, Fut>(what: &str, deadline: std::time::Duration, mut cond: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    wait_for(what, deadline, || {
        let fut = cond();
        async move { fut.await.then_some(()) }
    })
    .await
}

/// Advances a paused tokio clock (`#[tokio::test(start_paused = true)]`) and
/// lets tasks woken by the jump run before returning.
pub async fn advance_clock(by: std::time::Duration) {
    tokio::time::advance(by).await;
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }
}

/// Connections currently checked out of `pool` — a progress signal that a
/// spawned task has reached the database (e.g. is queued behind a lock).
pub fn connections_in_use(pool: &SqlitePool) -> u32 {
    pool.size() - pool.num_idle() as u32
}

/// Runs one built-in tool through `execute_tool` as `agent_id`, with default
/// config and no workspace — for tool-path behaviour without an executor.
pub async fn exec_tool(
    pool: &SqlitePool,
    agent_id: &str,
    name: &str,
    args: serde_json::Value,
) -> saturn::tools::ToolResult {
    exec_tool_with(pool, agent_id, &test_config(), name, args).await
}

/// [`exec_tool`] under `config` (e.g. a canvas id and skills dir).
pub async fn exec_tool_with(
    pool: &SqlitePool,
    agent_id: &str,
    config: &Config,
    name: &str,
    args: serde_json::Value,
) -> saturn::tools::ToolResult {
    let (events, _) = broadcast::channel(32);
    exec_tool_with_events(pool, agent_id, config, name, args, &events).await
}

pub async fn exec_tool_with_events(
    pool: &SqlitePool,
    agent_id: &str,
    config: &Config,
    name: &str,
    args: serde_json::Value,
    events: &broadcast::Sender<SystemEvent>,
) -> saturn::tools::ToolResult {
    let tiers = config.resolve_tiers().unwrap();
    let uploads = tempfile::tempdir().unwrap();
    let sandbox = saturn::tools::sandbox::SandboxPolicy {
        enabled: false,
        allowed_roots: vec![],
    };
    let protected = saturn::tools::protected::ProtectedPaths::default();
    let credential_key = CredentialKey::from_secret(TEST_CREDENTIAL_KEY);
    let mcp = McpSupervisor::new(pool.clone(), saturn::mcp::McpSpawnConfig::default());
    let watchers = saturn::watcher::WatcherRuntime::new();
    let interrupts = empty_interrupt_map();
    let parked = saturn::skills::sync_wait::new_parked();
    let namespaces = std::collections::HashMap::new();
    let ctx = saturn::tools::ToolContext {
        pool,
        agent_id,
        config: &config.tools,
        workspace: &config.workspace,
        limits: &config.limits,
        skills: &config.skills,
        mcp_config: &config.mcp,
        api: &config.api,
        events,
        sandbox: &sandbox,
        protected_paths: &protected,
        uploads_dir: uploads.path().to_str().unwrap(),
        injected_integrations: &[],
        resolved_tiers: &tiers,
        workspace_dir: None,
        shared_dir: None,
        github: None,
        github_config: &config.github,
        credential_key: &credential_key,
        mcp: &mcp,
        demos: Default::default(),
        mcp_namespace_map: &namespaces,
        ephemeral_parent_id: None,
        is_skill_scout: false,
        interrupt_map: &interrupts,
        sync_parked: &parked,
        watcher_runtime: &watchers,
    };
    saturn::tools::execute_tool(&ctx, name, &args).await
}
