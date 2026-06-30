pub mod models;
pub mod ops;

use crate::config::DatabaseConfig;
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use std::time::Duration;

pub use models::*;
pub use ops::*;
pub use sqlx::SqlitePool;

pub async fn create_pool(config: &DatabaseConfig) -> Result<SqlitePool, sqlx::Error> {
    let options = SqliteConnectOptions::new()
        .filename(&config.path)
        .create_if_missing(true)
        .journal_mode(sqlx::sqlite::SqliteJournalMode::Wal)
        .foreign_keys(true)
        .busy_timeout(Duration::from_secs(config.busy_timeout_secs));

    SqlitePoolOptions::new()
        .max_connections(config.max_connections)
        .connect_with(options)
        .await
}

/// Highest migration id this binary knows how to apply. Canvas-import
/// validation rejects an uploaded DB whose `schema_migrations` max exceeds
/// this — a newer export must not be force-loaded into an older binary (we
/// can run migrations forward on boot, never backward). Keep in lockstep with
/// the migration list in [`run_migrations`].
pub const LATEST_MIGRATION_ID: i64 = 13;

pub async fn run_migrations(pool: &SqlitePool) -> Result<(), sqlx::Error> {
    // Migrations apply once per fresh DB and are tracked by id in
    // `schema_migrations` so re-runs (or partial-fresh DBs) don't re-execute
    // `ALTER TABLE ADD COLUMN` statements (which SQLite has no IF-NOT-EXISTS
    // for). New migrations: append to the list below with a monotonic id.
    sqlx::query("CREATE TABLE IF NOT EXISTS schema_migrations (id INTEGER PRIMARY KEY, applied_at INTEGER NOT NULL)")
        .execute(pool)
        .await?;

    let migrations: &[(i64, &str)] = &[
        (1, include_str!("../../migrations/001_initial.sql")),
        (2, include_str!("../../migrations/002_skills.sql")),
        (3, include_str!("../../migrations/003_skill_scout.sql")),
        (
            4,
            include_str!("../../migrations/004_credential_fk_linkage.sql"),
        ),
        (5, include_str!("../../migrations/005_custom_providers.sql")),
        (6, include_str!("../../migrations/006_reasoning_effort.sql")),
        (
            7,
            include_str!("../../migrations/007_callback_resolution.sql"),
        ),
        (
            8,
            include_str!("../../migrations/008_asked_questions_index.sql"),
        ),
        (9, include_str!("../../migrations/009_github_app.sql")),
        (
            10,
            include_str!("../../migrations/010_github_repo_pool.sql"),
        ),
        (
            11,
            include_str!("../../migrations/011_github_agent_repo.sql"),
        ),
        (
            12,
            include_str!("../../migrations/012_github_app_registration.sql"),
        ),
        (
            13,
            include_str!("../../migrations/013_batched_ask_user.sql"),
        ),
    ];

    for (id, schema) in migrations {
        let already: Option<i64> =
            sqlx::query_scalar("SELECT id FROM schema_migrations WHERE id = ?")
                .bind(id)
                .fetch_optional(pool)
                .await?;
        if already.is_some() {
            continue;
        }
        sqlx::raw_sql(schema).execute(pool).await?;
        let now = chrono::Utc::now().timestamp();
        sqlx::query("INSERT INTO schema_migrations (id, applied_at) VALUES (?, ?)")
            .bind(id)
            .bind(now)
            .execute(pool)
            .await?;
    }
    Ok(())
}
