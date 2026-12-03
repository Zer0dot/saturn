pub mod models;
pub mod ops;
pub mod user_store;
mod watcher_priority_upgrade;

#[cfg(test)]
mod migration_ladder;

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

/// Highest migration id this binary applies; canvas-import rejects DBs with
/// a higher `schema_migrations` max (migrations are forward-only). Keep in
/// sync with the SQL list and the final data migration in [`run_migrations`].
pub const LATEST_MIGRATION_ID: i64 = 38;

pub async fn run_migrations(pool: &SqlitePool) -> Result<(), sqlx::Error> {
    run_migrations_through(pool, LATEST_MIGRATION_ID).await
}

/// Id of the code-only data migration ([`watcher_priority_upgrade`]); runs in
/// id order between the SQL migrations around it.
const WATCHER_PRIORITY_MIGRATION_ID: i64 = 30;
/// From 033 on, migrations record their own marker atomically with their DDL.
const FIRST_SELF_RECORDING_SQL: i64 = 33;

/// Applies every pending migration with id <= `through`, in id order.
pub(crate) async fn run_migrations_through(
    pool: &SqlitePool,
    through: i64,
) -> Result<(), sqlx::Error> {
    // Tracked so re-runs skip applied ALTERs (SQLite lacks IF-NOT-EXISTS).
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
        (
            14,
            include_str!("../../migrations/014_agent_history_seq.sql"),
        ),
        (15, include_str!("../../migrations/015_sessions.sql")),
        (
            16,
            include_str!("../../migrations/016_concrete_model_ids.sql"),
        ),
        (17, include_str!("../../migrations/017_github_pat.sql")),
        (18, include_str!("../../migrations/018_message_urgency.sql")),
        (19, include_str!("../../migrations/019_agent_avatars.sql")),
        (
            20,
            include_str!("../../migrations/020_agent_host_grant.sql"),
        ),
        (21, include_str!("../../migrations/021_codex_oauth.sql")),
        (
            22,
            include_str!("../../migrations/022_skill_attachments.sql"),
        ),
        (
            23,
            include_str!("../../migrations/023_skill_scout_reasoning_effort.sql"),
        ),
        (24, include_str!("../../migrations/024_rtk_savings.sql")),
        (25, include_str!("../../migrations/025_history_order.sql")),
        (
            26,
            include_str!("../../migrations/026_callback_reminder_deferral.sql"),
        ),
        (27, include_str!("../../migrations/027_history_origin.sql")),
        (28, include_str!("../../migrations/028_claude_oauth.sql")),
        (29, include_str!("../../migrations/029_ask_exchanges.sql")),
        (WATCHER_PRIORITY_MIGRATION_ID, ""),
        (31, include_str!("../../migrations/031_user_store_prep.sql")),
        (32, include_str!("../../migrations/032_callback_skill.sql")),
        (
            33,
            include_str!("../../migrations/033_agent_model_tier.sql"),
        ),
        (34, include_str!("../../migrations/034_tool_catalog.sql")),
        (
            35,
            include_str!("../../migrations/035_approval_decisions.sql"),
        ),
        (36, include_str!("../../migrations/036_approval_stage.sql")),
        (
            37,
            include_str!("../../migrations/037_approval_manifest.sql"),
        ),
        (38, include_str!("../../migrations/038_mcp_oauth.sql")),
    ];

    for (id, schema) in migrations {
        if *id > through {
            break;
        }
        if *id == WATCHER_PRIORITY_MIGRATION_ID {
            // Self-recording and idempotent.
            watcher_priority_upgrade::run(pool).await?;
            continue;
        }
        let already: Option<i64> =
            sqlx::query_scalar("SELECT id FROM schema_migrations WHERE id = ?")
                .bind(id)
                .fetch_optional(pool)
                .await?;
        if already.is_some() {
            continue;
        }
        sqlx::raw_sql(schema).execute(pool).await?;
        if *id >= FIRST_SELF_RECORDING_SQL {
            continue;
        }
        let now = chrono::Utc::now().timestamp();
        sqlx::query("INSERT INTO schema_migrations (id, applied_at) VALUES (?, ?)")
            .bind(id)
            .bind(now)
            .execute(pool)
            .await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn history_order_upgrade_preserves_rows_and_matches_import_schema_version() {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(SqliteConnectOptions::new().filename(":memory:"))
            .await
            .unwrap();
        run_migrations(&pool).await.unwrap();
        sqlx::query(
            "INSERT INTO agents (id, title, last_activity, created_at) VALUES ('a', 'A', 0, 0)",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query("INSERT INTO agent_history (seq, id, agent_id, message_json, created_at) VALUES (42, 'h', 'a', '{}', 0)")
            .execute(&pool).await.unwrap();
        sqlx::raw_sql(
            "DROP INDEX idx_agent_history_seq; DELETE FROM schema_migrations WHERE id = 25;",
        )
        .execute(&pool)
        .await
        .unwrap();
        run_migrations(&pool).await.unwrap();
        let seq: i64 = sqlx::query_scalar("SELECT seq FROM agent_history WHERE id = 'h'")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(seq, 42);
        let applied: i64 = sqlx::query_scalar("SELECT MAX(id) FROM schema_migrations")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(applied, LATEST_MIGRATION_ID);
        let indexed: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name = 'idx_agent_history_seq'")
            .fetch_one(&pool).await.unwrap();
        assert_eq!(indexed, 1);
    }

    /// A tenant provisioned from `main` already recorded id 14
    /// (agent_history_seq); the sessions migration is id 15 and must still run
    /// on upgrade, else every authed request 500s on a missing `sessions` table.
    #[tokio::test]
    async fn sessions_migration_applies_when_14_already_recorded() {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(SqliteConnectOptions::new().filename(":memory:"))
            .await
            .unwrap();
        // Minimal stubs for the tables later data migrations touch.
        sqlx::raw_sql(
            "CREATE TABLE schema_migrations (id INTEGER PRIMARY KEY, applied_at INTEGER NOT NULL);
             CREATE TABLE agent_history (seq INTEGER PRIMARY KEY, agent_id TEXT);
             CREATE TABLE custom_providers (id TEXT PRIMARY KEY);
             CREATE TABLE callbacks (id TEXT PRIMARY KEY);
             CREATE TABLE integrations (id TEXT PRIMARY KEY, kind TEXT, config TEXT,
                 created_by_id TEXT, created_by_kind TEXT, scope TEXT);
             CREATE TABLE agents (id TEXT PRIMARY KEY, model TEXT, skill_scout_model TEXT);
             CREATE TABLE credentials (id TEXT PRIMARY KEY, owner_user_id TEXT, name TEXT,
                 encrypted_value BLOB, created_at INTEGER);
             CREATE TABLE agent_skills (agent_id TEXT, skill_name TEXT, attached_at INTEGER,
                 attached_by TEXT, last_used_at INTEGER, use_count INTEGER);
             CREATE TABLE skills (id TEXT PRIMARY KEY, model TEXT);
             CREATE TABLE settings (key TEXT PRIMARY KEY, value TEXT NOT NULL);
             CREATE TABLE messages (id TEXT PRIMARY KEY, msg_type TEXT NOT NULL);",
        )
        .execute(&pool)
        .await
        .unwrap();
        for id in 1..=14 {
            sqlx::query("INSERT INTO schema_migrations (id, applied_at) VALUES (?, 0)")
                .bind(id)
                .execute(&pool)
                .await
                .unwrap();
        }

        run_migrations(&pool).await.unwrap();

        let has_sessions: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='sessions'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(has_sessions, 1, "sessions table must exist after upgrade");
    }

    /// Pre-018 DBs carry `msg_type='priority'` rows; the migration must add
    /// the urgency column and fold them into standard + urgency='priority' so
    /// unprocessed urgent messages keep their queue-jump semantics on upgrade.
    #[tokio::test]
    async fn message_urgency_migration_backfills_legacy_priority_rows() {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(SqliteConnectOptions::new().filename(":memory:"))
            .await
            .unwrap();
        sqlx::raw_sql(
            "CREATE TABLE schema_migrations (id INTEGER PRIMARY KEY, applied_at INTEGER NOT NULL);
             CREATE TABLE agent_history (seq INTEGER PRIMARY KEY, agent_id TEXT);
             CREATE TABLE custom_providers (id TEXT PRIMARY KEY);
             CREATE TABLE callbacks (id TEXT PRIMARY KEY);
             CREATE TABLE integrations (id TEXT PRIMARY KEY, kind TEXT, config TEXT,
                 created_by_id TEXT, created_by_kind TEXT, scope TEXT);
             CREATE TABLE agents (id TEXT PRIMARY KEY);
             CREATE TABLE credentials (id TEXT PRIMARY KEY, owner_user_id TEXT, name TEXT,
                 encrypted_value BLOB, created_at INTEGER);
             CREATE TABLE agent_skills (agent_id TEXT, skill_name TEXT, attached_at INTEGER,
                 attached_by TEXT, last_used_at INTEGER, use_count INTEGER);
             CREATE TABLE skills (name TEXT PRIMARY KEY);
             CREATE TABLE messages (
                 id TEXT PRIMARY KEY, to_agent TEXT NOT NULL, msg_type TEXT NOT NULL,
                 workstream TEXT, payload TEXT NOT NULL, callback_id TEXT,
                 processed INTEGER NOT NULL DEFAULT 0, created_at INTEGER NOT NULL,
                 attachments TEXT, sender_kind TEXT NOT NULL DEFAULT 'user', sender_id TEXT);
             INSERT INTO messages (id, to_agent, msg_type, payload, created_at, sender_kind)
             VALUES ('m1', 'a1', 'priority', 'urgent!', 0, 'user'),
                    ('m2', 'a1', 'standard', 'routine', 0, 'user');",
        )
        .execute(&pool)
        .await
        .unwrap();
        for id in 1..=16 {
            sqlx::query("INSERT INTO schema_migrations (id, applied_at) VALUES (?, 0)")
                .bind(id)
                .execute(&pool)
                .await
                .unwrap();
        }

        run_migrations(&pool).await.unwrap();

        let (t1, u1): (String, String) =
            sqlx::query_as("SELECT msg_type, urgency FROM messages WHERE id = 'm1'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!((t1.as_str(), u1.as_str()), ("standard", "priority"));
        let (t2, u2): (String, String) =
            sqlx::query_as("SELECT msg_type, urgency FROM messages WHERE id = 'm2'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!((t2.as_str(), u2.as_str()), ("standard", "normal"));
    }

    /// Runs `sql` against a fresh file DB prepared by `setup` (which injects a
    /// mid-migration failure), simulates a crash by dropping the connection,
    /// and returns the columns `table` has after reopening.
    async fn columns_after_crashed_migration(setup: &str, sql: &str, table: &str) -> Vec<String> {
        let dir = tempfile::tempdir().unwrap();
        let opts = SqliteConnectOptions::new()
            .filename(dir.path().join("crash.db"))
            .create_if_missing(true);
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(opts.clone())
            .await
            .unwrap();
        sqlx::raw_sql(setup).execute(&pool).await.unwrap();
        assert!(
            sqlx::raw_sql(sql).execute(&pool).await.is_err(),
            "the injected failure must abort the migration"
        );
        pool.close().await;
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(opts)
            .await
            .unwrap();
        sqlx::query_scalar(&format!("SELECT name FROM pragma_table_info('{table}')"))
            .fetch_all(&pool)
            .await
            .unwrap()
    }

    /// 018's ALTER+backfill must be atomic: the runner wraps files in no
    /// transaction, so a crash before the backfill finishes must leave no
    /// `urgency` column behind (else re-runs wedge on a duplicate ALTER).
    #[tokio::test]
    async fn message_urgency_migration_crash_leaves_no_partial_schema() {
        let columns = columns_after_crashed_migration(
            "CREATE TABLE messages (id TEXT PRIMARY KEY, msg_type TEXT NOT NULL);
             INSERT INTO messages VALUES ('m1', 'priority');
             CREATE TRIGGER fail_backfill BEFORE UPDATE ON messages
             BEGIN SELECT RAISE(ABORT, 'crash during backfill'); END;",
            include_str!("../../migrations/018_message_urgency.sql"),
            "messages",
        )
        .await;
        assert_eq!(columns, ["id", "msg_type"], "the ALTER must roll back");
    }

    /// 019's three ALTERs must be atomic: a failure on the last must roll
    /// back the earlier two so a re-run doesn't hit a duplicate column.
    #[tokio::test]
    async fn agent_avatars_migration_crash_leaves_no_partial_schema() {
        let columns = columns_after_crashed_migration(
            // The pre-existing last column makes the final ALTER fail.
            "CREATE TABLE agents (id TEXT PRIMARY KEY, avatar_transform TEXT);",
            include_str!("../../migrations/019_agent_avatars.sql"),
            "agents",
        )
        .await;
        assert_eq!(
            columns,
            ["id", "avatar_transform"],
            "the earlier ALTERs must roll back"
        );
    }

    /// Pre-016 DBs hold floating alias ids (`kimi`, `opus`, …); the migration
    /// must rewrite them to the concrete model each alias last pointed at.
    #[tokio::test]
    async fn concrete_model_ids_migration_rewrites_stored_aliases() {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(
                SqliteConnectOptions::new()
                    .filename(":memory:")
                    .foreign_keys(true),
            )
            .await
            .unwrap();
        run_migrations(&pool).await.unwrap();

        sqlx::raw_sql(
            "INSERT INTO agents (id, title, status, model, skill_scout_model, last_activity, created_at)
             VALUES ('a1', 'T', 'idle', 'kimi', 'haiku', 0, 0);
             INSERT INTO agents (id, title, status, model, last_activity, created_at)
             VALUES ('a2', 'U', 'idle', 'openai::gpt-4o', 0, 0);
             INSERT INTO settings (key, value) VALUES ('tier_normal', 'kimi');
             INSERT INTO settings (key, value) VALUES ('tier_powerful', 'opus');",
        )
        .execute(&pool)
        .await
        .unwrap();

        // Re-run 016 over the seeded legacy rows via the real runner.
        sqlx::query("DELETE FROM schema_migrations WHERE id = 16")
            .execute(&pool)
            .await
            .unwrap();
        run_migrations(&pool).await.unwrap();

        let model: String = sqlx::query_scalar("SELECT model FROM agents WHERE id = 'a1'")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(model, "kimi-k2.6");
        let scout: String =
            sqlx::query_scalar("SELECT skill_scout_model FROM agents WHERE id = 'a1'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(scout, "claude-haiku-4-5");
        let untouched: String = sqlx::query_scalar("SELECT model FROM agents WHERE id = 'a2'")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(untouched, "openai::gpt-4o");
        let normal: String =
            sqlx::query_scalar("SELECT value FROM settings WHERE key = 'tier_normal'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(normal, "kimi-k2.6");
        let powerful: String =
            sqlx::query_scalar("SELECT value FROM settings WHERE key = 'tier_powerful'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(powerful, "claude-opus-4-8");
    }

    /// Rebuild keeps rowids as `seq` verbatim (gaps included) and seeds AUTOINCREMENT past max.
    #[tokio::test]
    async fn agent_history_seq_migration_preserves_rowids_and_continues_past_max() {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(
                SqliteConnectOptions::new()
                    .filename(":memory:")
                    .foreign_keys(true),
            )
            .await
            .unwrap();

        // Old implicit-rowid shape with migrations 1..=13 marked applied, so
        // run_migrations executes the rebuild (+ later data migrations).
        sqlx::raw_sql(
            "CREATE TABLE agents (id TEXT PRIMARY KEY, model TEXT, skill_scout_model TEXT);
             CREATE TABLE credentials (id TEXT PRIMARY KEY, owner_user_id TEXT, name TEXT,
                 encrypted_value BLOB, created_at INTEGER);
             CREATE TABLE agent_skills (agent_id TEXT, skill_name TEXT, attached_at INTEGER,
                 attached_by TEXT, last_used_at INTEGER, use_count INTEGER);
             CREATE TABLE skills (id TEXT PRIMARY KEY, model TEXT);
             CREATE TABLE settings (key TEXT PRIMARY KEY, value TEXT NOT NULL);
             CREATE TABLE agent_history (
                 id TEXT PRIMARY KEY,
                 agent_id TEXT NOT NULL,
                 message_json TEXT NOT NULL,
                 message_id TEXT,
                 from_label TEXT,
                 created_at INTEGER NOT NULL,
                 FOREIGN KEY (agent_id) REFERENCES agents(id)
             );
             CREATE TABLE schema_migrations (id INTEGER PRIMARY KEY, applied_at INTEGER NOT NULL);
             CREATE TABLE custom_providers (id TEXT PRIMARY KEY);
             CREATE TABLE callbacks (id TEXT PRIMARY KEY);
             CREATE TABLE integrations (id TEXT PRIMARY KEY, kind TEXT, config TEXT,
                 created_by_id TEXT, created_by_kind TEXT, scope TEXT);
             CREATE TABLE messages (id TEXT PRIMARY KEY, msg_type TEXT NOT NULL);
             INSERT INTO agents (id) VALUES ('a1');",
        )
        .execute(&pool)
        .await
        .unwrap();
        for id in 1..=13 {
            sqlx::query("INSERT INTO schema_migrations (id, applied_at) VALUES (?, 0)")
                .bind(id)
                .execute(&pool)
                .await
                .unwrap();
        }
        // Rows at rowids 1, 2, 5 — the 2→5 gap must survive the copy.
        for rowid in [1_i64, 2, 5] {
            sqlx::query(
                "INSERT INTO agent_history (rowid, id, agent_id, message_json, created_at)
                 VALUES (?, ?, 'a1', '{}', 100)",
            )
            .bind(rowid)
            .bind(format!("row-{rowid}"))
            .execute(&pool)
            .await
            .unwrap();
        }

        run_migrations(&pool).await.unwrap();

        let rows: Vec<(String, i64)> =
            sqlx::query_as("SELECT id, rowid FROM agent_history ORDER BY rowid ASC")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(
            rows,
            vec![
                ("row-1".to_string(), 1),
                ("row-2".to_string(), 2),
                ("row-5".to_string(), 5),
            ],
            "rowid→seq copy must be one-for-one, gap included"
        );

        // A post-migration insert continues past the copied max.
        sqlx::query(
            "INSERT INTO agent_history (id, agent_id, message_json, created_at)
             VALUES ('row-new', 'a1', '{}', 101)",
        )
        .execute(&pool)
        .await
        .unwrap();
        let new_seq: i64 =
            sqlx::query_scalar("SELECT rowid FROM agent_history WHERE id = 'row-new'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(
            new_seq > 5,
            "sequence must be seeded past the copied max; got {new_seq}"
        );
    }
}
