use super::*;
use crate::events::{EventBus, SystemEvent};
#[cfg(unix)]
#[allow(dead_code)]
#[path = "../../../../crates/saturn-selfhost/src/tailnet.rs"]
mod tailnet_proxy;
use axum::extract::Request;
use http_body_util::BodyExt;
use serde_json::json;
use tower::ServiceExt;

async fn fixture_app() -> (u16, tokio::task::JoinHandle<()>) {
    let app = Router::new()
        .route("/", get(|| async { Html(r##"
            <link rel="stylesheet" href="/style.css">
            <h1 id="app">App fixture</h1><img id="image" src="/pixel.svg">
            <nav>
                <a id="fragment-link" href="#l2"><span>Line 2</span></a>
                <a id="other-path-link" href="/health#l2">Other document</a>
                <a id="external-link" href="https://example.invalid/#l2">External document</a>
                <a id="parent-link" href="#l2" target="_parent">Parent</a>
                <a id="top-link" href="#l2" target="_top">Top window</a>
                <a id="blank-link" href="#l2" target="_blank">New window</a>
                <a id="ping-link" href="#l2" ping="/health">Tracked link</a>
                <a id="download-link" href="#l2" download>Download</a>
            </nav>
            <div style="height:120vh"></div><h2 id="l2">Line 2 target</h2>
            <script src="/app.js"></script>
        "##) }))
        .route("/style.css", get(|| async { ([("content-type", "text/css")], "h1{color:rgb(12,34,56)}") }))
        .route("/pixel.svg", get(|| async { ([("content-type", "image/svg+xml")], "<svg xmlns='http://www.w3.org/2000/svg' width='2' height='2'><rect width='2' height='2' fill='red'/></svg>") }))
        .route("/app.js", get(|| async { ([("content-type", "text/javascript")], include_str!("fixture-app.js")) }))
        .route("/echo", post(|headers: axum::http::HeaderMap, body: String| async move { Json(json!({
            "body": body,
            "cookie": headers.get("cookie").and_then(|v| v.to_str().ok()),
            "authorization": headers.get("authorization").and_then(|v| v.to_str().ok()),
            "edge": headers.get("x-saturn-edge-proof").and_then(|v| v.to_str().ok()),
            "tailnet": headers.get("x-saturn-tailnet-proof").and_then(|v| v.to_str().ok()),
            "host": headers.get("host").and_then(|v| v.to_str().ok()),
        })) }))
        .route("/cookies", get(|| async { ([("set-cookie", "app_cookie=evil; Path=/"), ("location", "/api/v1/logout"), ("x-secret", "evil"), ("access-control-allow-origin", "*")], "app-only") }))
        .route("/sse", get(|| async {
            let stream = futures::stream::iter(vec![Ok::<_, std::convert::Infallible>("id: 7\nevent: hello\ndata: streamed\n\n")]).chain(futures::stream::pending());
            ([("content-type", "text/event-stream")], Body::from_stream(stream))
        }))
        .route("/ws", get(|ws: WebSocketUpgrade| async { ws.on_upgrade(|mut socket| async move {
            while let Some(Ok(message)) = socket.recv().await { if matches!(message, Message::Text(_) | Message::Binary(_)) && socket.send(message).await.is_err() { break; } }
        }) }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let task = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (port, task)
}

fn broker(registry: DemoRegistry) -> Router {
    routes::<DemoState>().with_state(DemoState {
        registry,
        api_base: "/api/v1".into(),
        app_origin: None,
    })
}

fn http_request(id: &str, body: serde_json::Value) -> Request {
    Request::builder()
        .method("POST")
        .uri(format!("/demos/{id}/http"))
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap()
}

#[tokio::test]
async fn http_strips_human_secrets_and_trusted_response_headers() {
    let (port, task) = fixture_app().await;
    let registry = DemoRegistry::default();
    let id = registry.insert_test_target("fixture-agent", port);
    let app = broker(registry);
    let response = app.clone().oneshot(http_request(&id, json!({
        "method": "POST", "path": "/echo", "body_base64": "dGVzdA==", "headers": {
            "cookie": "saturn_operator=SECRET", "authorization": "Bearer SECRET", "x-saturn-edge-proof": "SECRET", "x-forwarded-host": "evil", "host": "core:3000", "connection": "upgrade", "content-type": "text/plain"
        }
    }))).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let data: serde_json::Value =
        serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(data["body"], "test");
    assert!(data["cookie"].is_null());
    assert!(data["authorization"].is_null());
    assert!(data["edge"].is_null());
    assert_eq!(data["host"], format!("127.0.0.1:{port}"));
    let response = app
        .oneshot(http_request(
            &id,
            json!({"method": "GET", "path": "/cookies"}),
        ))
        .await
        .unwrap();
    for name in [
        "set-cookie",
        "location",
        "x-secret",
        "access-control-allow-origin",
    ] {
        assert!(!response.headers().contains_key(name), "{name}");
    }
    task.abort();
}

#[tokio::test]
async fn requests_cannot_choose_core_or_external_targets() {
    let (port, task) = fixture_app().await;
    let registry = DemoRegistry::default();
    let id = registry.insert_test_target("fixture-agent", port);
    let app = broker(registry.clone());
    for path in [
        "http://127.0.0.1:3000/api/v1/agents",
        "//core:3000/",
        "ws://example.invalid/",
        "/#fragment",
    ] {
        assert_eq!(
            app.clone()
                .oneshot(http_request(&id, json!({"method": "GET", "path": path})))
                .await
                .unwrap()
                .status(),
            StatusCode::BAD_REQUEST
        );
    }
    for extra in ["host", "port", "url", "agent_id"] {
        assert_eq!(
            app.clone()
                .oneshot(http_request(
                    &id,
                    json!({"method": "GET", "path": "/", extra: "untrusted"})
                ))
                .await
                .unwrap()
                .status(),
            StatusCode::UNPROCESSABLE_ENTITY
        );
    }
    assert_eq!(
        app.clone()
            .oneshot(http_request(&id, json!({"method": "CONNECT", "path": "/"})))
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );
    assert!(registry.stop(&id));
    assert_eq!(
        app.oneshot(http_request(&id, json!({"method": "GET", "path": "/"})))
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
    task.abort();
}

#[tokio::test]
async fn dead_upstream_answers_404_and_revokes_registration() {
    // Bound but never listening: connects are refused and no test can reuse it.
    let held = tokio::net::TcpSocket::new_v4().unwrap();
    held.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let port = held.local_addr().unwrap().port();
    let registry = DemoRegistry::default();
    let id = registry.insert_test_target("fixture-agent", port);
    let response = broker(registry.clone())
        .oneshot(http_request(&id, json!({"method": "GET", "path": "/"})))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(body["code"], "demo_unavailable");
    assert!(registry.target(&id).is_none());

    let id = registry.insert_test_target("fixture-agent", port);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = broker(registry.clone());
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let url = format!("ws://{addr}/demos/{id}/ws?path=/ws");
    match tokio_tungstenite::connect_async(url).await {
        Err(tokio_tungstenite::tungstenite::Error::Http(response)) => {
            assert_eq!(response.status(), StatusCode::NOT_FOUND);
        }
        other => panic!("expected a 404 upgrade refusal, got {other:?}"),
    }
    assert!(registry.target(&id).is_none());
    server.abort();
    drop(held);
}

#[tokio::test]
async fn sse_response_is_streamed_before_upstream_closes() {
    let (port, task) = fixture_app().await;
    let registry = DemoRegistry::default();
    let id = registry.insert_test_target("fixture-agent", port);
    let response = broker(registry)
        .oneshot(http_request(&id, json!({"method": "GET", "path": "/sse"})))
        .await
        .unwrap();
    let mut body = response.into_body();
    let frame = tokio::time::timeout(Duration::from_secs(2), body.frame())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(std::str::from_utf8(frame.data_ref().unwrap())
        .unwrap()
        .contains("data: streamed"));
    task.abort();
}

#[test]
fn reserved_core_ports_cannot_be_registered() {
    for port in [0, 80, 443, 2019, 3000, 3100, 8080, 9000] {
        assert!(reserved_port(port));
    }
    assert!(!reserved_port(42042));
}

#[tokio::test]
async fn agent_stop_revokes_only_owned_registrations() {
    let registry = DemoRegistry::default();
    let first = registry.insert_test_target("fixture-agent", 42421);
    let second = registry.insert_test_target("fixture-agent", 42422);
    // Distinct ownership is assigned by trusted dispatcher, never caller JSON.
    let other = registry.insert_test_target("other-agent", 42423);
    registry.stop_agent("fixture-agent");
    assert!(registry.target(&first).is_none());
    assert!(registry.target(&second).is_none());
    assert!(registry.target(&other).is_some());
}

/// Real-browser local transport fixture only. Namespace/launch behavior has a separate isolated-host gate.
#[tokio::test]
#[ignore = "manual: needs a real browser driving the local transport fixture"]
async fn browser_fixture() {
    let (port, _app_task) = fixture_app().await;
    let state = app_state().await;
    let id = state.demos.insert_test_target("fixture-agent", port);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let server_port = listener.local_addr().unwrap().port();
    let mut info =
        json!({"port": server_port, "id": id, "token": state.config.selfhost.operator_token});
    let path = std::env::var("SATURN_DEMO_FIXTURE_INFO").expect("fixture info path");
    #[cfg(unix)]
    if let Ok(origin) = std::env::var("SATURN_DEMO_TAILNET_ORIGIN") {
        let socket = std::path::Path::new(&path).with_file_name("tailnet.sock");
        let api = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = api.local_addr().unwrap().port();
        let mut tailnet_state = state.clone();
        let mut config = (*state.config).clone();
        config.selfhost.managed_vm = true;
        config.api.external_base_url = Some(origin.clone());
        tailnet_state.config = Arc::new(config);
        let app = super::super::router(tailnet_state);
        tokio::spawn(async move {
            axum::serve(api, app).await.unwrap();
        });
        let policy = Arc::new(
            tailnet_proxy::Policy::new(
                &origin,
                port,
                state.config.selfhost.operator_token.as_deref().unwrap(),
            )
            .unwrap(),
        );
        let dns = reqwest::Url::parse(&origin)
            .unwrap()
            .host_str()
            .unwrap()
            .to_string();
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                let policy = policy.clone();
                let dns = dns.clone();
                tokio::spawn(async move {
                    let service = hyper::service::service_fn(move |request| {
                        let policy = policy.clone();
                        let status = json!({"BackendState":"Running","Self":{"Online":true,"DNSName":dns,"TailscaleIPs":["100.101.102.103","fd7a:115c:a1e0::1"]}});
                        async move {
                            Ok::<_, std::convert::Infallible>(
                                tailnet_proxy::handle(
                                    &policy,
                                    request,
                                    tailnet_proxy::Identity::parse(status.to_string().as_bytes()),
                                )
                                .await,
                            )
                        }
                    });
                    let _ = hyper::server::conn::http1::Builder::new()
                        .serve_connection(hyper_util::rt::TokioIo::new(stream), service)
                        .with_upgrades()
                        .await;
                });
            }
        });
        info["tailnet_socket"] = json!(socket);
    }
    tokio::fs::write(path, info.to_string()).await.unwrap();
    axum::serve(listener, super::super::router(state))
        .await
        .unwrap();
}

pub(in crate::api) async fn app_state() -> AppState {
    use crate::config::Config;
    use std::sync::{atomic::AtomicUsize, RwLock};
    let mut config = Config::default();
    config.selfhost.operator_token =
        Some("test_browser_operator_0000000000000000000000000000".into());
    config.session.secret = Some("test_browser_session_00000000000000000000000000000".into());
    let key = crate::config::derive_session_key(config.session.secret.as_ref().unwrap());
    let credential_key = Arc::new(crate::credentials::CredentialKey::from_secret(
        "test_credential_key_00000000000000000000000000000",
    ));
    let tiers = config.resolve_tiers().unwrap();
    let pool = crate::test_support::pool().await;
    let (events, _) = EventBus::channel(1024);
    AppState {
        pool: pool.clone(),
        config: Arc::new(config),
        events,
        interrupt_map: Arc::new(Mutex::new(HashMap::new())),
        session_key: key,
        credential_key,
        mcp: crate::mcp::McpSupervisor::new(pool, Default::default()),
        watcher: crate::watcher::WatcherRuntime::new(),
        demos: DemoRegistry::default(),
        dispatcher_control: Arc::new(Mutex::new(Default::default())),
        dispatcher_cap: Arc::new(AtomicUsize::new(4)),
        provider_keys: Arc::new(RwLock::new(crate::provider_keys::ProviderKeys::empty())),
        tiers: Arc::new(RwLock::new(tiers)),
        models_overrides: Arc::new(RwLock::new(Default::default())),
        model_context: Arc::new(RwLock::new(Default::default())),
        model_context_write: Arc::new(tokio::sync::Mutex::new(())),
        discovered_models: Arc::new(RwLock::new(Vec::new())),
        last_heal: Default::default(),
        github_reconcile: crate::github_reconcile::ReconcileCache::new(),
        github_pat_reconcile: crate::github_reconcile::PatReconcileCache::new(),
        user_store: crate::user_store_sync::UserStoreSync::disabled(),
        codex_login: crate::api::auth_codex::CodexLoginState::default(),
    }
}

async fn child(command: &str) -> AppProcess {
    let mut command_builder =
        tokio::process::Command::new(crate::tools::native_exec::bash().unwrap());
    command_builder.args(["-c", command]).kill_on_drop(false);
    #[cfg(unix)]
    command_builder.process_group(0);
    AppProcess::new(command_builder.spawn().unwrap())
}

async fn disappears(registry: &DemoRegistry, id: &str) {
    tokio::time::timeout(Duration::from_secs(3), async {
        while registry.target(id).is_some() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn process_exit_and_generation_expiry_revoke_registrations() {
    let registry = DemoRegistry::default();
    let id = registry
        .register(
            "fixture-agent",
            42431,
            Endpoint::Native,
            child("exit 0").await,
            registry.publication_epoch("fixture-agent"),
        )
        .unwrap();
    disappears(&registry, &id).await;
    let endpoint = Endpoint::Managed {
        config: Box::default(),
        namespace: AgentNs::for_test(424242, "/nonexistent-fixture-root", None),
    };
    let process = child("sleep 60").await;
    let pid = process.id().unwrap();
    let id = registry
        .register(
            "fixture-agent",
            42432,
            endpoint,
            process,
            registry.publication_epoch("fixture-agent"),
        )
        .unwrap();
    disappears(&registry, &id).await;
    tokio::time::timeout(Duration::from_secs(2), async {
        while unsafe { libc::kill(pid as i32, 0) } == 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn stopping_registration_kills_process_group_and_reaps_child() {
    let registry = DemoRegistry::default();
    let process = child("sleep 60 & wait").await;
    let pid = process.id().unwrap();
    let id = registry
        .register(
            "fixture-agent",
            42433,
            Endpoint::Native,
            process,
            registry.publication_epoch("fixture-agent"),
        )
        .unwrap();
    assert!(registry.stop(&id));
    disappears(&registry, &id).await;
    tokio::time::timeout(Duration::from_secs(2), async {
        while unsafe { libc::kill(pid as i32, 0) } == 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
}

#[cfg(target_os = "linux")]
async fn descendant_stopped(pid: i32) {
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
                Err(_) => break,
                Ok(stat)
                    if stat
                        .rsplit_once(") ")
                        .is_some_and(|(_, tail)| tail.starts_with('Z')) =>
                {
                    break
                }
                _ => tokio::time::sleep(Duration::from_millis(10)).await,
            }
        }
    })
    .await
    .unwrap();
}

/// A shell that backgrounds `sleep 60`, records its pid, then runs `tail`.
#[cfg(target_os = "linux")]
async fn with_descendant(tail: &str) -> (AppProcess, i32) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("descendant.pid");
    let process = child(&format!("sleep 60 & echo $! > {}; {tail}", path.display())).await;
    let pid = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let Ok(contents) = std::fs::read_to_string(&path) {
                if let Ok(pid) = contents.trim().parse() {
                    break pid;
                }
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    (process, pid)
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn natural_app_exit_cleans_live_descendant_before_reaping() {
    let registry = DemoRegistry::default();
    let (process, pid) = with_descendant("exit 0").await;
    let id = registry
        .register(
            "natural-exit",
            42441,
            Endpoint::Native,
            process,
            registry.publication_epoch("natural-exit"),
        )
        .unwrap();
    disappears(&registry, &id).await;
    descendant_stopped(pid).await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn failed_registration_drop_cleans_live_descendant() {
    let registry = DemoRegistry::default();
    let epoch = registry.publication_epoch("startup-failure");
    registry.stop_agent("startup-failure");
    let (process, pid) = with_descendant("exit 0").await;
    assert!(registry
        .register("startup-failure", 42442, Endpoint::Native, process, epoch)
        .is_err());
    descendant_stopped(pid).await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn cancelled_startup_drop_cleans_live_descendant() {
    let (process, pid) = with_descendant("wait").await;
    let (ready, started) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(async move {
        let _process = process;
        ready.send(()).unwrap();
        std::future::pending::<()>().await;
    });
    started.await.unwrap();
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    descendant_stopped(pid).await;
}

#[tokio::test]
async fn every_demo_route_requires_human_authority_and_trusted_origin() {
    let state = app_state().await;
    let id = state.demos.insert_test_target("fixture-agent", 42434);
    let token = state.config.selfhost.operator_token.clone().unwrap();
    let app = super::super::router(state);
    let login = Request::builder()
        .method("POST")
        .uri("/api/v1/login")
        .header("host", "localhost")
        .header("origin", "http://localhost")
        .header("content-type", "application/json")
        .body(Body::from(
            json!({"display_name": "authority-fixture"}).to_string(),
        ))
        .unwrap();
    let login = app.clone().oneshot(login).await.unwrap();
    assert_eq!(login.status(), StatusCode::OK);
    let identity = login
        .headers()
        .get("set-cookie")
        .unwrap()
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    let exchange = Request::builder()
        .method("POST")
        .uri("/api/v1/operator/session")
        .header("host", "localhost")
        .header("origin", "http://localhost")
        .header("content-type", "application/json")
        .body(Body::from(json!({"token": token}).to_string()))
        .unwrap();
    let exchange = app.clone().oneshot(exchange).await.unwrap();
    assert_eq!(exchange.status(), StatusCode::NO_CONTENT);
    let operator = exchange
        .headers()
        .get("set-cookie")
        .unwrap()
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap();
    let genuine = format!("{identity}; {operator}");
    for (method, suffix) in [
        ("GET", "view"),
        ("POST", "http"),
        ("GET", "ws?path=/ws"),
        ("DELETE", ""),
    ] {
        for (cookie, origin, site) in [
            (&identity, "http://localhost", "same-origin"),
            (&genuine, "null", "cross-site"),
            (&genuine, "http://evil.example", "cross-site"),
        ] {
            let path = if suffix.is_empty() {
                format!("/api/v1/demos/{id}")
            } else {
                format!("/api/v1/demos/{id}/{suffix}")
            };
            let request = Request::builder()
                .method(method)
                .uri(path)
                .header("host", "localhost")
                .header("origin", origin)
                .header("sec-fetch-site", site)
                .header("cookie", cookie)
                .body(Body::empty())
                .unwrap();
            assert_eq!(
                app.clone().oneshot(request).await.unwrap().status(),
                StatusCode::FORBIDDEN,
                "{method} {suffix} {origin}"
            );
        }
    }
    let request = Request::builder()
        .uri(format!("/api/v1/demos/{id}/view"))
        .header("host", "localhost")
        .header("cookie", genuine)
        .body(Body::empty())
        .unwrap();
    assert_eq!(app.oneshot(request).await.unwrap().status(), StatusCode::OK);
}

async fn fixture_agent(pool: &sqlx::SqlitePool, title: &str) -> String {
    crate::test_support::agent(pool, title).await.id
}

#[tokio::test]
async fn lifecycle_events_revoke_only_the_stopped_or_terminated_agent() {
    let state = app_state().await;
    let first_agent = fixture_agent(&state.pool, "first-publisher").await;
    let second_agent = fixture_agent(&state.pool, "second-publisher").await;
    let first = state.demos.insert_test_target(&first_agent, 42500);
    let second = state.demos.insert_test_target(&second_agent, 42501);
    let epoch = state.demos.publication_epoch(&first_agent);
    let (sender, receiver) = EventBus::channel(8);
    let hook = state.demos.bind_lifecycle(state.pool.clone(), receiver);
    sender.emit(SystemEvent::AgentStopped {
        id: first_agent.clone(),
        was_executing: true,
    });
    disappears(&state.demos, &first).await;
    assert!(state.demos.target(&second).is_some());
    assert!(state.demos.publication_epoch(&first_agent) != epoch);
    sender.emit(SystemEvent::AgentTerminated {
        id: second_agent,
        reason: "fixture".into(),
    });
    disappears(&state.demos, &second).await;
    drop(sender);
    hook.await.unwrap();
}

#[tokio::test]
async fn a_token_flood_leaves_published_apps_running() {
    let state = app_state().await;
    let agent = fixture_agent(&state.pool, "publisher").await;
    let other = fixture_agent(&state.pool, "other").await;
    let id = state.demos.insert_test_target(&agent, 42520);
    let stopped = state.demos.insert_test_target(&other, 42521);
    let (sender, receiver) = EventBus::channel(1);
    for _ in 0..10_000 {
        sender.emit(SystemEvent::AgentStreamChunk {
            agent_id: agent.clone(),
            content: "token".into(),
        });
    }
    sender.emit(SystemEvent::AgentStopped {
        id: other,
        was_executing: true,
    });
    let hook = state.demos.bind_lifecycle(state.pool.clone(), receiver);
    disappears(&state.demos, &stopped).await;
    assert!(state.demos.target(&id).is_some());
    hook.abort();
}

#[tokio::test]
async fn lag_closure_and_hook_cancellation_fail_closed() {
    let state = app_state().await;
    let agent = fixture_agent(&state.pool, "lag-publisher").await;
    let id = state.demos.insert_test_target(&agent, 42502);
    let epoch = state.demos.publication_epoch(&agent);
    let (sender, receiver) = EventBus::channel(1);
    // Overflow before the hook starts with NON-revoking events: only Lagged can revoke this entry.
    for _ in 0..4 {
        sender.emit(SystemEvent::DispatcherResumed {});
    }
    let hook = state.demos.bind_lifecycle(state.pool.clone(), receiver);
    disappears(&state.demos, &id).await;
    assert!(state.demos.publication_epoch(&agent) != epoch);
    let id = state.demos.insert_test_target(&agent, 42503);
    drop(sender);
    hook.await.unwrap();
    assert!(state.demos.target(&id).is_none());
    let (_sender, receiver) = EventBus::channel(8);
    let hook = state.demos.bind_lifecycle(state.pool.clone(), receiver);
    let id = state.demos.insert_test_target(&agent, 42504);
    hook.abort();
    let _ = hook.await;
    assert!(state.demos.target(&id).is_none());
}

#[tokio::test]
async fn periodic_db_check_covers_a_missing_termination_event() {
    let state = app_state().await;
    let agent = fixture_agent(&state.pool, "silent-termination").await;
    let id = state.demos.insert_test_target(&agent, 42505);
    let (sender, receiver) = EventBus::channel(8);
    let hook = state.demos.bind_lifecycle(state.pool.clone(), receiver);
    crate::db::force_terminate_agent(&state.pool, &agent)
        .await
        .unwrap();
    disappears(&state.demos, &id).await;
    drop(sender);
    hook.await.unwrap();
}

#[tokio::test]
async fn lifecycle_epochs_reject_unregistered_inflight_app_after_stop_or_lag() {
    let registry = DemoRegistry::default();
    for global in [false, true] {
        let epoch = registry.publication_epoch("inflight-agent");
        if global {
            registry.stop_all();
        } else {
            registry.stop_agent("inflight-agent");
        }
        let result = registry.register(
            "inflight-agent",
            42506,
            Endpoint::Native,
            child("sleep 60").await,
            epoch,
        );
        assert!(result.is_err());
        assert!(registry.0.lock().unwrap().targets.is_empty());
    }
}

#[tokio::test]
async fn publication_checks_missing_dead_or_lifecycle_changed_trusted_agent() {
    use crate::tools::publish_app::{finish_publication, require_live_agent};
    let state = app_state().await;
    assert!(require_live_agent(&state.pool, "not-an-agent")
        .await
        .is_err());
    let agent = fixture_agent(&state.pool, "publication-race").await;
    assert!(require_live_agent(&state.pool, &agent).await.is_ok());
    let epoch = state.demos.publication_epoch(&agent);
    let id = state.demos.insert_test_target(&agent, 42507);
    assert!(
        finish_publication(&state.pool, &state.demos, &agent, &id, epoch)
            .await
            .is_ok()
    );
    // A stop during startup can leave DB status idle, so epoch validation is necessary in addition to DB liveness.
    state.demos.stop_agent(&agent);
    let replacement = state.demos.insert_test_target(&agent, 42508);
    assert!(
        finish_publication(&state.pool, &state.demos, &agent, &replacement, epoch)
            .await
            .is_err()
    );
    assert!(state.demos.target(&replacement).is_none());
    let epoch = state.demos.publication_epoch(&agent);
    let id = state.demos.insert_test_target(&agent, 42509);
    crate::db::force_terminate_agent(&state.pool, &agent)
        .await
        .unwrap();
    assert!(require_live_agent(&state.pool, &agent).await.is_err());
    assert!(
        finish_publication(&state.pool, &state.demos, &agent, &id, epoch)
            .await
            .is_err()
    );
    assert!(state.demos.target(&id).is_none());
}

#[tokio::test]
async fn db_failure_revokes_existing_app_and_rejects_postpublication_race() {
    let state = app_state().await;
    let agent = fixture_agent(&state.pool, "db-failure-publisher").await;
    let id = state.demos.insert_test_target(&agent, 42510);
    let epoch = state.demos.publication_epoch(&agent);
    state.pool.close().await;
    assert!(crate::tools::publish_app::finish_publication(
        &state.pool,
        &state.demos,
        &agent,
        &id,
        epoch
    )
    .await
    .is_err());
    assert!(state.demos.target(&id).is_none());
    let id = state.demos.insert_test_target(&agent, 42511);
    let (sender, receiver) = EventBus::channel(8);
    let hook = state.demos.bind_lifecycle(state.pool.clone(), receiver);
    disappears(&state.demos, &id).await;
    drop(sender);
    hook.await.unwrap();
}

#[tokio::test]
async fn native_publish_spawns_port_listener_and_stop_tears_down_its_group() {
    let registry = DemoRegistry::default();
    let dir = tempfile::tempdir().unwrap();
    let pidfile = dir.path().join("helper.pid");
    let command = format!(
        "sleep 60 & echo $! > {}; exec perl -MIO::Socket::INET -e '$s = IO::Socket::INET->new(LocalAddr => \"127.0.0.1\", LocalPort => $ENV{{PORT}}, Listen => 5, ReuseAddr => 1) or die; print {{$c = $s->accept}} \"HTTP/1.0 200 OK\\r\\n\\r\\nnative\" while 1'",
        pidfile.display()
    );
    let id = registry
        .publish(
            "native-agent",
            &BashConfig::default(),
            &command,
            Some(dir.path()),
            &Default::default(),
        )
        .await
        .expect("native publish reaches readiness");
    let target = registry.target(&id).expect("registered");
    assert!(matches!(target.endpoint, Endpoint::Native));
    assert!(target.connect().await.is_ok());
    let helper: i32 = std::fs::read_to_string(&pidfile)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(registry.stop(&id));
    disappears(&registry, &id).await;
    tokio::time::timeout(Duration::from_secs(3), async {
        while unsafe { libc::kill(helper, 0) } == 0 || target.connect().await.is_ok() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("app group stopped and its listener closed");
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn sandboxed_native_publish_cannot_write_outside_allowed_roots() {
    let dir = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir_in(".").unwrap();
    let sandbox = crate::tools::sandbox::SandboxPolicy {
        enabled: true,
        allowed_roots: vec![dir.path().canonicalize().unwrap()],
    };
    if !crate::tools::native_exec::landlock_blocks(&sandbox, outside.path()) {
        eprintln!("skipping: Landlock is not enforced on this kernel");
        return;
    }
    let target = outside.path().canonicalize().unwrap().join("escape");
    let command = format!(
        "touch '{}' 2>/dev/null; exec perl -MIO::Socket::INET -e '$s = IO::Socket::INET->new(LocalAddr => \"127.0.0.1\", LocalPort => $ENV{{PORT}}, Listen => 5, ReuseAddr => 1) or die; $s->accept while 1'",
        target.display()
    );
    let registry = DemoRegistry::default();
    let id = registry
        .publish(
            "sandboxed-agent",
            &BashConfig::default(),
            &command,
            Some(dir.path()),
            &sandbox,
        )
        .await
        .expect("sandboxed native publish reaches readiness");
    assert!(!target.exists(), "app escaped the Landlock write policy");
    assert!(registry.stop(&id));
}
