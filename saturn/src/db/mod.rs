mod checkpoint;
pub mod models;
pub mod ops;
mod retire_claude;
pub mod user_store;
mod watcher_priority_upgrade;
pub(crate) use retire_claude::scrub_retired_login;

#[cfg(test)]
mod migration_ladder;

use crate::config::DatabaseConfig;
use sqlx::query::QueryAs;
use sqlx::sqlite::{
    SqliteArguments, SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteRow,
    SqliteSynchronous,
};
use sqlx::{ConnectOptions, Connection, Sqlite, SqliteConnection};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncSeekExt};

pub use checkpoint::run_checkpointer;
pub use models::*;
pub use ops::*;
pub use sqlx::SqlitePool;

/// Options for every runtime connection to a canvas or user-store file.
pub(crate) fn connect_options(path: &str, busy_timeout: Duration) -> SqliteConnectOptions {
    SqliteConnectOptions::new()
        .filename(path)
        .create_if_missing(true)
        .journal_mode(SqliteJournalMode::Wal)
        // Safe under WAL: an OS crash may drop the newest commits, never corrupt.
        .synchronous(SqliteSynchronous::Normal)
        .foreign_keys(true)
        .busy_timeout(busy_timeout)
        // [`run_checkpointer`] keeps the log far below this.
        .pragma("wal_autocheckpoint", checkpoint::BACKSTOP_PAGES.to_string())
        .pragma("journal_size_limit", checkpoint::LOG_BYTES.to_string())
        .statement_cache_capacity(512)
}

/// The row of a `RETURNING` write, stepped to completion: `fetch_one` stops
/// at the row and drops the error when an autocommit write fails to commit.
pub(crate) async fn returning_row<'q, 'c, E, T>(
    query: QueryAs<'q, Sqlite, T, SqliteArguments<'q>>,
    executor: E,
) -> Result<Option<T>, sqlx::Error>
where
    E: sqlx::Executor<'c, Database = Sqlite>,
    T: for<'r> sqlx::FromRow<'r, SqliteRow> + Send + Unpin,
{
    Ok(query.fetch_all(executor).await?.pop())
}

pub async fn create_pool(config: &DatabaseConfig) -> Result<SqlitePool, sqlx::Error> {
    let timeout = Duration::from_secs(config.busy_timeout_secs);
    SqlitePoolOptions::new()
        .max_connections(config.max_connections)
        .connect_with(connect_options(&config.path, timeout))
        .await
}

/// Highest canvas migration id this binary supports. The SQL and data
/// migrations in [`run_migrations`] must match this ceiling.
pub const LATEST_MIGRATION_ID: i64 = 51;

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

    macro_rules! sql {
        ($id:literal, $file:literal) => {
            ($id, include_str!(concat!("../../migrations/", $file)))
        };
    }
    let migrations: &[(i64, &str)] = &[
        sql!(1, "001_initial.sql"),
        sql!(2, "002_skills.sql"),
        sql!(3, "003_skill_scout.sql"),
        sql!(4, "004_credential_fk_linkage.sql"),
        sql!(5, "005_custom_providers.sql"),
        sql!(6, "006_reasoning_effort.sql"),
        sql!(7, "007_callback_resolution.sql"),
        sql!(8, "008_asked_questions_index.sql"),
        sql!(9, "009_github_app.sql"),
        sql!(10, "010_github_repo_pool.sql"),
        sql!(11, "011_github_agent_repo.sql"),
        sql!(12, "012_github_app_registration.sql"),
        sql!(13, "013_batched_ask_user.sql"),
        sql!(14, "014_agent_history_seq.sql"),
        sql!(15, "015_sessions.sql"),
        sql!(16, "016_concrete_model_ids.sql"),
        sql!(17, "017_github_pat.sql"),
        sql!(18, "018_message_urgency.sql"),
        sql!(19, "019_agent_avatars.sql"),
        sql!(20, "020_agent_host_grant.sql"),
        sql!(21, "021_codex_oauth.sql"),
        sql!(22, "022_skill_attachments.sql"),
        sql!(23, "023_skill_scout_reasoning_effort.sql"),
        sql!(24, "024_rtk_savings.sql"),
        sql!(25, "025_history_order.sql"),
        sql!(26, "026_callback_reminder_deferral.sql"),
        sql!(27, "027_history_origin.sql"),
        sql!(28, "028_claude_oauth.sql"),
        sql!(29, "029_ask_exchanges.sql"),
        (WATCHER_PRIORITY_MIGRATION_ID, ""),
        sql!(31, "031_user_store_prep.sql"),
        sql!(32, "032_callback_skill.sql"),
        sql!(33, "033_agent_model_tier.sql"),
        sql!(34, "034_tool_catalog.sql"),
        sql!(35, "035_approval_decisions.sql"),
        sql!(36, "036_approval_stage.sql"),
        sql!(37, "037_approval_manifest.sql"),
        sql!(38, "038_mcp_oauth.sql"),
        sql!(39, "039_mcp_authorization_waiters.sql"),
        sql!(40, "040_telegram_reply_events.sql"),
        sql!(41, "041_communication_reply_events.sql"),
        sql!(42, "042_scenes.sql"),
        sql!(43, "043_scene_layout.sql"),
        sql!(44, "044_skill_step_blocked.sql"),
        sql!(45, "045_navigation_indexes.sql"),
        sql!(46, "046_authorization.sql"),
        (retire_claude::ID, ""),
        sql!(48, "048_scout_overrides.sql"),
        sql!(49, "049_live_row_indexes.sql"),
        sql!(50, "050_thinking_exclusions.sql"),
        sql!(51, "051_prefix_epochs.sql"),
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

/// One connection, so every query sees the same in-memory database.
#[cfg(test)]
pub(crate) async fn memory_pool() -> SqlitePool {
    SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(SqliteConnectOptions::new().filename(":memory:"))
        .await
        .unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `RETURNING` yields its row before an autocommit write commits.
    #[tokio::test]
    async fn autocommit_returning_writes_report_a_failed_commit() {
        let pool = crate::test_support::pool().await;
        let agent = crate::test_support::agent(&pool, "parent").await;
        sqlx::raw_sql(
            "ATTACH ':memory:' AS us;
             CREATE TABLE us.canvases (id, name, created_at);
             CREATE TABLE us.canvas_members (canvas_id, user_id, role);
             INSERT INTO us.canvases VALUES ('default', 'Old', 0);",
        )
        .execute(&pool)
        .await
        .unwrap();
        let mut conn = pool.acquire().await.unwrap();
        conn.lock_handle().await.unwrap().set_commit_hook(|| false);
        drop(conn);

        let callback = NewCallback::new(&MessageSender::System, Some(&agent.id), 0);
        let title = &agent.title;
        for (write, error) in [
            ("callback", create_callback(&pool, callback).await.err()),
            (
                "fork",
                create_ephemeral_agent(
                    &pool, title, None, None, None, None, None, None, &agent.id, None,
                )
                .await
                .err(),
            ),
            (
                "installation",
                save_github_installation(&pool, 1, "o", None, "s", "b", None, None, None)
                    .await
                    .err(),
            ),
            (
                "app",
                save_github_app(&pool, 1, "s", None, b"key", None, None, None, None, None)
                    .await
                    .err(),
            ),
            (
                "canvas name",
                rename_canvas(&pool, "default", "system", "New", true)
                    .await
                    .err(),
            ),
        ] {
            let error = error.unwrap_or_else(|| panic!("{write} reported success"));
            assert!(
                error.to_string().contains("constraint failed"),
                "{write}: {error}"
            );
        }
    }

    #[tokio::test]
    async fn hot_scans_use_their_live_row_indexes() {
        let pool = memory_pool().await;
        run_migrations(&pool).await.unwrap();
        // TODO: EXPLAIN callbacks.rs's own statements once it exports them.
        let retract =
            "DELETE FROM messages WHERE callback_id = ? AND msg_type = 'system' AND processed = 0";
        let ping = "SELECT m.payload FROM callbacks c
             LEFT JOIN messages m ON m.callback_id = c.id AND m.msg_type = 'callback_request'
             WHERE c.to_agent = ? AND c.status = 'pending'";
        for (sql, step) in [
            (GRAPH_NODES_SQL, "SCAN agents USING INDEX idx_agents_live"),
            (
                IDLE_WORKSTREAMS_SQL,
                "SEARCH a USING INDEX idx_agents_live_workstream (workstream>?)",
            ),
            (
                retract,
                "SEARCH messages USING INDEX idx_messages_callback (callback_id=?)",
            ),
            (
                ping,
                "SEARCH m USING INDEX idx_messages_callback (callback_id=?) LEFT-JOIN",
            ),
        ] {
            let plan: Vec<(i64, i64, i64, String)> =
                sqlx::query_as(&format!("EXPLAIN QUERY PLAN {sql}"))
                    .fetch_all(&pool)
                    .await
                    .unwrap();
            assert!(plan.iter().any(|row| row.3 == step), "{sql}\n{plan:?}");
        }
    }

    #[tokio::test]
    async fn every_runtime_connection_shares_the_log_settings() {
        let dir = tempfile::tempdir().unwrap();
        let database = DatabaseConfig {
            path: dir.path().join("canvas.db").to_string_lossy().into_owned(),
            ..Default::default()
        };
        let store = dir.path().join("user.db").to_string_lossy().into_owned();
        let canvas = create_pool(&database).await.unwrap();
        let attached = user_store::open(&database, Some(&store), "default")
            .await
            .unwrap();
        let mut held = Vec::new();
        for (pool, schemas) in [(&canvas, &["main"][..]), (&attached, &["main", "us"])] {
            for _ in 0..2 {
                held.push((pool.acquire().await.unwrap().detach(), schemas));
            }
        }
        let direct = connect_options(&store, Duration::from_secs(1));
        held.push((direct.connect().await.unwrap(), &["main"][..]));
        for (conn, schemas) in &mut held {
            let backstop: i64 = sqlx::query_scalar("PRAGMA wal_autocheckpoint")
                .fetch_one(&mut *conn)
                .await
                .unwrap();
            assert_eq!(backstop, i64::from(checkpoint::BACKSTOP_PAGES));
            for schema in schemas.iter() {
                let pragma = |name: &str| format!("PRAGMA {schema}.{name}");
                let mode: String = sqlx::query_scalar(&pragma("journal_mode"))
                    .fetch_one(&mut *conn)
                    .await
                    .unwrap();
                let sync: i64 = sqlx::query_scalar(&pragma("synchronous"))
                    .fetch_one(&mut *conn)
                    .await
                    .unwrap();
                let limit: i64 = sqlx::query_scalar(&pragma("journal_size_limit"))
                    .fetch_one(&mut *conn)
                    .await
                    .unwrap();
                let expected = ("wal", 1, checkpoint::LOG_BYTES as i64);
                assert_eq!((mode.as_str(), sync, limit), expected, "{schema}");
            }
        }
    }

    #[tokio::test]
    async fn history_order_upgrade_preserves_rows_and_matches_import_schema_version() {
        let pool = memory_pool().await;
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
        let pool = memory_pool().await;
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
}
