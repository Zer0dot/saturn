use std::net::SocketAddr;
use std::sync::Arc;

use saturn_supervisor::canvas::{Supervisor, Table};
use saturn_supervisor::config::Config;
use saturn_supervisor::router::{router, Client, Routes};
use tokio::signal::unix::{signal, SignalKind};
use tracing_subscriber::EnvFilter;

fn main() {
    let config = match Config::from_env() {
        Ok(config) => Arc::new(config),
        Err(error) => {
            eprintln!("FATAL: {error}");
            std::process::exit(2);
        }
    };
    let mut args = std::env::args_os().skip(1);
    let status = match (args.next().as_deref(), args.next()) {
        (None, None) => run(config, None),
        #[cfg(target_os = "linux")]
        (Some(flag), None) if flag == "--managed" => {
            // SAFETY: the process has not started Tokio, initialized tracing,
            // registered signal callbacks, or launched any threads/children.
            match unsafe {
                saturn_supervisor::keeper::run(&config.canvas_base, |ownership| {
                    run(config.clone(), Some(ownership))
                })
            } {
                Ok(status) => status,
                Err(error) => {
                    eprintln!("FATAL: canvas manager keeper unavailable: {error}");
                    1
                }
            }
        }
        _ => {
            eprintln!("FATAL: expected saturn-supervisor [--managed]");
            2
        }
    };
    std::process::exit(status);
}

#[cfg(target_os = "linux")]
use saturn_supervisor::keeper::Ownership;
#[cfg(not(target_os = "linux"))]
type Ownership = std::convert::Infallible;

#[tokio::main]
async fn run(config: Arc<Config>, ownership: Option<Ownership>) -> i32 {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();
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
        store: config.store.clone(),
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
    let supervisor = match ownership {
        None => Supervisor::new(config, table, client),
        #[cfg(target_os = "linux")]
        Some(ownership) => Supervisor::managed(config, table, client, ownership),
        #[cfg(not(target_os = "linux"))]
        Some(ownership) => match ownership {},
    };
    supervisor
        .run(async move {
            tokio::select! {
                _ = term.recv() => {}
                _ = int.recv() => {}
            }
        })
        .await;
    0
}
