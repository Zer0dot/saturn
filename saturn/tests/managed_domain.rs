#![cfg(target_os = "linux")]
#[path = "common/mod.rs"]
mod common;
#[cfg(not(feature = "hosted"))]
#[path = "common/tailnet_ingress.rs"]
mod tailnet_ingress;

use axum::http::{Method, StatusCode};
use common::{get_req, json_req, Api, Reply, ToolResultExt, ToolRig};
use saturn::api::integrations::WatcherConfig;
use saturn::config::Config;
use saturn::db;
use saturn::events::EventBus;
use saturn::tools::{execute_tool, ToolContext, ToolResult};
use saturn::watcher::WatcherRuntime;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

/// The managed worker's `/data` layout, as the core runtime configures it.
fn managed<'a>(rig: &'a ToolRig, agent_id: &'a str) -> ToolContext<'a> {
    ToolContext {
        uploads_dir: "/data/uploads",
        workspace_dir: Some(Path::new("/data/workspace")),
        shared_dir: Some(Path::new("/data/workspace/shared")),
        ..rig.ctx(agent_id)
    }
}

/// Runs one tool in a fresh context over `config`; `tailnet_ingress` calls it.
async fn tool(
    config: &Config,
    pool: &sqlx::SqlitePool,
    agent_id: &str,
    name: &str,
    args: Value,
) -> ToolResult {
    let rig = ToolRig::with_config(pool, config.clone());
    execute_tool(&managed(&rig, agent_id), name, &args).await
}

#[cfg(not(feature = "hosted"))]
fn value(result: ToolResult) -> Value {
    result.ok()
}

/// The `name=value` pair of the response's `Set-Cookie`.
fn pair(reply: &Reply) -> String {
    let header = reply.header("set-cookie");
    header.split(';').next().unwrap().to_owned()
}

const MANAGED_WATCHER_POLL: &str = "test ! -e /data/state && printf 'watcher:%s' \"$(id -u)\"";

// Direct DB fixtures do not run the API/tool credential-ready schedule seeding.
async fn install_watcher_fixture(
    pool: &sqlx::SqlitePool,
    agent_id: &str,
    poll_command: &str,
) -> db::Integration {
    let watcher: WatcherConfig = serde_json::from_value(json!({
        "poll_command": poll_command,
        "interval_seconds": 30,
        "on_fire_message": "{stdout}",
        "timeout_seconds": 5,
        "persistent": true,
        "last_errors_version": 1,
    }))
    .unwrap();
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

async fn stored_watcher(pool: &sqlx::SqlitePool, id: &str) -> (db::Integration, WatcherConfig) {
    let stored = db::get_integration(pool, id).await.unwrap().unwrap();
    let watcher = serde_json::from_value(stored.config.clone()).unwrap();
    (stored, watcher)
}

async fn watcher_tick(
    runtime: &WatcherRuntime,
    pool: &sqlx::SqlitePool,
    config: &Arc<Config>,
) -> usize {
    runtime
        .tick(
            pool,
            &EventBus::channel(64).0,
            config,
            &Arc::new(Default::default()),
            &common::test_credential_key(),
            &common::empty_interrupt_map(),
        )
        .await
        .unwrap()
}

/// A DB-inserted watcher is not scheduled, due or polled before seeding.
async fn assert_unarmed_watcher(
    runtime: &WatcherRuntime,
    pool: &sqlx::SqlitePool,
    config: &Arc<Config>,
    integration_id: &str,
) {
    let (stored, _) = stored_watcher(pool, integration_id).await;
    assert!(stored.next_fire_at.is_none());
    assert!(db::list_due_watchers(pool, chrono::Utc::now().timestamp())
        .await
        .unwrap()
        .is_empty());
    assert_eq!(watcher_tick(runtime, pool, config).await, 0);
    let (_, watcher) = stored_watcher(pool, integration_id).await;
    assert!(watcher.last_poll_outcome.is_none());
    assert!(watcher.last_polled_at.is_none());
    assert!(watcher.last_errors.is_empty());
}

// Fixed metadata only: never print credentials, reflected poll output or errors.
async fn watcher_diag(pool: &sqlx::SqlitePool, integration_id: &str) -> String {
    let (stored, cfg) = stored_watcher(pool, integration_id).await;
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

/// Ticks until one spawn delivers `marker` and records a clean fire.
async fn wait_for_watcher_fire(
    runtime: &WatcherRuntime,
    pool: &sqlx::SqlitePool,
    config: &Arc<Config>,
    agent_id: &str,
    integration_id: &str,
    marker: &str,
) {
    let started = std::time::Instant::now();
    let mut spawned = 0;
    loop {
        spawned += watcher_tick(runtime, pool, config).await;
        let inbox = db::get_agent_inbox(pool, agent_id, true).await.unwrap();
        let (stored, cfg) = stored_watcher(pool, integration_id).await;
        if inbox.iter().any(|message| message.payload.contains(marker))
            && cfg.last_poll_outcome.as_deref() == Some("fired")
        {
            assert_eq!(spawned, 1);
            assert!(cfg.last_errors.is_empty());
            assert!(stored.last_fire_at.is_some());
            let diag = watcher_diag(pool, integration_id).await;
            eprintln!("WATCHER_SEEDED_FIRE=PASS spawned=1 {diag}");
            return;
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
    let config = Arc::new(common::test_config());
    let runtime = WatcherRuntime::new();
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
    let config = Arc::new(config);
    saturn::tools::agent_ns::initialize_runtime(&config)
        .await
        .expect("mandatory isolation validation");
    let (app, state) = common::test_app_with_config_and_state((*config).clone()).await;
    let pool = state.pool.clone();
    let agent = common::create_test_agent(&pool, "managed-domain-test", None).await;
    let run = |name: &'static str, args: Value| tool(&config, &pool, &agent.id, name, args);
    let before = std::fs::read("/app/Caddyfile").unwrap();
    let core_root = std::fs::canonicalize("/").unwrap();
    let isolated = run("bash", json!({
        "command":"test \"$(id -u)\" = 0 && test ! -e /app/Caddyfile && test ! -e /data/state && test ! -e /run/saturn-agent-ns.pid && echo isolated", "bypass_rtk":true
    })).await.ok();
    assert_eq!(isolated["exit_code"], 0, "{isolated}");
    assert!(isolated["stdout"].as_str().unwrap().contains("isolated"));
    let args = json!({"command":"readlink /proc/self/ns/ipc", "bypass_rtk":true});
    let ipc = run("bash", args).await.ok();
    let worker_ipc = ipc["stdout"].as_str().unwrap().trim();
    let core_ipc = std::fs::read_link("/proc/self/ns/ipc").unwrap();
    assert!(worker_ipc.starts_with("ipc:["), "{ipc}");
    assert_ne!(
        worker_ipc,
        core_ipc.to_str().unwrap(),
        "bash shares core IPC"
    );
    let args = json!({"path":"/app/Caddyfile","content":"worker-only"});
    let written = run("write_file", args).await.ok();
    let read = run("read_file", json!({"path":"/app/Caddyfile"}))
        .await
        .ok();
    assert_eq!(read["file_hash"], written["new_hash"]);
    run("edit_file", json!({"path":"/app/Caddyfile","old_string":"worker-only","new_string":"worker-edited","expected_hash":written["new_hash"]})).await.ok();
    assert_eq!(
        std::fs::read("/app/Caddyfile").unwrap(),
        before,
        "file tools changed trusted proxy bytes"
    );
    assert_eq!(std::fs::canonicalize("/").unwrap(), core_root);
    let args = json!({"path":"/proc/1/root/app/Caddyfile"});
    run("read_file", args).await.err();
    let link = "ln -s /data/state /data/workspace/core-state-link";
    run("bash", json!({"command":link, "bypass_rtk":true}))
        .await
        .ok();
    let args = json!({"path":"/data/workspace/core-state-link/saturn.db"});
    run("read_file", args).await.err();
    let mut tasks = Vec::new();
    for index in 0..16 {
        let config = config.clone();
        let pool = pool.clone();
        let id = agent.id.clone();
        let args =
            json!({"path":format!("/data/workspace/concurrent-{index}"),"content":"concurrent"});
        tasks.push(tokio::spawn(async move {
            tool(&config, &pool, &id, "write_file", args).await.ok()
        }));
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
    let args = json!({"path":"/data/workspace/mcp-probe.py","content":script});
    run("write_file", args).await.ok();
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
    let runtime = WatcherRuntime::new();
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
    let args = json!({"path":"/data/workspace/demo-probe.py","content":script});
    run("write_file", args).await.ok();
    let rig = ToolRig::with_config(&pool, (*config).clone());
    let publish = ToolContext {
        demos: state.demos.clone(),
        ..managed(&rig, &agent.id)
    };
    let args = json!({"command":"exec python3 /data/workspace/demo-probe.py"});
    let publication = execute_tool(&publish, "publish_app", &args).await.ok();
    let viewer = publication["viewer_path"].as_str().unwrap();
    let anon = Api::anon(&app);
    let body = json!({"display_name":"managed-test-human","existing":true});
    let login = anon
        .send(json_req(Method::POST, "/api/v1/login", "", &body))
        .await;
    assert_eq!(login.status, StatusCode::OK);
    let identity = pair(&login);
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
    let args = json!({"command":command,"bypass_rtk":true});
    let denied = run("bash", args).await.ok();
    serving.abort();
    #[cfg(not(feature = "hosted"))]
    tailnet_ingress::assert_worker_cannot_use_ingress(&config, &pool, &agent.id, core).await;
    assert_eq!(denied["exit_code"], 0, "{denied}");
    assert!(denied["stdout"]
        .as_str()
        .unwrap()
        .contains("worker-core-http-denied"));
    let denied = anon.send(get_req(viewer, &identity)).await;
    assert_eq!(
        denied.status,
        StatusCode::FORBIDDEN,
        "name login opened managed app"
    );
    let body = json!({"token":config.selfhost.operator_token});
    let exchange = json_req(Method::POST, "/api/v1/operator/session", &identity, &body);
    let exchange = anon.send(exchange).await;
    assert_eq!(exchange.status, StatusCode::NO_CONTENT);
    let human = format!("{identity}; {}", pair(&exchange));
    let allowed = anon.send(get_req(viewer, &human)).await;
    assert_eq!(allowed.status, StatusCode::SEE_OTHER);
    let id = publication["id"].as_str().unwrap();
    let location = allowed.header("location");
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
    let entered = anon.send(app_get(enter, "")).await;
    assert_eq!(entered.status, StatusCode::OK);
    let page = anon.send(app_get("/", &pair(&entered))).await;
    assert_eq!(page.status, StatusCode::OK);
    assert_eq!(page.text, "hello managed app");
    let proxied = anon.send(json_req(Method::POST,&format!("/api/v1/demos/{id}/http"),&human,
        &json!({"method":"GET","path":"/","headers":{"cookie":"fake-human-cookie","authorization":"secret","x-forwarded-host":"core","x-saturn-tailnet-proof":"must-not-reach-app"},"body_base64":""}))).await;
    assert_eq!(proxied.status, StatusCode::OK);
    assert!(!proxied.headers.contains_key("set-cookie"));
    assert_eq!(proxied.text, "hello managed app");
    state.demos.stop_agent(&agent.id);
    let stopped = anon.send(get_req(viewer, &human)).await;
    assert_ne!(
        stopped.status,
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
    run("bash", json!({"command":"echo unsafe"})).await.err();
    run("read_file", json!({"path":"/app/Caddyfile"}))
        .await
        .err();
    std::fs::write(&manifest, original).unwrap();
}
