//! Fixtures shared by inline unit tests.

use crate::db::{self, Agent};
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
