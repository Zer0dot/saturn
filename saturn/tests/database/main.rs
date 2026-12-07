use saturn::db::{run_migrations, LATEST_MIGRATION_ID};
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions};
use sqlx::{ConnectOptions, Connection, SqlitePool};
use std::fs::{read, write};
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;

async fn canvas(path: &Path, journal: SqliteJournalMode) -> SqlitePool {
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(
            SqliteConnectOptions::new()
                .filename(path)
                .create_if_missing(true)
                .journal_mode(journal),
        )
        .await
        .unwrap();
    run_migrations(&pool).await.unwrap();
    sqlx::query("INSERT INTO agents (id, title, created_at, last_activity, status) VALUES ('test', 'Fixture', 0, 0, 'executing')")
        .execute(&pool)
        .await
        .unwrap();
    pool
}

async fn add_future_migration(pool: &SqlitePool) -> i64 {
    let found = LATEST_MIGRATION_ID + 1;
    sqlx::query("INSERT INTO schema_migrations (id, applied_at) VALUES (?, 123)")
        .bind(found)
        .execute(pool)
        .await
        .unwrap();
    found
}

fn runtime_with_path(dir: &Path, db_path: &str) -> Command {
    write(
        dir.join("saturn.toml"),
        format!(
            r#"
[database]
path = "{db_path}"
[workspace]
enabled = false
[uploads]
enabled = false
[skills]
enabled = false
[api]
host = "127.0.0.1"
[selfhost]
native = true
operator_token = "disposable-test-operator-capability"
[session]
secret = "disposable-test-session-secret-key"
[credentials]
key = "disposable-test-credential-secret-key"
"#
        ),
    )
    .unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_saturn"));
    command
        .current_dir(dir)
        .env_clear()
        .args(["-p", "0"])
        .kill_on_drop(true);
    command
}

fn runtime(dir: &Path) -> Command {
    runtime_with_path(dir, "canvas.db")
}

async fn runtime_output(mut command: Command) -> std::process::Output {
    tokio::time::timeout(Duration::from_secs(30), command.output())
        .await
        .expect("runtime did not exit")
        .unwrap()
}

async fn assert_startup_refuses(dir: &Path, path: &str, found: i64) {
    let result = runtime_output(runtime(dir)).await;
    assert!(!result.status.success());
    let stderr = String::from_utf8_lossy(&result.stderr);
    assert!(
        stderr.contains(&format!(
            "canvas database schema {found} is newer than this binary supports ({LATEST_MIGRATION_ID})"
        )) && stderr.contains(path),
        "unexpected startup error: {stderr}"
    );
    assert!(!dir.join("user.db").exists());
}

#[tokio::test]
async fn startup_refuses_a_newer_installed_or_staged_canvas_before_the_swap() {
    for newer in ["canvas.db", "canvas.db.import"] {
        let dir = tempfile::tempdir().unwrap();
        let files = ["canvas.db", "canvas.db.import"].map(|name| dir.path().join(name));
        for file in &files {
            let pool = canvas(file, SqliteJournalMode::Delete).await;
            if file.ends_with(newer) {
                add_future_migration(&pool).await;
            }
            pool.close().await;
        }
        let before = files.each_ref().map(|file| read(file).unwrap());

        assert_startup_refuses(dir.path(), newer, LATEST_MIGRATION_ID + 1).await;

        for (file, expected) in files.into_iter().zip(before) {
            assert_eq!(read(file).unwrap(), expected);
        }
    }
}

#[tokio::test]
async fn startup_detects_a_newer_migration_committed_only_to_the_wal() {
    let dir = tempfile::tempdir().unwrap();
    let live = dir.path().join("canvas.db");
    let wal = dir.path().join("canvas.db-wal");
    let pool = canvas(&live, SqliteJournalMode::Wal).await;
    sqlx::query("PRAGMA wal_checkpoint(TRUNCATE)")
        .execute(&pool)
        .await
        .unwrap();
    let before = read(&live).unwrap();
    let found = add_future_migration(&pool).await;
    let wal_before = read(&wal).unwrap();
    assert!(!wal_before.is_empty());

    assert_startup_refuses(dir.path(), "canvas.db", found).await;

    // SQLite may touch shared-memory bookkeeping, not the DB or WAL data.
    assert_eq!(read(live).unwrap(), before);
    assert_eq!(read(wal).unwrap(), wal_before);
    pool.close().await;
}

async fn assert_startup_serves(mut command: Command) {
    let mut child = command.stdout(Stdio::piped()).spawn().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap()).lines();
    tokio::time::timeout(Duration::from_secs(30), async {
        while let Some(line) = stdout.next_line().await.unwrap() {
            if line.contains("HTTP API listening on") {
                return;
            }
        }
        panic!("runtime exited before binding the canvas API");
    })
    .await
    .expect("runtime did not bind the canvas API");
    child.kill().await.unwrap();
}

#[tokio::test]
async fn startup_can_restore_a_compatible_import_over_a_corrupt_canvas() {
    let dir = tempfile::tempdir().unwrap();
    let live = dir.path().join("canvas.db");
    let staged = dir.path().join("canvas.db.import");
    write(&live, b"not a SQLite database").unwrap();
    canvas(&staged, SqliteJournalMode::Delete)
        .await
        .close()
        .await;
    assert_startup_serves(runtime(dir.path())).await;

    assert!(!staged.exists());
    let restored = SqlitePoolOptions::new()
        .connect_with(SqliteConnectOptions::new().filename(live).read_only(true))
        .await
        .unwrap();
    let title: String = sqlx::query_scalar("SELECT title FROM agents WHERE id = 'test'")
        .fetch_one(&restored)
        .await
        .unwrap();
    assert_eq!(title, "Fixture");
    restored.close().await;
}

#[tokio::test]
async fn startup_rejects_disk_uris_before_touching_the_database() {
    let dir = tempfile::tempdir().unwrap();
    let live = dir.path().join("canvas.db");
    let pool = canvas(&live, SqliteJournalMode::Delete).await;
    add_future_migration(&pool).await;
    pool.close().await;
    let before = read(&live).unwrap();
    for uri in [
        "file:canvas.db?mode=rw",
        "file:canvas.db?mode=memory&mode=rw",
    ] {
        let result = runtime_output(runtime_with_path(dir.path(), uri)).await;
        assert!(!result.status.success());
        let stderr = String::from_utf8_lossy(&result.stderr);
        assert!(
            stderr.contains("[database] path must be a filesystem path"),
            "{stderr}"
        );
        assert_eq!(read(&live).unwrap(), before);
    }
}

#[tokio::test]
async fn startup_accepts_a_named_in_memory_sqlite_uri() {
    let dir = tempfile::tempdir().unwrap();
    assert_startup_serves(runtime_with_path(
        dir.path(),
        "file:test?mode=memory&cache=shared",
    ))
    .await;
    assert!(!dir.path().join("user.db").exists());
}

async fn hot_rollback_fixture(live: &Path, future: Option<i64>) {
    let source = tempfile::tempdir().unwrap();
    let seed_path = source.path().join("canvas.db");
    let pool = canvas(&seed_path, SqliteJournalMode::Delete).await;
    if let Some(id) = future {
        sqlx::query("INSERT INTO schema_migrations VALUES (?, 123)")
            .bind(id)
            .execute(&pool)
            .await
            .unwrap();
    }
    sqlx::raw_sql(
        "CREATE TABLE crash_spill (payload BLOB); \
         WITH RECURSIVE n(x) AS (VALUES(1) UNION ALL SELECT x+1 FROM n WHERE x<32) \
         INSERT INTO crash_spill SELECT randomblob(4096) FROM n;",
    )
    .execute(&pool)
    .await
    .unwrap();
    pool.close().await;
    let committed = read(&seed_path).unwrap();
    let mut conn = SqliteConnectOptions::new()
        .filename(&seed_path)
        .connect()
        .await
        .unwrap();
    sqlx::raw_sql(
        "PRAGMA cache_size = 2; PRAGMA cache_spill = ON; PRAGMA synchronous = FULL; \
         BEGIN; DELETE FROM schema_migrations WHERE id = (SELECT MAX(id) FROM schema_migrations); \
         UPDATE crash_spill SET payload = zeroblob(4096);",
    )
    .execute(&mut conn)
    .await
    .unwrap();
    // Snapshot the spilled pages and hot journal without closing the transaction.
    std::fs::copy(&seed_path, live).unwrap();
    std::fs::copy(
        source.path().join("canvas.db-journal"),
        live.with_file_name("canvas.db-journal"),
    )
    .unwrap();
    assert!(
        read(live).unwrap() != committed,
        "fixture did not spill pages"
    );
    conn.close().await.unwrap();
}

#[tokio::test]
async fn startup_checks_recovered_migration_ledger_without_touching_a_newer_canvas() {
    let future = LATEST_MIGRATION_ID + 1;
    for newer in [None, Some(future)] {
        let dir = tempfile::tempdir().unwrap();
        let live = dir.path().join("canvas.db");
        let journal = dir.path().join("canvas.db-journal");
        hot_rollback_fixture(&live, newer).await;
        let dirty = read(&live).unwrap();
        let hot = read(&journal).unwrap();
        if let Some(id) = newer {
            assert_startup_refuses(dir.path(), "canvas.db", id).await;
            assert_eq!(read(&live).unwrap(), dirty);
            assert_eq!(read(&journal).unwrap(), hot);
        } else {
            assert_startup_serves(runtime(dir.path())).await;
            assert!(!journal.exists());
        }
    }
}

#[tokio::test]
async fn startup_rejects_staging_that_depends_on_a_wal_before_installing_it() {
    let dir = tempfile::tempdir().unwrap();
    let live = dir.path().join("canvas.db");
    let staged = dir.path().join("canvas.db.import");
    let wal = dir.path().join("canvas.db.import-wal");
    canvas(&live, SqliteJournalMode::Delete).await.close().await;
    let pool = canvas(&staged, SqliteJournalMode::Wal).await;
    let found = add_future_migration(&pool).await;
    sqlx::query("PRAGMA wal_checkpoint(TRUNCATE)")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("DELETE FROM schema_migrations WHERE id = ?")
        .bind(found)
        .execute(&pool)
        .await
        .unwrap();
    let before = [
        read(&live).unwrap(),
        read(&staged).unwrap(),
        read(&wal).unwrap(),
    ];

    let result = runtime_output(runtime(dir.path())).await;
    assert!(!result.status.success());
    let stderr = String::from_utf8_lossy(&result.stderr);
    assert!(stderr.contains("restage a standalone backup"), "{stderr}");
    for (path, expected) in [live, staged, wal].into_iter().zip(before) {
        assert!(
            read(path).unwrap() == expected,
            "staged swap changed a file"
        );
    }
    pool.close().await;
}

#[tokio::test]
async fn startup_does_not_replay_a_journal_referencing_an_external_super_journal() {
    use std::io::Write;

    let dir = tempfile::tempdir().unwrap();
    let live = dir.path().join("canvas.db");
    hot_rollback_fixture(&live, Some(LATEST_MIGRATION_ID + 1)).await;
    let super_journal = dir.path().join("super-journal");
    write(&super_journal, b"").unwrap();
    let name = super_journal.to_str().unwrap().as_bytes();
    let journal = dir.path().join("canvas.db-journal");
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(&journal)
        .unwrap();
    file.write_all(name).unwrap();
    file.write_all(&(name.len() as u32).to_be_bytes()).unwrap();
    file.write_all(
        &name
            .iter()
            .map(|b| u32::from(*b))
            .sum::<u32>()
            .to_be_bytes(),
    )
    .unwrap();
    file.write_all(b"\xd9\xd5\x05\xf9\x20\xa1\x63\xd7").unwrap();
    drop(file);
    let before = read(&live).unwrap();
    let before_journal = read(&journal).unwrap();

    let result = runtime_output(runtime(dir.path())).await;
    assert!(!result.status.success());
    let stderr = String::from_utf8_lossy(&result.stderr);
    assert!(
        stderr.contains("multi-database rollback journal"),
        "{stderr}"
    );
    assert!(read(live).unwrap() == before, "database changed");
    assert!(
        read(journal).unwrap() == before_journal,
        "rollback journal changed"
    );
    assert!(super_journal.exists());
}

#[tokio::test]
async fn startup_preserves_installed_and_staged_files_when_staging_is_incomplete() {
    let dir = tempfile::tempdir().unwrap();
    let live = dir.path().join("canvas.db");
    let staged = dir.path().join("canvas.db.import");
    write(&live, b"corrupt installed canvas").unwrap();
    let mut conn = SqliteConnectOptions::new()
        .filename(&staged)
        .create_if_missing(true)
        .connect()
        .await
        .unwrap();
    sqlx::query("CREATE TABLE agents (id TEXT, title TEXT, status TEXT, last_activity INTEGER, created_at INTEGER)")
        .execute(&mut conn).await.unwrap();
    conn.close().await.unwrap();
    let before = read(&staged).unwrap();

    let result = runtime_output(runtime(dir.path())).await;
    assert!(!result.status.success());
    let stderr = String::from_utf8_lossy(&result.stderr);
    assert!(
        stderr.contains("staged import is not an intact canvas database"),
        "{stderr}"
    );
    assert_eq!(read(live).unwrap(), b"corrupt installed canvas");
    assert_eq!(read(staged).unwrap(), before);
    assert!(!dir.path().join("user.db").exists());
}

#[tokio::test]
async fn startup_can_restore_a_legacy_canvas_without_a_migration_ledger() {
    let dir = tempfile::tempdir().unwrap();
    let staged = dir.path().join("canvas.db.import");
    let mut conn = SqliteConnectOptions::new()
        .filename(&staged)
        .create_if_missing(true)
        .connect()
        .await
        .unwrap();
    sqlx::raw_sql(include_str!("../../migrations/001_initial.sql"))
        .execute(&mut conn)
        .await
        .unwrap();
    sqlx::query("INSERT INTO agents (id, title, created_at, last_activity) VALUES ('legacy', 'Legacy', 0, 0)")
        .execute(&mut conn).await.unwrap();
    conn.close().await.unwrap();

    assert_startup_serves(runtime(dir.path())).await;

    assert!(!staged.exists());
    let mut live = SqliteConnectOptions::new()
        .filename(dir.path().join("canvas.db"))
        .read_only(true)
        .connect()
        .await
        .unwrap();
    let head: i64 = sqlx::query_scalar("SELECT MAX(id) FROM schema_migrations")
        .fetch_one(&mut live)
        .await
        .unwrap();
    let title: String = sqlx::query_scalar("SELECT title FROM agents WHERE id = 'legacy'")
        .fetch_one(&mut live)
        .await
        .unwrap();
    assert_eq!(head, LATEST_MIGRATION_ID);
    assert_eq!(title, "Legacy");
    live.close().await.unwrap();
}

#[tokio::test]
async fn startup_preserves_canvas_and_staging_when_journal_recovery_is_uncertain() {
    use std::io::Write;

    let dir = tempfile::tempdir().unwrap();
    let live = dir.path().join("canvas.db");
    let journal = dir.path().join("canvas.db-journal");
    let staged = dir.path().join("canvas.db.import");
    hot_rollback_fixture(&live, Some(LATEST_MIGRATION_ID + 1)).await;
    std::fs::OpenOptions::new()
        .write(true)
        .open(&journal)
        .unwrap()
        .write_all(b"damaged!")
        .unwrap();
    canvas(&staged, SqliteJournalMode::Delete)
        .await
        .close()
        .await;
    let files = [live, journal, staged];
    let before = files.each_ref().map(|file| read(file).unwrap());

    let result = runtime_output(runtime(dir.path())).await;
    assert!(!result.status.success());
    let stderr = String::from_utf8_lossy(&result.stderr);
    assert!(
        stderr.contains("invalid SQLite rollback journal header"),
        "{stderr}"
    );
    for (file, expected) in files.into_iter().zip(before) {
        assert!(
            read(file).unwrap() == expected,
            "startup changed a recovery file"
        );
    }
}
