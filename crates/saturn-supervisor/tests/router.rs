//! The router against stub upstreams: what reaches a canvas, and how.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use axum::body::Body;
use axum::extract::ws::{Message, WebSocketUpgrade};
use axum::extract::Request;
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::Response;
use axum::routing::{any, get};
use axum::Router;
use futures::{SinkExt, StreamExt};
use http_body_util::BodyExt;
use hyper_util::client::legacy::Client as HyperClient;
use hyper_util::rt::TokioExecutor;
use saturn_supervisor::canvas::{Canvas, State, Table};
use saturn_supervisor::router::{router, Client, Routes};
use tokio::sync::watch;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

async fn serve(app: Router) -> u16 {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap();
    });
    port
}

/// Runtime stub: echoes what it was sent, streams one SSE event and then
/// stays open, and knows one session cookie.
fn api() -> Router {
    Router::new()
        .route(
            "/c/one/api/v1/canvas/access",
            get(|headers: HeaderMap| async move {
                let cookie = headers.get("cookie").and_then(|c| c.to_str().ok());
                let seen = headers.get("origin").is_some()
                    && headers.get("x-saturn-tailnet-proof").is_some();
                match (cookie, seen) {
                    (Some("session=member"), true) => StatusCode::NO_CONTENT,
                    (Some("session=member"), false) => StatusCode::BAD_REQUEST,
                    (Some(_), _) => StatusCode::FORBIDDEN,
                    (None, _) => StatusCode::UNAUTHORIZED,
                }
            }),
        )
        // The gate asks about membership, not about an operator.
        .route("/c/one/api/v1/me", get(|| async { StatusCode::OK }))
        .route(
            "/c/one/api/v1/events",
            get(|| async {
                let events =
                    futures::stream::once(async { Ok::<_, std::io::Error>("data: first\n\n") })
                        .chain(futures::stream::pending());
                (
                    [(header::CONTENT_TYPE, "text/event-stream")],
                    Body::from_stream(events),
                )
            }),
        )
        .route(
            "/c/one/api/v1/headers",
            get(|headers: HeaderMap| async move {
                let mut seen: Vec<String> = headers
                    .iter()
                    .map(|(name, value)| format!("{name}={}", value.to_str().unwrap()))
                    .collect();
                seen.sort();
                (
                    [
                        ("connection", "x-reply-hop"),
                        ("x-reply-hop", "1"),
                        ("keep-alive", "timeout=5"),
                        ("x-reply-kept", "1"),
                    ],
                    seen.join("\n"),
                )
            }),
        )
        .fallback(any(|request: Request| async move {
            let host = request
                .headers()
                .get("host")
                .unwrap()
                .to_str()
                .unwrap()
                .to_string();
            let uri = request.uri().to_string();
            let method = request.method().to_string();
            let body = request.into_body().collect().await.unwrap().to_bytes();
            format!(
                "{method} {uri} host={host} body={}",
                String::from_utf8_lossy(&body)
            )
        }))
}

fn viz() -> Router {
    Router::new().route(
        "/api/v1/ws",
        get(|upgrade: WebSocketUpgrade| async move {
            upgrade.on_upgrade(|mut socket| async move {
                while let Some(Ok(Message::Text(text))) = socket.recv().await {
                    let _ = socket
                        .send(Message::Text(format!("viz:{text}").into()))
                        .await;
                }
            })
        }),
    )
}

struct Store {
    path: PathBuf,
    db: rusqlite::Connection,
}

impl Store {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "supervisor-router-{}-{}.db",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let db = rusqlite::Connection::open(&path).unwrap();
        Self { path, db }
    }
}

impl Drop for Store {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

async fn stack() -> (u16, Table, Store, watch::Sender<bool>) {
    stack_with(api()).await
}

async fn stack_with(runtime: Router) -> (u16, Table, Store, watch::Sender<bool>) {
    let (api_port, viz_port) = (serve(runtime).await, serve(viz()).await);
    let (stop, stopped) = watch::channel(false);
    let store = Store::new();
    let table: Table = Arc::new(RwLock::new(BTreeMap::new()));
    let canvas = |state| Canvas {
        api_port,
        viz_port,
        state,
        restarts: 0,
        stopped: stopped.clone(),
        forwarding: Default::default(),
    };
    table
        .write()
        .unwrap()
        .insert("one".into(), canvas(State::Ready));
    table
        .write()
        .unwrap()
        .insert("slow".into(), canvas(State::Starting));
    table.write().unwrap().insert(
        "dead".into(),
        Canvas {
            stopped,
            forwarding: Default::default(),
            api_port: 1,
            viz_port: 1,
            state: State::Ready,
            restarts: 0,
        },
    );
    (
        serve(router(Routes {
            table: table.clone(),
            client: Client::default(),
            store: store.path.clone(),
        }))
        .await,
        table,
        store,
        stop,
    )
}

async fn call(
    port: u16,
    method: &str,
    path: &str,
    body: &'static str,
) -> Response<hyper::body::Incoming> {
    call_with(port, method, path, body, &[]).await
}

async fn call_with(
    port: u16,
    method: &str,
    path: &str,
    body: &'static str,
    headers: &[(&str, &str)],
) -> Response<hyper::body::Incoming> {
    let mut request = Request::builder()
        .method(method)
        .uri(format!("http://127.0.0.1:{port}{path}"))
        .header("host", "canvas.example:8443");
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let request = request.body(Body::from(body)).unwrap();
    HyperClient::builder(TokioExecutor::new())
        .set_host(false)
        .build_http()
        .request(request)
        .await
        .unwrap()
}

async fn text(response: Response<hyper::body::Incoming>) -> String {
    String::from_utf8(
        response
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec(),
    )
    .unwrap()
}

#[tokio::test]
async fn canvas_requests_keep_their_path_host_and_body() {
    let (port, _, _store, _stop) = stack().await;
    let response = call(port, "POST", "/c/one/api/v1/agents?x=1&y=%2F", "payload").await;
    assert_eq!(response.status(), 200);
    assert_eq!(
        text(response).await,
        "POST /c/one/api/v1/agents?x=1&y=%2F host=canvas.example:8443 body=payload"
    );
    let response = call(port, "GET", "/c/one/webhooks/token", "").await;
    assert_eq!(
        text(response).await,
        "GET /c/one/webhooks/token host=canvas.example:8443 body="
    );
}

/// The supervisor is a loopback hop behind Caddy, which has already replaced
/// or dropped whatever forwarding headers the caller sent. It forwards those
/// end-to-end headers exactly as Caddy set them and adds none of its own, so a
/// canvas runtime sees what the default runtime sees; only per-hop headers
/// stop here, in both directions.
#[tokio::test]
async fn hop_headers_stop_and_forwarding_headers_pass_unchanged() {
    let (port, _, _store, _stop) = stack().await;
    let response = call_with(
        port,
        "GET",
        "/c/one/api/v1/headers",
        "",
        &[
            ("connection", "keep-alive, x-request-hop"),
            ("x-request-hop", "1"),
            ("keep-alive", "timeout=5"),
            ("te", "trailers"),
            ("upgrade", "h2c"),
            ("proxy-authorization", "Basic c2VjcmV0"),
            ("x-forwarded-for", "203.0.113.7"),
            ("x-forwarded-proto", "https"),
            ("x-saturn-tailnet-proof", "proof"),
            ("cookie", "session=member"),
        ],
    )
    .await;
    assert_eq!(response.status(), 200);
    let headers = response.headers().clone();
    assert_eq!(
        text(response).await,
        "cookie=session=member\n\
         host=canvas.example:8443\n\
         x-forwarded-for=203.0.113.7\n\
         x-forwarded-proto=https\n\
         x-saturn-tailnet-proof=proof"
    );
    assert_eq!(headers["x-reply-kept"], "1");
    for name in ["x-reply-hop", "keep-alive", "upgrade"] {
        assert!(!headers.contains_key(name), "{name}");
    }
    assert!(headers
        .get("connection")
        .is_none_or(|value| value != "x-reply-hop"));
}

#[tokio::test]
async fn a_canvas_whose_runtime_is_gone_answers_at_once() {
    let (port, _, _store, _stop) = stack().await;
    for path in ["/c/dead/api/v1/me", "/c/dead/health", "/c/dead/api/v1/ws"] {
        let response = tokio::time::timeout(Duration::from_secs(5), call(port, "GET", path, ""))
            .await
            .unwrap_or_else(|_| panic!("{path} hung"));
        assert_eq!(response.status(), 503, "{path}");
        assert_eq!(response.headers()["retry-after"], "1");
        assert_eq!(text(response).await, r#"{"error":"canvas_not_ready"}"#);
    }
}

#[tokio::test]
async fn unknown_unready_and_default_never_reach_a_runtime() {
    let (port, table, _store, _stop) = stack().await;
    for path in ["/c/nope/api/v1/me", "/c/nope/api/v1/ws", "/c/nope"] {
        let response = call(port, "GET", path, "").await;
        assert_eq!(response.status(), 404, "{path}");
        assert_eq!(text(response).await, r#"{"error":"unknown_canvas"}"#);
    }
    for path in ["/", "/api/v1/me", "/c/", "/c/a.b/health", "/cx/one/health"] {
        assert_eq!(call(port, "GET", path, "").await.status(), 404, "{path}");
    }
    for path in ["/c/slow/health", "/c/slow/api/v1/ws", "/c/dead/health"] {
        let response = call(port, "GET", path, "").await;
        assert_eq!(response.status(), 503, "{path}");
        assert_eq!(response.headers()["retry-after"], "1");
    }
    for (path, location) in [
        ("/c/default/api/v1/me?a=b", "/api/v1/me?a=b"),
        ("/c/default", "/"),
        ("/c/default/", "/"),
        ("/c/default//evil.example/x", "/evil.example/x"),
    ] {
        let response = call(port, "POST", path, "").await;
        assert_eq!(response.status(), 308, "{path}");
        assert_eq!(response.headers()["location"], location);
    }
    table.write().unwrap().remove("one");
    assert_eq!(call(port, "GET", "/c/one/health", "").await.status(), 404);
}

#[tokio::test]
async fn sse_event_arrives_while_the_stream_stays_open() {
    let (port, _, _store, _stop) = stack().await;
    let response = call(port, "GET", "/c/one/api/v1/events", "").await;
    assert_eq!(response.headers()["content-type"], "text/event-stream");
    let mut body = response.into_body();
    let frame = tokio::time::timeout(Duration::from_secs(5), body.frame())
        .await
        .expect("first event is not buffered");
    assert_eq!(
        frame.unwrap().unwrap().into_data().unwrap(),
        "data: first\n\n"
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(200), body.frame())
            .await
            .is_err(),
        "stream ended"
    );
}

fn socket(
    port: u16,
    canvas: &str,
    cookie: &str,
) -> tokio_tungstenite::tungstenite::handshake::client::Request {
    let mut request = format!("ws://127.0.0.1:{port}/c/{canvas}/api/v1/ws")
        .into_client_request()
        .unwrap();
    let headers = request.headers_mut();
    if !cookie.is_empty() {
        headers.insert("cookie", cookie.parse().unwrap());
    }
    headers.insert("origin", "http://canvas.example".parse().unwrap());
    headers.insert("x-saturn-tailnet-proof", "proof".parse().unwrap());
    request
}

#[tokio::test]
async fn viz_socket_opens_only_for_a_caller_the_runtime_accepts() {
    let (port, _, _store, _stop) = stack().await;
    let (mut ws, _) = tokio_tungstenite::connect_async(socket(port, "one", "session=member"))
        .await
        .unwrap();
    ws.send("hello".into()).await.unwrap();
    assert_eq!(
        ws.next().await.unwrap().unwrap().into_text().unwrap(),
        "viz:hello"
    );
    ws.send("again".into()).await.unwrap();
    assert_eq!(
        ws.next().await.unwrap().unwrap().into_text().unwrap(),
        "viz:again"
    );

    // The runtime's refusal is the router's answer: 403 for a non-member, 401 without a login.
    for (cookie, status) in [("session=stranger", 403), ("", 401)] {
        match tokio_tungstenite::connect_async(socket(port, "one", cookie)).await {
            Err(tokio_tungstenite::tungstenite::Error::Http(response)) => {
                assert_eq!(response.status(), status)
            }
            other => panic!("non-member upgrade was not refused: {other:?}"),
        }
    }
    // The gate forwards the caller's own headers, nothing invented.
    let mut bare = socket(port, "one", "session=member");
    bare.headers_mut().remove("x-saturn-tailnet-proof");
    match tokio_tungstenite::connect_async(bare).await {
        Err(tokio_tungstenite::tungstenite::Error::Http(response)) => {
            assert_eq!(response.status(), 400)
        }
        other => panic!("{other:?}"),
    }
}

/// A runtime that accepts the connection and then never answers.
#[tokio::test]
async fn a_runtime_that_hangs_does_not_hold_the_gate_or_a_health_poll() {
    let hung =
        serve(Router::new().fallback(any(|| async { std::future::pending::<StatusCode>().await })))
            .await;
    let client = Client::with_answer_timeout(Duration::from_millis(300));
    let viz_port = serve(viz()).await;
    let (_stop, stopped) = watch::channel(false);
    let store = Store::new();
    let table: Table = Arc::new(RwLock::new(BTreeMap::new()));
    table.write().unwrap().insert(
        "one".into(),
        Canvas {
            stopped,
            forwarding: Default::default(),
            api_port: hung,
            viz_port,
            state: State::Ready,
            restarts: 0,
        },
    );
    let port = serve(router(Routes {
        table,
        client: client.clone(),
        store: store.path.clone(),
    }))
    .await;

    let began = std::time::Instant::now();
    assert_eq!(client.status(hung, "/health").await, None);
    match tokio::time::timeout(
        Duration::from_secs(5),
        tokio_tungstenite::connect_async(socket(port, "one", "session=member")),
    )
    .await
    .expect("the socket gate waited on a hung runtime")
    {
        Err(tokio_tungstenite::tungstenite::Error::Http(response)) => {
            assert_eq!(response.status(), 503);
            assert_eq!(response.headers()["retry-after"], "1");
        }
        other => panic!("a hung gate opened the socket: {other:?}"),
    }
    let elapsed = began.elapsed();
    assert!(
        elapsed >= Duration::from_millis(600) && elapsed < Duration::from_secs(4),
        "{elapsed:?}"
    );
}

#[tokio::test]
async fn status_lists_canvases_for_loopback() {
    let (port, _, _store, _stop) = stack().await;
    let status: serde_json::Value =
        serde_json::from_str(&text(call(port, "GET", "/internal/status", "").await).await).unwrap();
    let ids: Vec<_> = status
        .as_array()
        .unwrap()
        .iter()
        .map(|c| (c["id"].as_str().unwrap(), c["state"].as_str().unwrap()))
        .collect();
    assert_eq!(
        ids,
        [("dead", "ready"), ("one", "ready"), ("slow", "starting")]
    );
    assert!(
        status[1]["api_port"].is_u64()
            && status[1]["viz_port"].is_u64()
            && status[1]["restarts"] == 0
    );
}

fn retire(store: &Store) {
    store
        .db
        .execute_batch(
            "CREATE TABLE retired_canvases (id TEXT PRIMARY KEY, retired_at INTEGER NOT NULL,
          retired_by TEXT NOT NULL, quarantined_at INTEGER);
         INSERT INTO retired_canvases VALUES ('one', 1, 'owner', NULL);",
        )
        .unwrap();
}

#[tokio::test]
async fn retired_canvas_is_gone_before_the_process_poll_and_after_eviction() {
    let (port, table, store, _stop) = stack().await;
    retire(&store);
    assert_eq!(table.read().unwrap()["one"].state, State::Ready);
    let retired_error = r#"{"code":"canvas_retired","error":"canvas_retired"}"#;
    for path in [
        "/c/one",
        "/c/one/health",
        "/c/one/api/v1/events",
        "/c/one/api/v1/ws",
        "/c/one/webhooks/token",
    ] {
        let response = call(port, "POST", path, "").await;
        assert_eq!(response.status(), StatusCode::GONE, "{path}");
        assert_eq!(text(response).await, retired_error, "{path}");
    }
    table.write().unwrap().remove("one");
    store
        .db
        .execute("UPDATE retired_canvases SET quarantined_at = 2", [])
        .unwrap();
    let response = call(port, "GET", "/c/one/health", "").await;
    assert_eq!(response.status(), StatusCode::GONE);
    assert_eq!(text(response).await, retired_error);
    assert_eq!(call(port, "GET", "/c/slow/health", "").await.status(), 503);
    assert_eq!(
        call(port, "GET", "/c/default/health", "").await.status(),
        308
    );
}

#[tokio::test]
async fn unreadable_retirement_schema_does_not_forward() {
    let (port, _, store, _stop) = stack().await;
    store
        .db
        .execute("CREATE TABLE retired_canvases(wrong_column TEXT)", [])
        .unwrap();
    assert_eq!(call(port, "GET", "/c/one/health", "").await.status(), 503);
    assert_eq!(
        call(port, "GET", "/c/default/health", "").await.status(),
        308
    );
}

#[tokio::test]
async fn retirement_while_waiting_for_socket_gate_cannot_reach_viz() {
    let gate = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let runtime = Router::new().route(
        "/c/one/api/v1/canvas/access",
        get({
            let (gate, release) = (gate.clone(), release.clone());
            move || async move {
                gate.notify_one();
                release.notified().await;
                StatusCode::NO_CONTENT
            }
        }),
    );
    let (port, _, store, _stop) = stack_with(runtime).await;
    let connect = tokio::spawn(tokio_tungstenite::connect_async(socket(
        port,
        "one",
        "session=member",
    )));
    tokio::time::timeout(Duration::from_secs(5), gate.notified())
        .await
        .unwrap();
    retire(&store);
    release.notify_one();
    match tokio::time::timeout(Duration::from_secs(5), connect)
        .await
        .unwrap()
        .unwrap()
    {
        Err(tokio_tungstenite::tungstenite::Error::Http(response)) => {
            assert_eq!(response.status(), 410)
        }
        other => panic!("retired socket gate reached viz: {other:?}"),
    }
}

#[tokio::test]
async fn stop_closes_existing_event_stream_and_websocket_with_upstreams_still_live() {
    let (port, _, store, stop) = stack().await;
    let mut sse = call(port, "GET", "/c/one/api/v1/events", "")
        .await
        .into_body();
    let frame = tokio::time::timeout(Duration::from_secs(5), sse.frame())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(frame.into_data().unwrap(), "data: first\n\n");
    let (mut ws, _) = tokio_tungstenite::connect_async(socket(port, "one", "session=member"))
        .await
        .unwrap();
    ws.send("open".into()).await.unwrap();
    assert_eq!(
        ws.next().await.unwrap().unwrap().into_text().unwrap(),
        "viz:open"
    );
    retire(&store);
    stop.send(true).unwrap();
    let end = tokio::time::timeout(Duration::from_secs(5), sse.frame())
        .await
        .expect("SSE still open");
    assert!(end.is_none_or(|frame| frame.is_err()));
    let end = tokio::time::timeout(Duration::from_secs(5), ws.next())
        .await
        .expect("WebSocket still open");
    assert!(end.is_none_or(|frame| frame.is_err()));
}
