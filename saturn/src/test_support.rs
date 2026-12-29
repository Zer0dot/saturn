//! Fixtures shared by inline unit tests.

use crate::db::{self, Agent};
use crate::events::{Connection, EventBus, Frame};
use futures::FutureExt;
use serde_json::Value;
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use sqlx::SqlitePool;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tracing::{subscriber::DefaultGuard, Dispatch};

/// Fresh migrated in-memory database on a single connection, with the
/// sentinel `system` user seeded as `tests/common::test_pool` does.
pub(crate) async fn pool() -> SqlitePool {
    let options = SqliteConnectOptions::new()
        .filename(":memory:")
        .create_if_missing(true)
        .foreign_keys(true);
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(options)
        .await
        .expect("in-memory pool");
    db::run_migrations(&pool).await.expect("migrations");
    db::ensure_system_user(&pool).await.expect("system user");
    pool
}

/// A bus connection subscribed to `agent_id`, past its reset and snapshot.
pub(crate) async fn tap(bus: &EventBus, agent_id: &str) -> Connection {
    let connection = bus.connect("tap");
    let set = [agent_id.to_string()].into();
    bus.set_agents(connection.id(), "tap", 1, set).unwrap();
    for _ in 0..2 {
        connection.next().await;
    }
    connection
}

/// The payloads already queued on `connection`, without waiting.
pub(crate) fn queued(connection: &Connection) -> Vec<Value> {
    std::iter::from_fn(|| connection.next().now_or_never())
        .map(|frame| payload(&frame))
        .collect()
}

pub(crate) fn payload(frame: &Frame) -> Value {
    let text = std::str::from_utf8(&frame.bytes).unwrap();
    let (_, data) = text.split_once("\ndata: ").unwrap();
    serde_json::from_str(data).unwrap()
}

/// Persistent agent titled `title` with every optional field unset.
pub(crate) async fn agent(pool: &SqlitePool, title: &str) -> Agent {
    db::create_agent(pool, db::NewAgent::new(title))
        .await
        .expect("create agent")
}

#[tokio::test]
async fn pool_is_migrated_and_seeds_agents() {
    let pool = pool().await;
    let seeded = agent(&pool, "seed").await;
    let stored = db::get_agent(&pool, &seeded.id).await.unwrap().unwrap();
    assert_eq!(stored.title, "seed");
    let system: Option<String> = sqlx::query_scalar("SELECT id FROM users WHERE id = 'system'")
        .fetch_optional(&pool)
        .await
        .unwrap();
    assert_eq!(system.as_deref(), Some("system"));
}

/// Log lines captured by [`captured_warnings`].
#[derive(Clone, Default)]
pub(crate) struct Log(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

impl Log {
    pub(crate) fn text(&self) -> String {
        String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
    }
}

impl std::io::Write for Log {
    fn write(&mut self, line: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(line);
        Ok(line.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Captures the warnings of this thread until the guards drop.
pub(crate) fn captured_warnings() -> (Log, (Dispatch, DefaultGuard)) {
    let log = Log::default();
    let writer = log.clone();
    // With one dispatcher alive, a sibling test on a thread without a
    // subscriber could disable a callsite; a second one prevents that.
    let second = Dispatch::new(tracing::subscriber::NoSubscriber::new());
    let subscriber = tracing_subscriber::fmt()
        .with_writer(move || writer.clone())
        .with_max_level(tracing::Level::WARN)
        .with_ansi(false)
        .finish();
    let guard = tracing::subscriber::set_default(subscriber);
    (log, (second, guard))
}

/// A base URL that refuses connections while the socket is held: bound but
/// not listening, so nothing else can take the port.
pub(crate) fn closed_port() -> (tokio::net::TcpSocket, String) {
    let socket = tokio::net::TcpSocket::new_v4().unwrap();
    socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let base = format!("http://{}", socket.local_addr().unwrap());
    (socket, base)
}

/// Accepts one connection, writes `reply` once the client spoke, hangs up.
pub(crate) async fn hangs_up(reply: &'static [u8]) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut request = vec![0; 1 << 16];
        assert!(socket.read(&mut request).await.unwrap() > 0);
        socket.write_all(reply).await.unwrap();
        socket.shutdown().await.unwrap();
        // Closing with unread input would reset the connection instead.
        let _ = tokio::io::copy(&mut socket, &mut tokio::io::sink()).await;
    });
    base
}
