pub mod models;
pub mod ops;
mod retire_claude;
pub mod user_store;
mod watcher_priority_upgrade;
pub(crate) use retire_claude::scrub_retired_login;

#[cfg(test)]
mod migration_ladder;

use crate::config::DatabaseConfig;
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use sqlx::{ConnectOptions, Connection, SqliteConnection};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncSeekExt};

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

/// Highest canvas migration id this binary supports. The SQL and data
/// migrations in [`run_migrations`] must match this ceiling.
pub const LATEST_MIGRATION_ID: i64 = 48;

#[derive(Debug, thiserror::Error)]
pub enum MigrationError {
    #[error(transparent)]
    Sqlx(#[from] sqlx::Error),
    #[error(
        "canvas database schema {found} is newer than this binary supports ({max}); \
         upgrade Saturn before starting this canvas"
    )]
    SchemaTooNew { found: i64, max: i64 },
}

impl MigrationError {
    pub fn is_corrupt_database(&self) -> bool {
        use libsqlite3_sys::{SQLITE_CORRUPT, SQLITE_NOTADB};
        matches!(
            self.sqlite_code().map(|code| code & 0xff),
            Some(SQLITE_CORRUPT | SQLITE_NOTADB)
        )
    }

    fn sqlite_code(&self) -> Option<i32> {
        let Self::Sqlx(sqlx::Error::Database(error)) = self else {
            return None;
        };
        error.code()?.parse().ok()
    }
}

/// Check the installed DB without changing it, including after a crash.
pub async fn check_schema_at_path(
    path: &str,
    busy_timeout: Duration,
) -> Result<(), MigrationError> {
    if !tokio::fs::try_exists(path).await.map_err(sqlx::Error::Io)? {
        return Ok(());
    }
    let path = Path::new(path);
    match probe_schema(
        SqliteConnectOptions::new().filename(path).read_only(true),
        busy_timeout,
        false,
    )
    .await
    {
        Err(e) if e.sqlite_code() == Some(libsqlite3_sys::SQLITE_READONLY_ROLLBACK) => {
            check_recovered_schema(path, busy_timeout)
                .await
                .map_err(|e| match e {
                    MigrationError::SchemaTooNew { .. } => e,
                    _ => sqlx::Error::Io(std::io::Error::other(format!(
                        "cannot inspect canvas rollback journal: {e}"
                    )))
                    .into(),
                })
        }
        result => result,
    }
}

/// Check the standalone file the import swap will rename. False means absent.
pub async fn check_staged_schema(
    path: &str,
    busy_timeout: Duration,
) -> Result<bool, MigrationError> {
    let path = Path::new(path);
    if !tokio::fs::try_exists(path).await.map_err(sqlx::Error::Io)? {
        return Ok(false);
    }
    for suffix in ["-journal", "-wal"] {
        match tokio::fs::metadata(sidecar(path, suffix)).await {
            Ok(metadata) if metadata.len() > 0 => {
                return Err(sqlx::Error::Protocol(
                    "staged import has a SQLite journal; restage a standalone backup".into(),
                )
                .into());
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(sqlx::Error::Io(e).into()),
        }
    }
    probe_schema(
        SqliteConnectOptions::new()
            .filename(path)
            .immutable(true)
            .read_only(true),
        busy_timeout,
        true,
    )
    .await?;
    Ok(true)
}

fn sidecar(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(suffix);
    name.into()
}

async fn probe_schema(
    options: SqliteConnectOptions,
    busy_timeout: Duration,
    staged: bool,
) -> Result<(), MigrationError> {
    let mut conn = options.busy_timeout(busy_timeout).connect().await?;
    let result = async {
        check_schema(&mut conn).await?;
        if staged {
            validate_staged_canvas(&mut conn).await?;
        }
        Ok::<_, MigrationError>(())
    }
    .await;
    let closed = conn.close().await;
    result?;
    Ok(closed?)
}

async fn validate_staged_canvas(conn: &mut SqliteConnection) -> Result<(), MigrationError> {
    let result: String = sqlx::query_scalar("PRAGMA main.quick_check(1)")
        .fetch_one(&mut *conn)
        .await?;
    let invalid = || {
        sqlx::Error::Protocol(
            "staged import is not an intact canvas database; restage a valid backup".into(),
        )
    };
    if result != "ok" {
        return Err(invalid().into());
    }
    // Ledgerless legacy imports must still have the core canvas schema.
    sqlx::raw_sql(
        "SELECT id, title, status, last_activity, created_at FROM main.agents LIMIT 0; \
         SELECT agent_id, message_json FROM main.agent_history LIMIT 0; \
         SELECT id, to_agent, payload FROM main.messages LIMIT 0; \
         SELECT key, value FROM main.settings LIMIT 0;",
    )
    .execute(conn)
    .await
    .map_err(|_| invalid())?;
    Ok(())
}

async fn check_recovered_schema(path: &Path, busy_timeout: Duration) -> Result<(), MigrationError> {
    // The launcher has stopped the writer; recover only a private copy.
    let path = tokio::fs::canonicalize(path)
        .await
        .map_err(sqlx::Error::Io)?;
    let mut builder = tempfile::Builder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(std::fs::Permissions::from_mode(0o700));
    }
    let scratch = builder
        .prefix(".schema-check-")
        .tempdir_in(path.parent().expect("canonical database has a parent"))
        .map_err(sqlx::Error::Io)?;
    let copy = scratch.path().join("canvas.db");
    let journal = sidecar(&path, "-journal");
    let journal_copy = sidecar(&copy, "-journal");
    let db_before = recovery_file_metadata(&path).await?;
    let journal_before = recovery_file_metadata(&journal).await?;
    let scratch_dir = std::fs::File::open(scratch.path()).map_err(sqlx::Error::Io)?;
    crate::backup::staging_space_io(&scratch_dir, db_before.0.saturating_add(journal_before.0))
        .map_err(sqlx::Error::Io)?;
    copy_recovery_file(&path, &copy, db_before.0).await?;
    copy_recovery_file(&journal, &journal_copy, journal_before.0).await?;
    if recovery_file_metadata(&path).await? != db_before
        || recovery_file_metadata(&journal).await? != journal_before
    {
        return Err(
            sqlx::Error::Protocol("canvas changed during recovery inspection".into()).into(),
        );
    }
    validate_rollback_journal(&journal_copy).await?;
    probe_schema(
        SqliteConnectOptions::new().filename(copy),
        busy_timeout,
        false,
    )
    .await
}

async fn recovery_file_metadata(path: &Path) -> Result<(u64, std::time::SystemTime), sqlx::Error> {
    let meta = tokio::fs::symlink_metadata(path)
        .await
        .map_err(sqlx::Error::Io)?;
    if !meta.is_file() {
        return Err(sqlx::Error::Protocol(
            "canvas recovery needs regular files".into(),
        ));
    }
    Ok((meta.len(), meta.modified().map_err(sqlx::Error::Io)?))
}

async fn copy_recovery_file(from: &Path, to: &Path, size: u64) -> Result<(), sqlx::Error> {
    async {
        let source = tokio::fs::File::open(from).await?;
        let mut dest = tokio::fs::File::create_new(to).await?;
        let copied = tokio::io::copy(&mut source.take(size), &mut dest).await?;
        if copied != size {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "canvas changed during recovery inspection",
            ));
        }
        tokio::io::AsyncWriteExt::flush(&mut dest).await
    }
    .await
    .map_err(sqlx::Error::Io)
}

async fn validate_rollback_journal(path: &Path) -> Result<(), sqlx::Error> {
    const MAGIC: [u8; 8] = *b"\xd9\xd5\x05\xf9\x20\xa1\x63\xd7";
    let mut journal = tokio::fs::File::open(path).await.map_err(sqlx::Error::Io)?;
    let len = journal.metadata().await.map_err(sqlx::Error::Io)?.len();
    let mut header = [0; 8];
    journal
        .read_exact(&mut header)
        .await
        .map_err(sqlx::Error::Io)?;
    if header != MAGIC || len < 28 {
        return Err(sqlx::Error::Protocol(
            "invalid SQLite rollback journal header".into(),
        ));
    }
    journal
        .seek(std::io::SeekFrom::End(-16))
        .await
        .map_err(sqlx::Error::Io)?;
    let name_len = journal.read_u32().await.map_err(sqlx::Error::Io)?;
    let mut trailer = [0; 12];
    journal
        .read_exact(&mut trailer)
        .await
        .map_err(sqlx::Error::Io)?;
    // A super-journal trailer can direct SQLite to paths outside the copy.
    if name_len != 0 && u64::from(name_len) <= len - 16 && trailer[4..] == MAGIC {
        return Err(sqlx::Error::Protocol(
            "cannot check a database with a multi-database rollback journal".into(),
        ));
    }
    Ok(())
}

async fn check_schema(conn: &mut SqliteConnection) -> Result<(), MigrationError> {
    let exists: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM main.sqlite_schema \
         WHERE name = 'schema_migrations' COLLATE NOCASE AND type IN ('table', 'view'))",
    )
    .fetch_one(&mut *conn)
    .await?;
    if exists {
        let found: i64 =
            sqlx::query_scalar("SELECT COALESCE(MAX(id), 0) FROM main.schema_migrations")
                .fetch_one(conn)
                .await?;
        if found > LATEST_MIGRATION_ID {
            return Err(MigrationError::SchemaTooNew {
                found,
                max: LATEST_MIGRATION_ID,
            });
        }
    }
    Ok(())
}

pub async fn run_migrations(pool: &SqlitePool) -> Result<(), MigrationError> {
    {
        let mut conn = pool.acquire().await?;
        check_schema(&mut conn).await?;
    }
    Ok(run_migrations_through(pool, LATEST_MIGRATION_ID).await?)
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
        (
            39,
            include_str!("../../migrations/039_mcp_authorization_waiters.sql"),
        ),
        (
            40,
            include_str!("../../migrations/040_telegram_reply_events.sql"),
        ),
        (
            41,
            include_str!("../../migrations/041_communication_reply_events.sql"),
        ),
        (42, include_str!("../../migrations/042_scenes.sql")),
        (43, include_str!("../../migrations/043_scene_layout.sql")),
        (
            44,
            include_str!("../../migrations/044_skill_step_blocked.sql"),
        ),
        (
            45,
            include_str!("../../migrations/045_navigation_indexes.sql"),
        ),
        (46, include_str!("../../migrations/046_authorization.sql")),
        (retire_claude::ID, ""),
        (48, include_str!("../../migrations/048_scout_overrides.sql")),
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
        if *id == retire_claude::ID {
            retire_claude::run(pool).await?;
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
             CREATE TABLE callbacks (id TEXT PRIMARY KEY, status TEXT, sender_kind TEXT, sender_id TEXT, to_agent TEXT);
             CREATE TABLE integrations (id TEXT PRIMARY KEY, kind TEXT, config TEXT,
                 created_by_id TEXT, created_by_kind TEXT, scope TEXT);
             CREATE TABLE agents (id TEXT PRIMARY KEY, model TEXT, skill_scout_model TEXT);
             CREATE TABLE credentials (id TEXT PRIMARY KEY, owner_user_id TEXT, name TEXT,
                 encrypted_value BLOB, created_at INTEGER);
             CREATE TABLE agent_skills (agent_id TEXT, skill_name TEXT, attached_at INTEGER,
                 attached_by TEXT, last_used_at INTEGER, use_count INTEGER);
             CREATE TABLE skills (id TEXT PRIMARY KEY, model TEXT);
             CREATE TABLE settings (key TEXT PRIMARY KEY, value TEXT NOT NULL);
             CREATE TABLE messages (id TEXT PRIMARY KEY, msg_type TEXT NOT NULL, sender_kind TEXT, sender_id TEXT, to_agent TEXT, created_at INTEGER);",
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
             CREATE TABLE settings (key TEXT PRIMARY KEY, value TEXT NOT NULL);
             CREATE TABLE custom_providers (id TEXT PRIMARY KEY);
             CREATE TABLE callbacks (id TEXT PRIMARY KEY, status TEXT, sender_kind TEXT, sender_id TEXT, to_agent TEXT);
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
             CREATE TABLE callbacks (id TEXT PRIMARY KEY, status TEXT, sender_kind TEXT, sender_id TEXT, to_agent TEXT);
             CREATE TABLE integrations (id TEXT PRIMARY KEY, kind TEXT, config TEXT,
                 created_by_id TEXT, created_by_kind TEXT, scope TEXT);
             CREATE TABLE messages (id TEXT PRIMARY KEY, msg_type TEXT NOT NULL, sender_kind TEXT, sender_id TEXT, to_agent TEXT, created_at INTEGER);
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
