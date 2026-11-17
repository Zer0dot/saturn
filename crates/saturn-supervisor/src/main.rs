use std::net::SocketAddr;
use std::sync::Arc;

use saturn_supervisor::canvas::{Supervisor, Table};
use saturn_supervisor::config::Config;
use saturn_supervisor::router::{router, Client, Routes};
use tokio::signal::unix::{signal, SignalKind};
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();
    let config = match Config::from_env() {
        Ok(config) => Arc::new(config),
        Err(error) => {
            eprintln!("FATAL: {error}");
            std::process::exit(2);
        }
    };
    let table = Table::default();
    let client = Client::default();
    let listener = match tokio::net::TcpListener::bind(config.bind).await {
        Ok(listener) => listener,
        Err(error) => {
            eprintln!("FATAL: cannot bind {}: {error}", config.bind);
            std::process::exit(1);
        }
    };
    tracing::info!(bind = %config.bind, store = %config.store.display(), "saturn-supervisor listening");
    let app = router(Routes {
        table: table.clone(),
        client: client.clone(),
    });
    tokio::spawn(async move {
        if let Err(error) = axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        {
            eprintln!("FATAL: router stopped: {error}");
            std::process::exit(1);
        }
    });
    let mut term = signal(SignalKind::terminate()).expect("SIGTERM handler");
    let mut int = signal(SignalKind::interrupt()).expect("SIGINT handler");
    Supervisor::new(config, table, client)
        .run(async move {
            tokio::select! {
                _ = term.recv() => {}
                _ = int.recv() => {}
            }
        })
        .await;
}
