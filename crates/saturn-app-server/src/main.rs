//! Saturn App Server — Axum collab layer: WS presence (cursors/focus/typing),
//! node positions in SQLite. The runtime decides who may open the socket.

mod db;
mod gate;
mod protocol;
mod ws;

use std::sync::Arc;

use axum::{routing::get, Router};
use std::net::SocketAddr;
use tower_http::trace::TraceLayer;
use tracing_subscriber::EnvFilter;

use ws::AppState;

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| EnvFilter::new("saturn_app_server=info,tower_http=info")),
        )
        .init();

    let database = db::init_db();

    let (tx, _) = tokio::sync::broadcast::channel(256);

    let api = std::env::var("VIZ_RUNTIME_API")
        .unwrap_or_else(|_| "http://127.0.0.1:3000/api/v1".to_string());

    let state = Arc::new(AppState {
        db: database,
        gate: gate::Gate::new(&api).expect("VIZ_RUNTIME_API must be a URL"),
        sessions: Default::default(),
        tx,
    });

    let addr: SocketAddr = std::env::var("VIZ_SERVER_BIND")
        .unwrap_or_else(|_| "127.0.0.1:3100".to_string())
        .parse()
        .expect("VIZ_SERVER_BIND must be a valid socket address");

    let app = router(state).layer(TraceLayer::new_for_http());

    tracing::info!("saturn-app-server listening on http://{addr}");

    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .expect("failed to bind viz-server address");

    axum::serve(listener, app)
        .await
        .expect("viz-server crashed");
}

fn router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/health", get(health))
        .route(ws::PATH, get(ws::ws_handler))
        .with_state(state)
}

async fn health() -> &'static str {
    "ok"
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::{HeaderMap, StatusCode};
    use futures::StreamExt;
    use tokio_tungstenite::tungstenite::{client::IntoClientRequest, Error};

    const LOGIN: &str = "saturn_user=ada";
    const OPERATOR: &str = "saturn_user=ada; saturn_operator=grant";

    async fn serve(app: Router) -> u16 {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        port
    }

    /// Answers `/me` as the runtime's gates do, on the handshake's own headers.
    async fn me(headers: HeaderMap) -> StatusCode {
        let get = |name| {
            headers
                .get(name)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
        };
        let own = format!("http://{}", get("host"));
        assert!(!headers.contains_key("sec-websocket-key"));
        match (get("origin") == own, get("cookie")) {
            (true, OPERATOR) if get("sec-fetch-site") == "same-origin" => StatusCode::OK,
            (true, LOGIN) if get("x-saturn-tailnet-proof") == "proof" => StatusCode::OK,
            _ => StatusCode::FORBIDDEN,
        }
    }

    async fn app(api: String) -> u16 {
        app_with(gate::Gate::new(&api).unwrap()).await
    }

    async fn app_with(gate: gate::Gate) -> u16 {
        serve(router(Arc::new(AppState {
            db: db::open(":memory:"),
            gate,
            sessions: Default::default(),
            tx: tokio::sync::broadcast::channel(16).0,
        })))
        .await
    }

    /// The status of a browser's handshake, and the first frame on success.
    async fn open(port: u16, path: &str, headers: &[(&'static str, &str)]) -> (u16, String) {
        let mut request = format!("ws://localhost:{port}{path}")
            .into_client_request()
            .unwrap();
        for (name, value) in headers {
            request.headers_mut().insert(*name, value.parse().unwrap());
        }
        match tokio_tungstenite::connect_async(request).await {
            Ok((mut socket, _)) => {
                let frame = socket.next().await.unwrap().unwrap();
                (101, frame.into_text().unwrap().to_string())
            }
            Err(Error::Http(reply)) => (reply.status().as_u16(), String::new()),
            Err(other) => panic!("{other}"),
        }
    }

    #[tokio::test]
    async fn the_socket_opens_only_for_a_same_origin_operator() {
        let runtime = serve(Router::new().route("/c/one/api/v1/me", get(me))).await;
        let port = app(format!("http://127.0.0.1:{runtime}/c/one/api/v1")).await;
        let own = format!("http://localhost:{port}");
        let browser = |cookie, origin| {
            [
                ("cookie", cookie),
                ("origin", origin),
                ("sec-fetch-site", "same-origin"),
            ]
        };
        let (status, welcome) = open(port, ws::PATH, &browser(OPERATOR, &own)).await;
        assert_eq!(status, 101);
        assert!(welcome.contains(r#""type":"welcome""#), "{welcome}");
        let tailnet = [
            ("cookie", LOGIN),
            ("origin", own.as_str()),
            ("x-saturn-tailnet-proof", "proof"),
        ];
        assert_eq!(open(port, ws::PATH, &tailnet).await.0, 101);

        let foreign = "http://localhost:5173";
        for (what, headers, status) in [
            ("no cookie", &browser(LOGIN, &own)[1..], 401),
            ("login alone", &browser(LOGIN, &own)[..], 403),
            ("foreign origin", &browser(OPERATOR, foreign)[..], 403),
        ] {
            assert_eq!(open(port, ws::PATH, headers).await.0, status, "{what}");
        }
        assert_eq!(open(port, "/ws", &browser(OPERATOR, &own)).await.0, 404);
    }

    #[tokio::test]
    async fn the_socket_stays_shut_on_an_app_host_whatever_the_app_answers() {
        let runtime = serve(Router::new().route("/api/v1/me", get(|| async { "ok" }))).await;
        let port = app(format!("http://127.0.0.1:{runtime}/api/v1")).await;
        for (host, status) in [
            ("localhost", 101),
            ("app-1.localhost", 403),
            ("APP-1.LOCALHOST.:9000", 403),
        ] {
            let headers = [("cookie", OPERATOR), ("host", host)];
            assert_eq!(open(port, ws::PATH, &headers).await.0, status, "{host}");
        }
    }

    #[tokio::test]
    async fn the_socket_stays_shut_unless_the_runtime_says_ok() {
        let free = tokio::net::TcpSocket::new_v4().unwrap();
        free.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let closed = free.local_addr().unwrap().port();
        let runtime = serve(
            Router::new()
                .route(
                    "/failing/me",
                    get(|| async { StatusCode::INTERNAL_SERVER_ERROR }),
                )
                .route("/silent/me", get(std::future::pending::<StatusCode>)),
        )
        .await;
        for api in [
            format!("http://127.0.0.1:{closed}"),
            format!("http://127.0.0.1:{runtime}/failing"),
            format!("http://127.0.0.1:{runtime}/silent"),
        ] {
            let mut gate = gate::Gate::new(&api).unwrap();
            gate.answer_timeout = std::time::Duration::from_millis(200);
            let port = app_with(gate).await;
            let own = format!("http://localhost:{port}");
            let headers = [("cookie", OPERATOR), ("origin", own.as_str())];
            assert_eq!(open(port, ws::PATH, &headers).await.0, 503, "{api}");
        }
    }
}
