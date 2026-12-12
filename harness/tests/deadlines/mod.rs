use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
mod fixture;
use fixture::{fake_server, Reply, Server};
impl Reply {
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
    for reply in [
        Reply::status("500 Internal Server Error"),
        Reply::json("{"),
        Reply::json(""),
        Reply::json("null"),
        Reply::json(r#"{"agents":[]}"#),
        // Only send the partial wire data, then close the socket.
        Reply::stalled_body(),
    ] {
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

#[tokio::test]
async fn malformed_agent_rows_cannot_confirm_quiet() {
    for agents in [
        r#"[{"status":"idle"}]"#,
        r#"[{"id":"one"}]"#,
        r#"[{"id":"one","status":"unknown"}]"#,
    ] {
        let server = fake_server(move |path| {
            Reply::json(if path == "/api/v1/agents" {
                agents
            } else {
                "[]"
            })
        })
        .await;
        let api = Api::new(server.base.clone(), String::new());
        assert!(bounded(api.wait_quiet(BUDGET, 1)).await.is_err());
    }
}

#[tokio::test]
async fn agent_resolution_prefers_full_id_then_title_then_unique_prefix() {
    let server = fake_server(|_| {
        Reply::json(
            r#"[
        {"id":"alpha","title":"beta"},
        {"id":"beta","title":"al"},
        {"id":"alpaca","title":"duplicate"},
        {"id":"bravo","title":"duplicate"}
    ]"#,
        )
    })
    .await;
    let api = Api::new(server.base.clone(), String::new());
    assert_eq!(api.resolve_agent("beta").await.unwrap(), "beta");
    assert_eq!(api.resolve_agent("al").await.unwrap(), "beta");
    assert_eq!(api.resolve_agent("bra").await.unwrap(), "bravo");
    for ambiguous in ["duplicate", "alp"] {
        assert!(api.resolve_agent(ambiguous).await.is_err());
    }
}
