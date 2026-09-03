//! Saturn App Server — Axum collab layer: WS presence (cursors/focus/typing),
//! node positions in SQLite, and Saturn's shared HMAC cookie on WS upgrade.

mod db;
mod protocol;
mod ws;

use std::sync::Arc;

use axum::{routing::get, Router};
#[cfg(feature = "hosted")]
use saturn_app_auth::SessionSecret;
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

    #[cfg(feature = "hosted")]
    let secret = SessionSecret::from_env();

    let database = db::init_db();

    let (tx, _) = tokio::sync::broadcast::channel(256);

    let state = Arc::new(AppState {
        db: database,
        #[cfg(feature = "hosted")]
        secret,
        sessions: Default::default(),
        tx,
    });

    let addr: SocketAddr = std::env::var("VIZ_SERVER_BIND")
        .unwrap_or_else(|_| "127.0.0.1:3100".to_string())
        .parse()
        .expect("VIZ_SERVER_BIND must be a valid socket address");

    let app = Router::new()
        .route("/health", get(health))
        .route("/ws", get(ws::ws_handler))
        .layer(TraceLayer::new_for_http())
        .with_state(state);

    tracing::info!("saturn-app-server listening on http://{addr}");

    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .expect("failed to bind viz-server address");

    axum::serve(listener, app)
        .await
        .expect("viz-server crashed");
}

async fn health() -> &'static str {
    "ok"
}
