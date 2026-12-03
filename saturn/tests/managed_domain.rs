#![cfg(target_os = "linux")]
#[path = "common/mod.rs"]
mod common;
#[cfg(not(feature = "hosted"))]
#[path = "common/tailnet_ingress.rs"]
mod tailnet_ingress;

use saturn::config::Config;
use saturn::db;
use saturn::tools::{execute_tool, ToolContext, ToolResult};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;
use tokio::sync::broadcast;

async fn tool(
    config: &Config,
    pool: &sqlx::SqlitePool,
    agent_id: &str,
    name: &str,
    args: Value,
) -> ToolResult {
    tool_with_registry(config, pool, agent_id, name, args, Default::default()).await
}
async fn tool_with_registry(
    config: &Config,
    pool: &sqlx::SqlitePool,
    agent_id: &str,
    name: &str,
    args: Value,
    demos: saturn::api::demos::DemoRegistry,
) -> ToolResult {
    let ctx = ToolContext {
        pool,
        agent_id,
        config: &config.tools,
        workspace: &config.workspace,
        limits: &config.limits,
        skills: &config.skills,
        mcp_config: &config.mcp,
        api: &config.api,
        events: &broadcast::channel(64).0,
        sandbox: &Default::default(),
        protected_paths: &Default::default(),
        uploads_dir: "/data/uploads",
        injected_integrations: &[],
        resolved_tiers: &config.resolve_tiers().unwrap(),
        workspace_dir: Some(Path::new("/data/workspace")),
        shared_dir: Some(Path::new("/data/workspace/shared")),
        github: None,
        github_config: &config.github,
        credential_key: &common::test_credential_key(),
        mcp: &saturn::mcp::McpSupervisor::new(pool.clone(), Default::default()),
        demos,
        mcp_namespace_map: &HashMap::new(),
        ephemeral_parent_id: None,
        is_skill_scout: false,
        interrupt_map: &common::empty_interrupt_map(),
        sync_parked: &saturn::skills::sync_wait::new_parked(),
        watcher_runtime: &saturn::watcher::WatcherRuntime::new(),
    };
    execute_tool(&ctx, name, &args).await
}
fn value(result: ToolResult) -> Value {
    match result {
        ToolResult::Success(value) => value,
        ToolResult::Error(error) => panic!("tool unexpectedly failed: {error}"),
        ToolResult::SuccessWithBinary(..) => panic!("unexpected binary output"),
    }
}

const MANAGED_WATCHER_POLL: &str = "test ! -e /data/state && printf 'watcher:%s' \"$(id -u)\"";

// Direct DB fixtures do not run the API/tool credential-ready schedule seeding.
async fn install_watcher_fixture(
    pool: &sqlx::SqlitePool,
    agent_id: &str,
    poll_command: &str,
) -> db::Integration {
    let watcher = saturn::api::integrations::WatcherConfig {
        poll_command: poll_command.into(),
        interval_seconds: 30,
        on_fire_message: "{stdout}".into(),
        timeout_seconds: 5,
        description: None,
        persistent: true,
        priority: false,
        enabled: true,
        last_polled_at: None,
        consecutive_errors: 0,
        last_errors: vec![],
        last_errors_version: 1,
        credential_refs: vec![],
        last_poll_outcome: None,
        last_poll_output: None,
        last_poll_duration_ms: None,
        http_poll: None,
    };
    let integration = db::create_integration(
        pool,
        "watcher",
        "watcher",
        "managed-watcher",
        &serde_json::to_string(&watcher).unwrap(),
        true,
        "self_only",
        "agent",
        agent_id,
    )
    .await
    .unwrap();
    db::create_agent_integration(pool, agent_id, &integration.id)
        .await
        .unwrap();
    integration
}

async fn watcher_tick(
    runtime: &saturn::watcher::WatcherRuntime,
    pool: &sqlx::SqlitePool,
    config: &std::sync::Arc<Config>,
) -> usize {
    runtime
        .tick(
            pool,
            &broadcast::channel(64).0,
            config,
            &std::sync::Arc::new(Default::default()),
            &common::test_credential_key(),
            &common::empty_interrupt_map(),
        )
        .await
        .unwrap()
}

// Reproduce the failed fixture's pre-seeding path without launching any shell.
// This also runs in the capable gate, so its actual schedule/outcome is recorded.
async fn assert_unarmed_watcher(
    runtime: &saturn::watcher::WatcherRuntime,
    pool: &sqlx::SqlitePool,
    config: &std::sync::Arc<Config>,
    integration_id: &str,
) {
    let stored = db::get_integration(pool, integration_id)
        .await
        .unwrap()
        .unwrap();
    assert!(stored.next_fire_at.is_none());
    assert!(db::list_due_watchers(pool, chrono::Utc::now().timestamp())
        .await
        .unwrap()
        .is_empty());
    assert_eq!(watcher_tick(runtime, pool, config).await, 0);
    let stored = db::get_integration(pool, integration_id)
        .await
        .unwrap()
        .unwrap();
    let watcher: saturn::api::integrations::WatcherConfig =
        serde_json::from_value(stored.config).unwrap();
    assert!(watcher.last_poll_outcome.is_none());
    assert!(watcher.last_polled_at.is_none());
    assert!(watcher.last_errors.is_empty());
    eprintln!("WATCHER_UNARMED_DB_CONTROL=PASS next_fire=null due=0 spawned=0 outcome=none");
}

// Fixed metadata only: never print credentials, reflected poll output or errors.
async fn watcher_diag(pool: &sqlx::SqlitePool, integration_id: &str) -> String {
    let stored = db::get_integration(pool, integration_id)
        .await
        .unwrap()
        .unwrap();
    let cfg: saturn::api::integrations::WatcherConfig =
        serde_json::from_value(stored.config).unwrap();
    let outcome = match cfg.last_poll_outcome.as_deref() {
        None => "none",
        Some("fired") => "fired",
        Some("no_fire") => "no_fire",
        Some("error") => "error",
        Some("timeout") => "timeout",
        Some("config_error") => "config_error",
        Some("credential_error") => "credential_error",
        Some("skipped_no_target") => "skipped_no_target",
        _ => "unknown",
    };
    format!(
        "scheduled={} polled={} outcome={} errors={} duration_ms={:?} output_bytes={}",
        stored.next_fire_at.is_some(),
        cfg.last_polled_at.is_some(),
        outcome,
        cfg.last_errors.len(),
        cfg.last_poll_duration_ms,
        cfg.last_poll_output.as_deref().map_or(0, str::len),
    )
}

async fn wait_for_watcher_fire(
    runtime: &saturn::watcher::WatcherRuntime,
    pool: &sqlx::SqlitePool,
    config: &std::sync::Arc<Config>,
    agent_id: &str,
    integration_id: &str,
    marker: &str,
) {
    let started = std::time::Instant::now();
    let mut spawned = 0;
    loop {
        spawned += watcher_tick(runtime, pool, config).await;
        let inbox = db::get_agent_inbox(pool, agent_id, true).await.unwrap();
        let stored = db::get_integration(pool, integration_id)
            .await
            .unwrap()
            .unwrap();
        let cfg: saturn::api::integrations::WatcherConfig =
            serde_json::from_value(stored.config).unwrap();
        if inbox.iter().any(|message| message.payload.contains(marker))
            && cfg.last_poll_outcome.as_deref() == Some("fired")
        {
            assert_eq!(spawned, 1);
            assert!(cfg.last_errors.is_empty());
            assert!(stored.last_fire_at.is_some());
            eprintln!(
                "WATCHER_SEEDED_FIRE=PASS spawned=1 {}",
                watcher_diag(pool, integration_id).await
            );
            break;
        }
        if started.elapsed() >= Duration::from_secs(10) {
            panic!(
                "watcher did not fire; spawned={spawned} {}",
                watcher_diag(pool, integration_id).await
            );
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test]
async fn db_watcher_fixture_requires_schedule_seed_before_any_poll() {
    let pool = common::test_pool().await;
    let agent = common::create_test_agent(&pool, "watcher-schedule-control", None).await;
    let config = std::sync::Arc::new(common::test_config());
    let runtime = saturn::watcher::WatcherRuntime::new();
    let integration = install_watcher_fixture(&pool, &agent.id, "printf 'schedule-seeded'").await;
    assert_unarmed_watcher(&runtime, &pool, &config, &integration.id).await;
    assert!(
        saturn::watcher::seed_if_credentials_ready(&pool, &integration.id)
            .await
            .unwrap()
    );
    assert!(
        !saturn::watcher::seed_if_credentials_ready(&pool, &integration.id)
            .await
            .unwrap()
    );
    wait_for_watcher_fire(
        &runtime,
        &pool,
        &config,
        &agent.id,
        &integration.id,
        "schedule-seeded",
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "mandatory disposable Docker kernel gate explicitly runs this test"]
async fn real_managed_tools_use_worker_not_core() {
    assert_eq!(
        unsafe { libc::geteuid() },
        0,
        "run only in disposable core fixture"
    );
    let manifest =
        std::env::var("SATURN_DOMAIN_TEST_MANIFEST").expect("real manifest required; never skip");
    let mut config = common::test_config();
    config.selfhost.managed_vm = true;
    config.selfhost.operator_token = Some("disposable-operator-capability-0000000000000000".into());
    config.tools.bash.user = Some("agent".into());
    config.tools.bash.namespace_pid_file = Some(manifest.clone());
    config.tools.bash.namespace_root = Some("/data/agentroot/merged".into());
    config.tools.bash.working_dir = Some("/data/workspace".into());
    config.tools.bash.rtk.enabled = false;
    config.workspace.enabled = false;
    saturn::tools::agent_ns::initialize_runtime(&config)
        .await
        .expect("mandatory isolation validation");
    let (app, state) = common::test_app_with_config_and_state(config.clone()).await;
    let pool = state.pool.clone();
    let agent = common::create_test_agent(&pool, "managed-domain-test", None).await;
    let before = std::fs::read("/app/Caddyfile").unwrap();
    let core_root = std::fs::canonicalize("/").unwrap();
    let run = value(tool(&config, &pool, &agent.id, "bash", json!({
        "command":"test \"$(id -u)\" = 0 && test ! -e /app/Caddyfile && test ! -e /data/state && test ! -e /run/saturn-agent-ns.pid && echo isolated", "bypass_rtk":true
    })).await);
    assert_eq!(run["exit_code"], 0, "{run}");
    assert!(run["stdout"].as_str().unwrap().contains("isolated"));
    let ipc = value(
        tool(
            &config,
            &pool,
            &agent.id,
            "bash",
            json!({"command":"readlink /proc/self/ns/ipc", "bypass_rtk":true}),
        )
        .await,
    );
    let worker_ipc = ipc["stdout"].as_str().unwrap().trim();
    let core_ipc = std::fs::read_link("/proc/self/ns/ipc").unwrap();
    assert!(worker_ipc.starts_with("ipc:["), "{ipc}");
    assert_ne!(
        worker_ipc,
        core_ipc.to_str().unwrap(),
        "bash shares core IPC"
    );
    let written = value(
        tool(
            &config,
            &pool,
            &agent.id,
            "write_file",
            json!({"path":"/app/Caddyfile","content":"worker-only"}),
        )
        .await,
    );
    let read = value(
        tool(
            &config,
            &pool,
            &agent.id,
            "read_file",
            json!({"path":"/app/Caddyfile"}),
        )
        .await,
    );
    assert_eq!(read["file_hash"], written["new_hash"]);
    value(tool(&config,&pool,&agent.id,"edit_file",json!({"path":"/app/Caddyfile","old_string":"worker-only","new_string":"worker-edited","expected_hash":written["new_hash"]})).await);
    assert_eq!(
        std::fs::read("/app/Caddyfile").unwrap(),
        before,
        "file tools changed trusted proxy bytes"
    );
    assert_eq!(std::fs::canonicalize("/").unwrap(), core_root);
    assert!(matches!(
        tool(
            &config,
            &pool,
            &agent.id,
            "read_file",
            json!({"path":"/proc/1/root/app/Caddyfile"})
        )
        .await,
        ToolResult::Error(_)
    ));
    value(tool(&config,&pool,&agent.id,"bash",json!({"command":"ln -s /data/state /data/workspace/core-state-link", "bypass_rtk":true})).await);
    assert!(matches!(
        tool(
            &config,
            &pool,
            &agent.id,
            "read_file",
            json!({"path":"/data/workspace/core-state-link/saturn.db"})
        )
        .await,
        ToolResult::Error(_)
    ));
    let mut tasks = Vec::new();
    for index in 0..16 {
        let config = config.clone();
        let pool = pool.clone();
        let id = agent.id.clone();
        tasks.push(tokio::spawn(async move { value(tool(&config,&pool,&id,"write_file",json!({"path":format!("/data/workspace/concurrent-{index}"),"content":"concurrent"})).await) }));
    }
    for task in tasks {
        task.await.unwrap();
    }
    assert_eq!(std::fs::read("/app/Caddyfile").unwrap(), before);
    let script = r#"import sys,json,os
for line in sys.stdin:
 r=json.loads(line); method=r.get('method'); ident=r.get('id')
 if ident is None: continue
 if method=='initialize': out={'protocolVersion':r['params']['protocolVersion'],'capabilities':{'tools':{}},'serverInfo':{'name':'domain-probe','version':'1'}}
 elif method=='tools/list': out={'tools':[{'name':'probe','inputSchema':{'type':'object'}}]}
 elif method=='tools/call': out={'content':[{'type':'text','text':str(os.getuid())+':'+str(os.path.exists('/app/Caddyfile'))+':'+str(os.path.exists('/data/state'))+':'+os.getenv('MCP_TEST_SECRET','missing')+':'+str(os.getenv('SATURN_SELFHOST__OPERATOR_TOKEN'))}], 'isError':False}
 else: out={}
 print(json.dumps({'jsonrpc':'2.0','id':ident,'result':out}),flush=True)
"#;
    value(
        tool(
            &config,
            &pool,
            &agent.id,
            "write_file",
            json!({"path":"/data/workspace/mcp-probe.py","content":script}),
        )
        .await,
    );
    let mcp = saturn::mcp::McpSupervisor::new(pool.clone(), Default::default());
    mcp.register(saturn::mcp::McpServerSpec {
        integration_id: "domain-test".into(),
        command: "/usr/bin/python3".into(),
        args: vec!["-u".into(), "/data/workspace/mcp-probe.py".into()],
        env: HashMap::from([("MCP_TEST_SECRET".into(), "integration-only".into())]),
    })
    .await
    .unwrap();
    let result = mcp.call_tool("domain-test", "probe", None).await.unwrap();
    let result = serde_json::to_string(&result).unwrap();
    assert!(
        result.contains("0:True:False:integration-only:None"),
        "{result}"
    );

    let integration = install_watcher_fixture(&pool, &agent.id, MANAGED_WATCHER_POLL).await;
    let runtime = saturn::watcher::WatcherRuntime::new();
    let config = std::sync::Arc::new(config);
    assert_unarmed_watcher(&runtime, &pool, &config, &integration.id).await;
    let ns = saturn::tools::agent_ns::require_from_bash_config(&config.tools.bash).unwrap();
    let preflight = saturn::tools::oneshot::run_oneshot(saturn::tools::oneshot::OneshotOpts {
        command: MANAGED_WATCHER_POLL,
        timeout: Duration::from_secs(5),
        working_dir: None,
        sandbox: &Default::default(),
        run_as_user: config.tools.bash.user.as_deref(),
        agent_ns: Some(&ns),
        user_path_additions: &config.tools.bash.user_path_additions,
        extra_env: &[],
        stdin: None,
    })
    .await
    .expect("actual managed watcher command preflight");
    assert_eq!(preflight.exit_code, 0);
    assert_eq!(preflight.stdout, b"watcher:0");
    eprintln!("MANAGED_WATCHER_NAMESPACE_PREFLIGHT=PASS uid=0 core_state=absent");
    assert!(
        saturn::watcher::seed_if_credentials_ready(&pool, &integration.id)
            .await
            .unwrap()
    );
    wait_for_watcher_fire(
        &runtime,
        &pool,
        &config,
        &agent.id,
        &integration.id,
        "watcher:0",
    )
    .await;
    // Exercise actual supervised publication and human broker against the real
    // worker netns, not the local-only browser transport fixture.
    let script = r#"import http.server,os
class App(http.server.BaseHTTPRequestHandler):
 def do_GET(self):
  assert 'Cookie' not in self.headers and 'Authorization' not in self.headers
  assert 'X-Forwarded-Host' not in self.headers
  assert 'X-Saturn-Tailnet-Proof' not in self.headers
  self.send_response(200); self.send_header('Content-Type','text/plain')
  self.send_header('Set-Cookie','untrusted=must-not-escape'); self.end_headers()
  self.wfile.write(b'hello managed app')
http.server.HTTPServer(('127.0.0.1',int(os.environ['PORT'])),App).serve_forever()
"#;
    value(
        tool(
            &config,
            &pool,
            &agent.id,
            "write_file",
            json!({"path":"/data/workspace/demo-probe.py","content":script}),
        )
        .await,
    );
    let publication = value(
        tool_with_registry(
            &config,
            &pool,
            &agent.id,
            "publish_app",
            json!({"command":"exec python3 /data/workspace/demo-probe.py"}),
            state.demos.clone(),
        )
        .await,
    );
    let viewer = publication["viewer_path"].as_str().unwrap();
    use axum::http::{Method, StatusCode};
    use tower::ServiceExt;
    let login = app
        .clone()
        .oneshot(common::json_req(
            Method::POST,
            "/api/v1/login",
            "",
            &json!({"display_name":"managed-test-human","existing":true}),
        ))
        .await
        .unwrap();
    assert_eq!(login.status(), StatusCode::OK);
    let cookie = |response: &axum::response::Response| {
        response
            .headers()
            .get("set-cookie")
            .unwrap()
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_owned()
    };
    let identity = cookie(&login);
    let listener = tokio::net::TcpListener::bind("0.0.0.0:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let core_api = app.clone();
    let serving = tokio::spawn(async move {
        axum::serve(listener, core_api).await.unwrap();
    });
    let route = std::net::UdpSocket::bind("0.0.0.0:0").unwrap();
    route.connect("192.0.2.1:80").unwrap();
    let core = route.local_addr().unwrap().ip();
    assert!(!core.is_loopback());
    let command = format!(
        r#"python3 - <<'PY'
import json,urllib.request,urllib.error
r=urllib.request.Request('http://{core}:{port}/api/v1/graph',headers={{
 'Host':'localhost','Origin':'http://localhost','Cookie':{identity:?},
 'Tailscale-User-Login':'forged@example.test','X-Forwarded-For':'100.64.0.9',
 'X-Saturn-Tailnet-Proof':'forged'}})
try:
 urllib.request.build_opener(urllib.request.ProxyHandler({{}})).open(r,timeout=5)
 raise AssertionError('worker obtained management authority')
except urllib.error.HTTPError as e:
 assert e.code==403 and json.load(e)['code']=='human_authority_required'
print('worker-core-http-denied')
PY"#
    );
    let denied = value(
        tool(
            &config,
            &pool,
            &agent.id,
            "bash",
            json!({"command":command,"bypass_rtk":true}),
        )
        .await,
    );
    serving.abort();
    #[cfg(not(feature = "hosted"))]
    tailnet_ingress::assert_worker_cannot_use_ingress(&config, &pool, &agent.id, core).await;
    assert_eq!(denied["exit_code"], 0, "{denied}");
    assert!(denied["stdout"]
        .as_str()
        .unwrap()
        .contains("worker-core-http-denied"));
    let denied = app
        .clone()
        .oneshot(common::get_req(viewer, &identity))
        .await
        .unwrap();
    assert_eq!(
        denied.status(),
        StatusCode::FORBIDDEN,
        "name login opened managed app"
    );
    let exchange = app
        .clone()
        .oneshot(common::json_req(
            Method::POST,
            "/api/v1/operator/session",
            &identity,
            &json!({"token":config.selfhost.operator_token}),
        ))
        .await
        .unwrap();
    assert_eq!(exchange.status(), StatusCode::NO_CONTENT);
    let human = format!("{identity}; {}", cookie(&exchange));
    let allowed = app
        .clone()
        .oneshot(common::get_req(viewer, &human))
        .await
        .unwrap();
    assert_eq!(allowed.status(), StatusCode::SEE_OTHER);
    let id = publication["id"].as_str().unwrap();
    let location = allowed.headers()["location"].to_str().unwrap();
    let app_host = format!("app-{id}.localhost");
    let enter = location
        .strip_prefix(&format!("http://{app_host}"))
        .expect(location);
    let app_get = |path: &str, cookie: &str| {
        axum::http::Request::get(path)
            .header("host", &app_host)
            .header("cookie", cookie)
            .body(axum::body::Body::empty())
            .unwrap()
    };
    let entered = app.clone().oneshot(app_get(enter, "")).await.unwrap();
    assert_eq!(entered.status(), StatusCode::OK);
    let capability = cookie(&entered);
    let page = app
        .clone()
        .oneshot(app_get("/", &capability))
        .await
        .unwrap();
    assert_eq!(page.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(page.into_body(), 1 << 20)
        .await
        .unwrap();
    assert_eq!(&bytes[..], b"hello managed app");
    let proxied = app.clone().oneshot(common::json_req(Method::POST,&format!("/api/v1/demos/{id}/http"),&human,
        &json!({"method":"GET","path":"/","headers":{"cookie":"fake-human-cookie","authorization":"secret","x-forwarded-host":"core","x-saturn-tailnet-proof":"must-not-reach-app"},"body_base64":""}))).await.unwrap();
    assert_eq!(proxied.status(), StatusCode::OK);
    assert!(!proxied.headers().contains_key("set-cookie"));
    let bytes = axum::body::to_bytes(proxied.into_body(), 1024)
        .await
        .unwrap();
    assert_eq!(&bytes[..], b"hello managed app");
    state.demos.stop_agent(&agent.id);
    let stopped = app
        .clone()
        .oneshot(common::get_req(viewer, &human))
        .await
        .unwrap();
    assert_ne!(
        stopped.status(),
        StatusCode::OK,
        "stopped app retained viewer authority"
    );
    let expected = saturn::tools::agent_ns::require_from_bash_config(&config.tools.bash).unwrap();
    let original = std::fs::read(&manifest).unwrap();
    let mut bad: Value = serde_json::from_slice(&original).unwrap();
    bad["start_time"] = json!(0);
    std::fs::write(&manifest, serde_json::to_vec(&bad).unwrap()).unwrap();
    assert!(saturn::tools::agent_ns::AgentNs::connect_tcp_bound(
        &config.tools.bash,
        12345,
        &expected
    )
    .await
    .is_err());
    assert!(matches!(
        tool(
            &config,
            &pool,
            &agent.id,
            "bash",
            json!({"command":"echo unsafe"})
        )
        .await,
        ToolResult::Error(_)
    ));
    assert!(matches!(
        tool(
            &config,
            &pool,
            &agent.id,
            "read_file",
            json!({"path":"/app/Caddyfile"})
        )
        .await,
        ToolResult::Error(_)
    ));
    std::fs::write(&manifest, original).unwrap();
    println!("SATURN_MANAGED_TOOLS_PROBE=PASS");
}
