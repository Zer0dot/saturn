use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

struct Reply {
    wire: String,
    delay: Duration,
    hold: bool,
}

impl Reply {
    fn json(body: &str) -> Self {
        Self {
            wire: format!(
                // The fake server serves exactly one request per socket.
                "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            ),
            delay: Duration::ZERO,
            hold: false,
        }
    }

    fn held_headers() -> Self {
        Self {
            wire: String::new(),
            hold: true,
            ..Self::json("")
        }
    }

    fn stalled_body() -> Self {
        Self {
            wire: "HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\n[".into(),
            hold: true,
            ..Self::json("")
        }
    }

    fn status(status: &str) -> Self {
        Self {
            wire: format!("HTTP/1.1 {status}\r\nConnection: close\r\nContent-Length: 0\r\n\r\n"),
            ..Self::json("")
        }
    }

    fn sse(data: &str) -> Self {
        Self {
            wire: format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n{data}"),
            hold: true,
            ..Self::json("")
        }
    }

    fn delayed(mut self, delay: Duration) -> Self {
        self.delay = delay;
        self
    }
}

struct Server {
    base: String,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn fake_server(reply: impl Fn(&str) -> Reply + Send + Sync + 'static) -> Server {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let reply = Arc::new(reply);
    let task = tokio::spawn(async move {
        let mut connections = tokio::task::JoinSet::new();
        loop {
            tokio::select! {
                accepted = listener.accept() => {
                    let (mut socket, _) = accepted.unwrap();
                    let reply = reply.clone();
                    connections.spawn(async move {
                        let mut request = Vec::new();
                        while !request.ends_with(b"\r\n\r\n") {
                            let byte = socket.read_u8().await.unwrap();
                            request.push(byte);
                        }
                        let request = String::from_utf8(request).unwrap();
                        let length = request.lines().find_map(|line| {
                            let (name, value) = line.split_once(':')?;
                            name.eq_ignore_ascii_case("content-length")
                                .then(|| value.trim().parse::<usize>().unwrap())
                        }).unwrap_or(0);
                        let mut body = vec![0; length];
                        socket.read_exact(&mut body).await.unwrap();
                        let path = request.split_whitespace().nth(1).unwrap();
                        let response = reply(path);
                        tokio::time::sleep(response.delay).await;
                        let _ = socket.write_all(response.wire.as_bytes()).await;
                        if response.hold {
                            std::future::pending::<()>().await;
                        }
                    });
                }
                completed = connections.join_next(), if !connections.is_empty() => {
                    completed.unwrap().unwrap();
                }
            }
        }
    });
    Server { base, task }
}

async fn bounded<T>(future: impl std::future::Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_millis(700), future)
        .await
        .expect("wait exceeded its 150ms budget and scheduling allowance")
}

const BUDGET: Duration = Duration::from_millis(150);

#[tokio::test]
async fn readiness_bounds_held_headers() {
    let server = fake_server(|_| Reply::held_headers()).await;
    assert!(!bounded(wait_ok(&server.base, BUDGET)).await);
}

#[tokio::test]
async fn readiness_still_needs_only_successful_headers() {
    let server = fake_server(|_| Reply::stalled_body()).await;
    assert!(bounded(wait_ok(&server.base, BUDGET)).await);
}

#[tokio::test]
async fn readiness_retries_unsuccessful_statuses() {
    let attempts = Arc::new(AtomicUsize::new(0));
    let seen = attempts.clone();
    let server = fake_server(move |_| {
        if seen.fetch_add(1, Ordering::SeqCst) == 0 {
            Reply::status("503 Service Unavailable")
        } else {
            Reply::json("")
        }
    })
    .await;
    assert!(bounded(wait_ok(&server.base, Duration::from_millis(500))).await);
    assert_eq!(attempts.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn polling_sleeps_do_not_extend_the_budget() {
    let server = fake_server(|_| Reply::status("503 Service Unavailable")).await;
    assert!(!tokio::time::timeout(
        Duration::from_millis(80),
        wait_ok(&server.base, Duration::from_millis(20)),
    )
    .await
    .expect("readiness slept past its deadline"));

    let server = fake_server(|_| Reply::json("[]")).await;
    let api = Api::new(server.base.clone(), String::new());
    assert!(!tokio::time::timeout(
        Duration::from_millis(80),
        api.wait_quiet(Duration::from_millis(20), 2),
    )
    .await
    .expect("quiescence slept past its deadline")
    .unwrap());
}

async fn quiet_stall(inbox: bool, body: bool) {
    let server = fake_server(move |path| {
        if inbox && path == "/api/v1/agents" {
            Reply::json(r#"[{"id":"live","status":"idle"}]"#)
        } else if body {
            Reply::stalled_body()
        } else {
            Reply::held_headers()
        }
    })
    .await;
    let api = Api::new(server.base.clone(), String::new());
    assert!(!bounded(api.wait_quiet(BUDGET, 1)).await.unwrap());
}

#[tokio::test]
async fn quiescence_bounds_agent_headers() {
    quiet_stall(false, false).await;
}

#[tokio::test]
async fn quiescence_bounds_agent_body() {
    quiet_stall(false, true).await;
}

#[tokio::test]
async fn quiescence_bounds_inbox_headers() {
    quiet_stall(true, false).await;
}

#[tokio::test]
async fn quiescence_bounds_inbox_body() {
    quiet_stall(true, true).await;
}

#[tokio::test]
async fn quiescence_shares_one_budget_across_requests() {
    let server = fake_server(|path| {
        let body = if path == "/api/v1/agents" {
            r#"[{"id":"one","status":"idle"},{"id":"two","status":"idle"}]"#
        } else {
            "[]"
        };
        Reply::json(body).delayed(Duration::from_millis(100))
    })
    .await;
    let api = Api::new(server.base.clone(), String::new());
    assert!(!bounded(api.wait_quiet(BUDGET, 1)).await.unwrap());
}

#[tokio::test]
async fn quiescence_preserves_stability_pending_and_errored_rules() {
    let polls = Arc::new(AtomicUsize::new(0));
    let inboxes = Arc::new(AtomicUsize::new(0));
    let seen = polls.clone();
    let checked = inboxes.clone();
    let server = fake_server(move |path| match path {
        "/api/v1/agents" => {
            let status = if seen.fetch_add(1, Ordering::SeqCst) == 1 {
                "executing"
            } else {
                "idle"
            };
            Reply::json(&format!(
                r#"[{{"id":"live","status":"{status}"}},{{"id":"gone","status":"idle"}},{{"id":"error","status":"errored"}}]"#
            ))
        }
        "/api/v1/agents/live/inbox" => {
            checked.fetch_add(1, Ordering::SeqCst);
            Reply::json(if seen.load(Ordering::SeqCst) == 3 {
                "[{}]"
            } else {
                "[]"
            })
        }
        "/api/v1/agents/gone/inbox" => Reply::status("404 Not Found"),
        _ => panic!("unexpected request {path}"),
    })
    .await;
    let api = Api::new(server.base.clone(), String::new());
    assert!(api.wait_quiet(Duration::from_secs(2), 2).await.unwrap());
    assert_eq!(polls.load(Ordering::SeqCst), 5);
    assert_eq!(inboxes.load(Ordering::SeqCst), 4);
}

#[tokio::test]
async fn quiescence_preserves_http_and_body_errors() {
    for reply in [Reply::status("500 Internal Server Error"), Reply::json("{")] {
        let wire = reply.wire;
        let server = fake_server(move |_| Reply {
            wire: wire.clone(),
            ..Reply::json("")
        })
        .await;
        let api = Api::new(server.base.clone(), String::new());
        assert!(bounded(api.wait_quiet(BUDGET, 1)).await.is_err());
    }
}

fn watch_args(flags: &[(&str, &str)]) -> Args {
    Args {
        cmd: "watch".into(),
        positional: Vec::new(),
        flags: std::iter::once(("--timeout", "1"))
            .chain(flags.iter().copied())
            .map(|(k, v)| (k.to_string(), Some(v.to_string())))
            .collect(),
    }
}

async fn watch(server: &Server, flags: &[(&str, &str)]) -> Result<()> {
    let api = Api::new(server.base.clone(), String::new());
    tokio::time::timeout(
        Duration::from_millis(1500),
        cmd_watch(&watch_args(flags), &api),
    )
    .await
    .expect("watch exceeded its 1s budget and scheduling allowance")
}

#[tokio::test]
async fn held_sse_headers_preserve_bare_timeout_success() {
    let server = fake_server(|_| Reply::held_headers()).await;
    watch(&server, &[]).await.unwrap();
}

#[tokio::test]
async fn held_sse_headers_preserve_count_timeout_verdict() {
    let server = fake_server(|_| Reply::held_headers()).await;
    let err = watch(&server, &[("-n", "1")]).await.unwrap_err();
    assert_eq!(err.to_string(), "timed out after 1s with 0/1 event(s)");
}

#[tokio::test]
async fn held_sse_headers_preserve_quiet_timeout_verdict() {
    let server = fake_server(|_| Reply::held_headers()).await;
    let err = watch(&server, &[("--until", "quiet")]).await.unwrap_err();
    assert_eq!(
        err.to_string(),
        "timed out after 1s; the canvas never went quiet"
    );
}

#[tokio::test]
async fn established_sse_stalled_body_still_times_out() {
    let server = fake_server(|_| Reply::sse("event: agent.spawned\ndata: {")).await;
    let err = watch(&server, &[("-n", "1")]).await.unwrap_err();
    assert_eq!(err.to_string(), "timed out after 1s with 0/1 event(s)");
}

async fn say(server: &Server) -> std::process::Output {
    let dir = tempfile::tempdir().unwrap();
    let port: u16 = server.base.rsplit(':').next().unwrap().parse().unwrap();
    std::fs::write(
        dir.path().join("harness.json"),
        json!({
            "dir": dir.path(),
            "api_port": port,
            "mock_port": port,
            "saturn_pid": std::process::id(),
            "mock_pid": std::process::id(),
            "cookie": "test",
        })
        .to_string(),
    )
    .unwrap();
    // Cargo builds the CLI alongside the harness integration tests.
    let bin = std::env::current_exe()
        .unwrap()
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join(format!("saturnctl{}", std::env::consts::EXE_SUFFIX));
    let mut command = tokio::process::Command::new(bin);
    command
        .kill_on_drop(true)
        .args([
            "say",
            "live",
            "hello",
            "--timeout",
            "1",
            "--settle",
            "1",
            "--dir",
        ])
        .arg(dir.path());
    tokio::time::timeout(Duration::from_millis(1500), command.output())
        .await
        .expect("say exceeded its 1s quiet budget and scheduling allowance")
        .expect("running saturnctl (build the CLI before running only its unit tests)")
}

#[tokio::test]
async fn say_timeout_never_fetches_an_unbounded_reporting_snapshot() {
    for have_snapshot in [false, true] {
        let reads = Arc::new(AtomicUsize::new(0));
        let inboxes = Arc::new(AtomicUsize::new(0));
        let seen = reads.clone();
        let posted = inboxes.clone();
        let server = fake_server(move |path| match path {
            "/api/v1/agents" => {
                let n = seen.fetch_add(1, Ordering::SeqCst);
                if n == 0 || (n == 1 && have_snapshot) {
                    Reply::json(r#"[{"id":"live","title":"Snapshot","status":"idle"}]"#)
                } else {
                    Reply::held_headers()
                }
            }
            "/api/v1/agents/live/inbox" => {
                if posted.fetch_add(1, Ordering::SeqCst) == 0 {
                    Reply::json("{}")
                } else {
                    Reply::stalled_body()
                }
            }
            _ => panic!("unexpected request {path}"),
        })
        .await;
        let out = say(&server).await;
        assert_eq!(out.status.code(), Some(1));
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(stdout.contains("TIMEOUT after 1s"), "{stdout}");
        if have_snapshot {
            assert!(stdout.contains("Snapshot"), "{stdout}");
        } else {
            assert!(stdout.contains("could not confirm quiet"), "{stdout}");
            assert!(stdout.contains("no agent state received"), "{stdout}");
            assert!(!stdout.contains("canvas still busy"), "{stdout}");
            assert!(!stdout.contains("no agents"), "{stdout}");
        }
        assert_eq!(reads.load(Ordering::SeqCst), 2);
        assert_eq!(
            inboxes.load(Ordering::SeqCst),
            if have_snapshot { 2 } else { 1 }
        );
    }
}

#[tokio::test]
async fn say_uses_the_settled_snapshot_for_rendering_and_errored_detection() {
    for errored in [false, true] {
        let reads = Arc::new(AtomicUsize::new(0));
        let seen = reads.clone();
        let server = fake_server(move |path| match path {
            "/api/v1/agents" => {
                let n = seen.fetch_add(1, Ordering::SeqCst);
                if n < 2 {
                    let status = if errored { "errored" } else { "idle" };
                    Reply::json(&format!(
                        r#"[{{"id":"live","title":"Settled","status":"{status}"}}]"#
                    ))
                } else {
                    Reply::held_headers()
                }
            }
            "/api/v1/agents/live/inbox" => Reply::json("[]"),
            _ => panic!("unexpected request {path}"),
        })
        .await;
        let out = say(&server).await;
        let stdout = String::from_utf8_lossy(&out.stdout);
        let diagnostic = || {
            let clip =
                |bytes: &[u8]| String::from_utf8_lossy(&bytes[..bytes.len().min(512)]).into_owned();
            format!(
                "errored={errored} exit={} reads={} stdout({})={:?} stderr({})={:?}",
                out.status,
                reads.load(Ordering::SeqCst),
                out.stdout.len(),
                clip(&out.stdout),
                out.stderr.len(),
                clip(&out.stderr),
            )
        };
        assert_eq!(
            out.status.code(),
            Some(if errored { 1 } else { 0 }),
            "{}",
            diagnostic(),
        );
        assert!(stdout.contains("Settled"), "{}", diagnostic());
        assert_eq!(stdout.contains("agent(s) errored"), errored, "{stdout}");
        assert!(!stdout.contains("TIMEOUT"), "{stdout}");
        assert_eq!(reads.load(Ordering::SeqCst), 2);
    }
}

const EVENT: &str = "event: agent.spawned\ndata: {\"id\":\"one\",\"title\":\"T\"}\n\n";

#[tokio::test]
async fn sse_handshake_and_stream_share_one_deadline() {
    let server = fake_server(|_| Reply::sse(EVENT).delayed(Duration::from_millis(700))).await;
    let err = watch(&server, &[("-n", "2")]).await.unwrap_err();
    assert_eq!(err.to_string(), "timed out after 1s with 1/2 event(s)");
}

#[tokio::test]
async fn a_delayed_sse_handshake_can_still_reach_its_goal() {
    let server = fake_server(|_| Reply::sse(EVENT).delayed(Duration::from_millis(100))).await;
    watch(&server, &[("-n", "1")]).await.unwrap();
}
