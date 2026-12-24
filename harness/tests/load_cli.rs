//! Runs the real `saturnctl load` binary and the real mock provider against a
//! fake runtime that enforces the runtime's cookie and origin gates, scopes its
//! event streams and turns each inbox message into a tool loop.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::convert::Infallible;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::{Path, Request, State};
use axum::http::{header, Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::sse::{Event, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::serve::ListenerExt;
use axum::{Json, Router};
use futures::stream::{self, Stream, StreamExt};
use saturn_harness::mock::{router, MockState, Pace};
use saturn_harness::script::Script;
use serde_json::{json, Value};
use tokio::sync::broadcast;

const TOKEN: &str = "0123456789abcdef0123456789abcdef";
const IDENTITY: &str = "saturn_user=u1";
const OPERATOR: &str = "saturn_operator=signed";
const COOKIE_ATTRIBUTES: &str = "; HttpOnly; Path=/";

/// How the fake runtime misbehaves.
#[derive(Default)]
struct Faults {
    /// Events each SSE connection delivers before the runtime ends it.
    stream_len: Option<usize>,
    /// Events each SSE connection delivers before one lag reset.
    lag_after: Option<usize>,
    /// Agents created before the rest are refused.
    agent_cap: Option<usize>,
    /// Requests whose path ends with this never get an answer.
    hangs: Option<&'static str>,
}

struct Runtime {
    base: String,
    mock: String,
    faults: Faults,
    events: broadcast::Sender<(&'static str, Value)>,
    /// Revision and agents of each SSE connection.
    subscriptions: Mutex<Vec<(u64, HashSet<String>)>>,
    /// `METHOD path` of every request past the gate.
    requests: Mutex<Vec<String>>,
    /// Agent id (its title) to status and transcript; terminated ones stay.
    agents: Mutex<BTreeMap<String, (&'static str, Vec<Value>)>>,
}

impl Runtime {
    fn emit(&self, name: &'static str, data: Value) {
        let _ = self.events.send((name, data));
    }

    fn set_status(&self, id: &str, status: &'static str) {
        let mut agents = self.agents.lock().unwrap();
        let current = &mut agents.get_mut(id).unwrap().0;
        if *current == "terminated" {
            return;
        }
        *current = status;
        let data = json!({ "id": id, "status": status });
        self.emit("agent.status_changed", data);
    }

    fn append(&self, id: &str, message: Value) -> Vec<Value> {
        let mut agents = self.agents.lock().unwrap();
        let transcript = &mut agents.get_mut(id).unwrap().1;
        transcript.push(message);
        transcript.clone()
    }

    fn count(&self, request: &str) -> usize {
        let requests = self.requests.lock().unwrap();
        requests.iter().filter(|seen| *seen == request).count()
    }

    /// One turn: streams rounds from the mock until it stops calling tools.
    async fn turn(self: Arc<Self>, id: String, mut messages: Vec<Value>) {
        self.set_status(&id, "executing");
        loop {
            let system = format!("You are '{id}', an agent on a Saturn canvas.");
            messages.insert(0, json!({ "role": "system", "content": system }));
            let body = json!({ "model": "mock", "stream": true, "messages": messages });
            let url = format!("{}/v1/chat/completions", self.mock);
            let request = reqwest::Client::new().post(url).json(&body);
            let response = request.send().await.unwrap();
            if !response.status().is_success() {
                return self.set_status(&id, "errored");
            }
            let reply = response.text().await.unwrap();
            let frames = reply.lines().filter_map(|l| l.strip_prefix("data: "));
            let mut calls = Vec::new();
            for frame in frames.filter_map(|f| serde_json::from_str::<Value>(f).ok()) {
                let delta = &frame["choices"][0]["delta"];
                if let Some(content) = delta["content"].as_str() {
                    let chunk = json!({ "agent_id": id, "content": content });
                    self.emit("agent.stream_chunk", chunk);
                }
                calls.extend(
                    delta["tool_calls"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .cloned(),
                );
            }
            self.emit("agent.stream_end", json!({ "agent_id": id }));
            let done = calls.is_empty();
            self.append(&id, json!({ "role": "assistant", "tool_calls": calls }));
            if done {
                return self.set_status(&id, "idle");
            }
            messages = self.append(&id, json!({ "role": "tool", "content": "out" }));
        }
    }
}

/// The runtime's checks: a mutation names its own origin, and everything past
/// login needs the identity and operator cookies.
fn allowed(runtime: &Runtime, request: &Request) -> bool {
    let header = |name| request.headers().get(name).and_then(|v| v.to_str().ok());
    let same_origin = match header(header::ORIGIN) {
        Some(origin) => origin == runtime.base,
        None => request.method() == Method::GET,
    };
    let needed: &[&str] = match request.uri().path() {
        "/health" | "/api/v1/login" => &[],
        "/api/v1/operator/session" => &[IDENTITY],
        _ => &[IDENTITY, OPERATOR],
    };
    let sent: Vec<_> = header(header::COOKIE).unwrap_or("").split("; ").collect();
    same_origin && needed.iter().all(|cookie| sent.contains(cookie))
}

async fn gate(State(runtime): State<Arc<Runtime>>, request: Request, next: Next) -> Response {
    if !allowed(&runtime, &request) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let path = request.uri().path();
    let line = format!("{} {path}", request.method());
    runtime.requests.lock().unwrap().push(line);
    if runtime.faults.hangs.is_some_and(|end| path.ends_with(end)) {
        std::future::pending::<()>().await;
    }
    next.run(request).await
}

async fn operator_session(Json(body): Json<Value>) -> Response {
    if body["token"] != TOKEN {
        return StatusCode::FORBIDDEN.into_response();
    }
    let cookie = format!("{OPERATOR}{COOKIE_ATTRIBUTES}");
    (StatusCode::NO_CONTENT, [(header::SET_COOKIE, cookie)]).into_response()
}

async fn create(State(runtime): State<Arc<Runtime>>, Json(body): Json<Value>) -> Response {
    let title = body["title"].as_str().unwrap().to_string();
    let mut agents = runtime.agents.lock().unwrap();
    if runtime
        .faults
        .agent_cap
        .is_some_and(|cap| agents.len() >= cap)
    {
        return StatusCode::TOO_MANY_REQUESTS.into_response();
    }
    agents.insert(title.clone(), ("idle", Vec::new()));
    let agent = json!({ "id": title, "title": title, "status": "idle" });
    (StatusCode::CREATED, Json(agent)).into_response()
}

fn nodes(runtime: &Runtime) -> Vec<Value> {
    let agents = runtime.agents.lock().unwrap();
    let live = agents.iter().filter(|(_, agent)| agent.0 != "terminated");
    live.map(|(id, agent)| json!({ "id": id, "title": id, "status": agent.0 }))
        .collect()
}

async fn inbox(
    State(runtime): State<Arc<Runtime>>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    runtime.emit("message.sent", json!({ "id": "m", "to": id }));
    let message = json!({ "role": "user", "content": body["payload"] });
    let messages = runtime.append(&id, message);
    tokio::spawn(runtime.clone().turn(id, messages));
    (StatusCode::CREATED, Json(json!({ "id": "m" }))).into_response()
}

async fn terminate(State(runtime): State<Arc<Runtime>>, Path(id): Path<String>) -> Json<Value> {
    runtime.set_status(&id, "terminated");
    Json(json!({ "terminated": true }))
}

fn reset(connection: usize, reason: &str) -> (&'static str, Value) {
    let id = connection.to_string();
    let data = json!({ "type": "stream_reset", "connection_id": id, "reason": reason });
    ("stream.reset", data)
}

async fn events(
    State(runtime): State<Arc<Runtime>>,
) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    let (rx, len) = (runtime.events.subscribe(), runtime.faults.stream_len);
    let mut subscriptions = runtime.subscriptions.lock().unwrap();
    let id = subscriptions.len();
    subscriptions.push(Default::default());
    drop(subscriptions);
    let state = (rx, runtime, 0);
    let events = stream::unfold(state, move |(mut rx, runtime, sent)| async move {
        let frame = if runtime.faults.lag_after == Some(sent) {
            runtime.subscriptions.lock().unwrap()[id].1.clear();
            reset(id, "lagged")
        } else {
            loop {
                let (name, data) = rx.recv().await.ok()?;
                let chunk = name.starts_with("agent.stream_");
                let agent = data["agent_id"].as_str().unwrap_or_default();
                if !chunk || runtime.subscriptions.lock().unwrap()[id].1.contains(agent) {
                    break (name, data);
                }
            }
        };
        Some((frame, (rx, runtime, sent + 1)))
    });
    let events =
        stream::iter([reset(id, "connected")]).chain(events.take(len.unwrap_or(usize::MAX)));
    Sse::new(events.map(|(name, data)| Ok(Event::default().event(name).json_data(data).unwrap())))
}

async fn subscribe(State(runtime): State<Arc<Runtime>>, Json(body): Json<Value>) -> Response {
    let connection: usize = body["connection_id"].as_str().unwrap().parse().unwrap();
    let agents: HashSet<String> = serde_json::from_value(body["agent_ids"].clone()).unwrap();
    let revision = body["revision"].as_u64().unwrap();
    let held = &mut runtime.subscriptions.lock().unwrap()[connection];
    if agents.len() > 16 {
        return StatusCode::BAD_REQUEST.into_response();
    }
    if revision <= held.0 {
        return StatusCode::CONFLICT.into_response();
    }
    *held = (revision, agents.clone());
    Json(json!({ "agent_ids": agents })).into_response()
}

async fn listen(app: impl FnOnce(String) -> Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let app = app(base.clone());
    let listener = listener.tap_io(|socket| socket.set_nodelay(true).unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await });
    base
}

async fn fake_runtime(mock: String, faults: Faults) -> Arc<Runtime> {
    let mut started = None;
    listen(|base| {
        let runtime = Arc::new(Runtime {
            base,
            mock,
            faults,
            events: broadcast::channel(4096).0,
            subscriptions: Mutex::default(),
            requests: Mutex::default(),
            agents: Mutex::default(),
        });
        started = Some(runtime.clone());
        let login = [(header::SET_COOKIE, format!("{IDENTITY}{COOKIE_ATTRIBUTES}"))];
        let graph = |State(runtime): State<Arc<Runtime>>| async move {
            Json(json!({ "nodes": nodes(&runtime), "edges": [] }))
        };
        let list = |State(runtime): State<Arc<Runtime>>| async move { Json(nodes(&runtime)) };
        Router::new()
            .route("/health", get(|| async { "ok" }))
            .route("/api/v1/login", post(|| async { (login, "{}") }))
            .route("/api/v1/operator/session", post(operator_session))
            .route("/api/v1/agents", get(list).post(create))
            .route(
                "/api/v1/agents/{id}/inbox",
                get(|| async { "[]" }).post(inbox),
            )
            .route("/api/v1/agents/{id}/terminate", post(terminate))
            .route("/api/v1/events", get(events))
            .route("/api/v1/events/subscriptions", put(subscribe))
            .route("/api/v1/graph", get(graph))
            .layer(middleware::from_fn_with_state(runtime.clone(), gate))
            .with_state(runtime)
    })
    .await;
    started.unwrap()
}

const SCRIPT: &str = include_str!("../scripts/load.toml");
const PACED: Pace = Pace {
    ttfb: Duration::ZERO,
    per_frame: Duration::from_millis(1),
    delta_tokens: Some(40),
};
const STALLED: Pace = Pace {
    ttfb: Duration::from_secs(600),
    ..PACED
};
const REFUSING: &str = "[default]\nstatus = 401";

async fn mock(script: &str, pace: Pace) -> String {
    let mut state = MockState::new(Script::parse(script).unwrap(), None).unwrap();
    state.pace = pace;
    listen(|_| router(Arc::new(state))).await
}

/// `saturnctl load` with `args`, its secrets file holding `token`.
async fn load(runtime: &Runtime, token: &str, args: &[&str]) -> std::process::Output {
    let dir = tempfile::tempdir().unwrap();
    let secrets = dir.path().join("secrets.env");
    let body = format!("SATURN_SESSION__SECRET=s\nSATURN_SELFHOST__OPERATOR_TOKEN={token}\n");
    std::fs::write(&secrets, body).unwrap();
    let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_saturnctl"));
    command
        .args(["load", "--api", &runtime.base, "--mock", &runtime.mock])
        .arg("--secrets")
        .arg(&secrets)
        .args(args)
        .kill_on_drop(true);
    tokio::time::timeout(Duration::from_secs(60), command.output())
        .await
        .expect("load finished")
        .expect("running saturnctl")
}

#[tokio::test]
async fn load_reports_every_agents_turn_as_one_json_line() {
    let runtime = fake_runtime(mock(SCRIPT, PACED).await, Faults::default()).await;
    let pid = std::process::id().to_string();
    let args = [
        "--agents",
        "3",
        "--clients",
        "2",
        "--history-tokens",
        "6000",
        "--pid",
        &pid,
    ];
    let out = load(&runtime, TOKEN, &args).await;

    let stdout = String::from_utf8(out.stdout).unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stdout: {stdout}\nstderr: {stderr}");
    let report: Value = serde_json::from_str(&stdout).expect("exactly one JSON line");
    assert_eq!(stdout.lines().count(), 1);

    // Seven requests per agent: six tool rounds, then the answer.
    let samples: HashMap<&str, u64> = HashMap::from([
        ("dispatch_ms", 3),
        ("ttft_ms", 3),
        ("round_overhead_ms", 3 * 6),
        ("stream_lag_ms", 3 * 7),
        // 200 tokens in deltas of 40 leave four gaps per response.
        ("chunk_gap_ms", 3 * 7 * 4),
    ]);
    for (metric, n) in samples {
        assert_eq!(report[metric]["n"], n, "{metric}: {report}");
        assert!(report[metric]["p99"].is_f64(), "{metric}: {report}");
    }
    for zero in [
        "post_failed",
        "unfinished",
        "errored",
        "sse_disconnects",
        "sse_lags",
        "graph_failed",
        "health_failed",
        "compactions",
    ] {
        assert_eq!(report[zero], 0, "{zero}: {report}");
    }
    assert!(report["health_ms"]["n"].as_u64().unwrap() > 0, "{report}");
    if cfg!(target_os = "linux") {
        assert!(report["peak_rss_mib"].as_u64().unwrap() > 0, "{report}");
    }
    assert!(nodes(&runtime).is_empty(), "the run removes its agents");

    assert_eq!(runtime.count("GET /api/v1/events"), 2, "one per client");
    for (id, (_, transcript)) in runtime.agents.lock().unwrap().iter() {
        let posted = transcript.iter().filter(|m| m["role"] == "user");
        let posted: Vec<(&str, usize)> = posted
            .map(|m| {
                let mut words = m["content"].as_str().unwrap().split(' ');
                (words.next().unwrap(), words.count())
            })
            .collect();
        let expected = [("preload:", 5_000), ("preload:", 1_000), ("go", 0)];
        assert_eq!(posted, expected, "{id}");
    }
}

#[tokio::test]
async fn load_checks_the_token_and_the_mock_before_creating_agents() {
    for (token, expected) in [("wrong", "operator/session"), (TOKEN, "the mock")] {
        let runtime = fake_runtime("http://127.0.0.1:1".into(), Faults::default()).await;
        let out = load(&runtime, token, &[]).await;
        assert!(!out.status.success());
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains(expected), "{stderr}");
        assert_eq!(runtime.count("POST /api/v1/agents"), 0, "{expected}");
    }
}

#[tokio::test]
async fn each_client_subscribes_to_the_next_sixteen_agents() {
    let runtime = fake_runtime(mock(SCRIPT, PACED).await, Faults::default()).await;
    let out = load(&runtime, TOKEN, &["--agents", "18", "--clients", "2"]).await;
    assert!(out.status.success(), "{out:?}");
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["dispatch_ms"]["n"], 18, "{report}");
    assert_eq!(report["ttft_ms"]["n"], 16, "{report}");
    let subscriptions = runtime.subscriptions.lock().unwrap();
    let [(1, first), (1, second)] = &subscriptions[..] else {
        panic!("one subscription per client: {subscriptions:?}");
    };
    assert_eq!((first.len(), second.len()), (16, 16));
    assert_eq!(first.union(second).count(), 18, "every agent is watched");
}

#[tokio::test]
async fn a_lagging_client_subscribes_again_on_the_same_stream() {
    let faults = Faults {
        lag_after: Some(1),
        ..Faults::default()
    };
    let runtime = fake_runtime(mock(SCRIPT, PACED).await, faults).await;
    let out = load(&runtime, TOKEN, &["--agents", "2", "--clients", "1"]).await;
    assert!(out.status.success(), "{out:?}");
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["sse_lags"], 1, "{report}");
    assert_eq!(report["sse_disconnects"], 0, "{report}");
    assert_eq!(report["ttft_ms"]["n"], 2, "chunks resume: {report}");
    assert_eq!(runtime.subscriptions.lock().unwrap()[0].0, 2);
}

/// The graph and the mock, not the event stream, decide when the run is over.
#[tokio::test]
async fn load_counts_dropped_streams_and_still_finishes() {
    let faults = Faults {
        stream_len: Some(1),
        ..Faults::default()
    };
    let runtime = fake_runtime(mock(SCRIPT, Pace::default()).await, faults).await;
    let out = load(&runtime, TOKEN, &["--agents", "2", "--clients", "1"]).await;
    assert!(out.status.success(), "{out:?}");
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(report["sse_disconnects"].as_u64().unwrap() > 0, "{report}");
    assert_eq!(report["unfinished"], 0, "{report}");
    assert_eq!(report["round_overhead_ms"]["n"], 2 * 6, "{report}");
}

#[tokio::test]
async fn agents_that_do_not_finish_fail_the_run_after_its_report() {
    for (script, pace, hangs, field) in [
        (REFUSING, PACED, None, "errored"),
        (SCRIPT, STALLED, None, "unfinished"),
        (SCRIPT, PACED, Some("/graph"), "unfinished"),
        (SCRIPT, PACED, Some("/inbox"), "post_failed"),
    ] {
        let faults = Faults {
            hangs,
            ..Faults::default()
        };
        let runtime = fake_runtime(mock(script, pace).await, faults).await;
        let out = load(&runtime, TOKEN, &["--agents", "2", "--timeout", "2"]).await;
        assert!(!out.status.success(), "{field} {hangs:?}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("2 of 2 agent(s)"), "{stderr}");
        let report: Value = serde_json::from_slice(&out.stdout).unwrap();
        for count in ["errored", "unfinished", "post_failed"] {
            let expected = if count == field { 2 } else { 0 };
            assert_eq!(report[count], expected, "{count} {hangs:?}: {report}");
        }
        assert!(nodes(&runtime).is_empty(), "{field} {hangs:?}");
    }
}

#[tokio::test]
async fn a_failed_setup_prints_no_report_and_leaves_no_agents() {
    for (script, pace, agent_cap, expected) in [
        (SCRIPT, PACED, Some(1), "429"),
        (REFUSING, PACED, None, "errored while"),
        (SCRIPT, STALLED, None, "setup took over 2s"),
    ] {
        let faults = Faults {
            agent_cap,
            ..Faults::default()
        };
        let runtime = fake_runtime(mock(script, pace).await, faults).await;
        let args = ["--agents", "3", "--history-tokens", "10", "--timeout", "2"];
        let out = load(&runtime, TOKEN, &args).await;
        assert!(!out.status.success(), "{expected}");
        assert!(out.stdout.is_empty(), "{expected}: {out:?}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains(expected), "{stderr}");
        let created = runtime.agents.lock().unwrap().len();
        assert_eq!(created, agent_cap.unwrap_or(3));
        assert!(nodes(&runtime).is_empty(), "{expected}");
    }
}

#[tokio::test]
async fn load_names_a_pid_it_cannot_read() {
    let runtime = fake_runtime("http://127.0.0.1:1".into(), Faults::default()).await;
    let out = load(&runtime, TOKEN, &["--pid", "12\n34"]).await;
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("--pid must be one process"), "{stderr}");
}
