//! AMS Visualizer Server
//!
//! Axum binary that owns the multiplayer collaboration layer for the AMS Visualizer.
//!
//! Responsibilities:
//! - WebSocket presence channel (cursors, focus, typing indicators).
//! - Persistent canvas layout state (node positions) in its own SQLite DB.
//! - Shared HMAC session cookie with AMS for auth on WS upgrade.
//! - Serve static WASM assets for the Dioxus client (production, deferred).

mod db;
mod protocol;
mod ws;

use std::sync::Arc;

use ams_visualizer_auth::SessionSecret;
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
                .unwrap_or_else(|_| EnvFilter::new("ams_visualizer_server=info,tower_http=info")),
        )
        .init();

    // Derive signing key from shared secret (panics if missing)
    let secret = SessionSecret::from_env();

    // Initialize SQLite database
    let database = db::init_db();

    // Broadcast channel for WebSocket fan-out
    let (tx, _) = tokio::sync::broadcast::channel(256);

    let state = Arc::new(AppState {
        db: database,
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

    tracing::info!("ams-visualizer-server listening on http://{addr}");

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
