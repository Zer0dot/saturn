//! Fixtures shared by inline unit tests.

use crate::db::{self, Agent};
use crate::events::{Connection, EventBus, Frame};
use futures::FutureExt;
use serde_json::Value;
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use sqlx::SqlitePool;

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
