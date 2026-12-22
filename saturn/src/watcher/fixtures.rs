//! Fixtures shared by the watcher unit tests.

use crate::db::{self, Integration, SqlitePool};
use serde_json::Value;

/// File-backed: an aborted poll can close a connection, wiping `:memory:`.
pub(super) async fn file_pool() -> (tempfile::TempDir, SqlitePool) {
    let dir = tempfile::tempdir().unwrap();
    let config = crate::config::DatabaseConfig {
        path: dir.path().join("watcher.db").to_string_lossy().into_owned(),
        ..Default::default()
    };
    let pool = db::create_pool(&config).await.unwrap();
    db::run_migrations(&pool).await.unwrap();
    (dir, pool)
}

/// A watcher owned by agent `creator_id`, attached to no one.
pub(super) async fn watcher(pool: &SqlitePool, creator_id: &str, config: &Value) -> Integration {
    db::create_integration(
        pool,
        "watcher",
        "watcher",
        "test-watcher",
        &config.to_string(),
        true,
        "self_only",
        "agent",
        creator_id,
    )
    .await
    .unwrap()
}

pub(super) async fn attached_watcher(
    pool: &SqlitePool,
    creator_id: &str,
    target_id: &str,
    config: &Value,
) -> Integration {
    let watcher = watcher(pool, creator_id, config).await;
    db::create_agent_integration(pool, target_id, &watcher.id)
        .await
        .unwrap();
    watcher
}
