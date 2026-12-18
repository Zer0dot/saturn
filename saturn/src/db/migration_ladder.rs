//! Upgrade ladder: for every migration N, a DB built to N (each step's
//! fixture rows inserted at that step's schema) must reach head through
//! [`run_migrations`] with its fixture data intact and the fresh-head schema.
//!
//! Fixtures live in `tests/fixtures/migrations/NNN.sql`: setup SQL, a
//! `-- expect` line, then queries that must each return the integer 1 at head.
//! Every migration id up to [`LATEST_MIGRATION_ID`] needs one.

use super::*;
use std::collections::BTreeMap;
use std::path::Path;

struct Fixture {
    setup: String,
    expect: Vec<String>,
}

fn numbered_files(dir: &str) -> BTreeMap<i64, String> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join(dir);
    let mut out = BTreeMap::new();
    for entry in std::fs::read_dir(&dir).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        if !name.ends_with(".sql") {
            continue;
        }
        let id: i64 = name[..3]
            .parse()
            .unwrap_or_else(|_| panic!("{name}: expected NNN prefix"));
        let prev = out.insert(id, std::fs::read_to_string(&path).unwrap());
        assert!(prev.is_none(), "{}: duplicate id {id}", dir.display());
    }
    out
}

fn fixtures() -> BTreeMap<i64, Fixture> {
    numbered_files("tests/fixtures/migrations")
        .into_iter()
        .map(|(id, text)| {
            let (setup, expect) = text
                .split_once("\n-- expect\n")
                .unwrap_or_else(|| panic!("fixture {id:03}: missing `-- expect` line"));
            let expect: Vec<String> = expect
                .split(';')
                .map(|q| {
                    q.lines()
                        .filter(|l| !l.trim_start().starts_with("--"))
                        .collect::<Vec<_>>()
                        .join("\n")
                })
                .filter(|q| !q.trim().is_empty())
                .collect();
            assert!(!expect.is_empty(), "fixture {id:03}: no expectations");
            (
                id,
                Fixture {
                    setup: setup.to_string(),
                    expect,
                },
            )
        })
        .collect()
}

async fn memory_pool() -> SqlitePool {
    SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(
            SqliteConnectOptions::new()
                .filename(":memory:")
                .foreign_keys(true),
        )
        .await
        .unwrap()
}

async fn schema(pool: &SqlitePool) -> Vec<(String, String, Option<String>)> {
    sqlx::query_as(
        "SELECT type, name, sql FROM sqlite_master WHERE name NOT LIKE 'sqlite_%' ORDER BY type, name",
    )
    .fetch_all(pool)
    .await
    .unwrap()
}

async fn max_applied(pool: &SqlitePool) -> i64 {
    sqlx::query_scalar("SELECT COALESCE(MAX(id), 0) FROM schema_migrations")
        .fetch_one(pool)
        .await
        .unwrap()
}

#[test]
fn every_migration_has_a_fixture() {
    let sql = numbered_files("migrations");
    let fixtures = fixtures();
    let ids: Vec<i64> = (1..=LATEST_MIGRATION_ID).collect();
    assert!(
        sql.keys().all(|id| ids.contains(id)),
        "a migrations/*.sql id exceeds LATEST_MIGRATION_ID ({LATEST_MIGRATION_ID})"
    );
    let missing: Vec<i64> = ids
        .iter()
        .copied()
        .filter(|id| !fixtures.contains_key(id))
        .collect();
    assert!(
        missing.is_empty(),
        "add tests/fixtures/migrations/NNN.sql for migration(s) {missing:?}"
    );
    assert_eq!(
        fixtures.keys().copied().collect::<Vec<_>>(),
        ids,
        "fixture ids must be exactly 1..=LATEST_MIGRATION_ID"
    );
}

#[tokio::test]
async fn every_migration_upgrades_to_head_preserving_fixture_data() {
    let sql = numbered_files("migrations");
    let fixtures = fixtures();
    let fresh = memory_pool().await;
    run_migrations(&fresh).await.unwrap();
    let head = schema(&fresh).await;

    for start in 1..=LATEST_MIGRATION_ID {
        let pool = memory_pool().await;
        sqlx::query(
            "CREATE TABLE schema_migrations (id INTEGER PRIMARY KEY, applied_at INTEGER NOT NULL)",
        )
        .execute(&pool)
        .await
        .unwrap();
        for step in 1..=start {
            match sql.get(&step) {
                Some(migration) => {
                    sqlx::raw_sql(migration).execute(&pool).await.unwrap();
                    if step < FIRST_SELF_RECORDING_SQL {
                        sqlx::query("INSERT INTO schema_migrations (id, applied_at) VALUES (?, 0)")
                            .bind(step)
                            .execute(&pool)
                            .await
                            .unwrap();
                    }
                }
                // Code-only data migration: only reachable via the runner.
                None => {
                    run_migrations_through(&pool, step).await.unwrap();
                    assert_eq!(
                        max_applied(&pool).await,
                        step,
                        "data migration {step} is not the last pending one; extend the ladder"
                    );
                }
            }
            let fixture = &fixtures[&step];
            sqlx::raw_sql(&fixture.setup)
                .execute(&pool)
                .await
                .unwrap_or_else(|e| panic!("fixture {step:03} setup at schema {step}: {e}"));
        }

        run_migrations(&pool)
            .await
            .unwrap_or_else(|e| panic!("upgrade from {start}: {e}"));
        assert_eq!(max_applied(&pool).await, LATEST_MIGRATION_ID);
        assert_eq!(
            schema(&pool).await,
            head,
            "schema after upgrade from {start} differs from a fresh head DB"
        );
        for step in 1..=start {
            for query in &fixtures[&step].expect {
                let ok: Result<i64, _> = sqlx::query_scalar(query).fetch_one(&pool).await;
                assert!(
                    matches!(ok, Ok(1)),
                    "fixture {step:03} after upgrade from {start}: {} => {ok:?}",
                    query.trim()
                );
            }
        }
    }
}

#[tokio::test]
async fn newer_schema_refuses_before_applying_pending_migrations() {
    let pool = memory_pool().await;
    run_migrations_through(&pool, 1).await.unwrap();
    let found = LATEST_MIGRATION_ID + 2;
    sqlx::query("INSERT INTO schema_migrations VALUES (?, 123), (?, 456)")
        .bind(LATEST_MIGRATION_ID + 1)
        .bind(found)
        .execute(&pool)
        .await
        .unwrap();
    let before = schema(&pool).await;
    let ledger = || {
        sqlx::query_as::<_, (i64, i64)>("SELECT id, applied_at FROM schema_migrations ORDER BY id")
            .fetch_all(&pool)
    };
    let before_ledger = ledger().await.unwrap();

    assert!(matches!(
        run_migrations(&pool).await,
        Err(MigrationError::SchemaTooNew { found: actual, max: LATEST_MIGRATION_ID }) if actual == found
    ));
    assert_eq!(schema(&pool).await, before);
    assert_eq!(ledger().await.unwrap(), before_ledger);
}

/// DDL and ledger-write failures must both roll back the entire upgrade.
/// Close/reopen models process death before a clean, idempotent restart.
#[tokio::test]
async fn model_tier_migration_crash_rolls_back_and_preserves_legacy_pins() {
    let root = tempfile::tempdir().unwrap();
    for (trigger, fault) in [
        (
            "agent_model_binding_update",
            "CREATE TRIGGER agent_model_binding_update BEFORE UPDATE ON agents BEGIN SELECT 1; END;",
        ),
        (
            "reject_tier_marker",
            "CREATE TRIGGER reject_tier_marker BEFORE INSERT ON schema_migrations WHEN NEW.id = 33 BEGIN SELECT RAISE(ABORT, 'injected marker failure'); END;",
        ),
    ] {
    let options = SqliteConnectOptions::new()
        .filename(root.path().join(format!("{trigger}.db")))
        .create_if_missing(true);
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(options.clone())
        .await
        .unwrap();
    run_migrations_through(&pool, 32).await.unwrap();
    for alias in ["cheap", "normal", "powerful"] {
        sqlx::query(
            "INSERT INTO agents (id,title,model,last_activity,created_at) VALUES (?,?,?,0,0)",
        )
        .bind(alias)
        .bind(alias)
        .bind(alias)
        .execute(&pool)
        .await
        .unwrap();
    }
    sqlx::raw_sql(fault).execute(&pool).await.unwrap();
    let before = schema(&pool).await;
    assert!(run_migrations(&pool).await.is_err());
    pool.close().await;
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(options)
        .await
        .unwrap();
    assert_eq!(schema(&pool).await, before, "fault: {trigger}");
    assert_eq!(max_applied(&pool).await, 32);
    sqlx::raw_sql(&format!("DROP TRIGGER {trigger};"))
        .execute(&pool)
        .await
        .unwrap();
    run_migrations(&pool).await.unwrap();
    assert_eq!(max_applied(&pool).await, LATEST_MIGRATION_ID);
    run_migrations(&pool).await.unwrap();
    for alias in ["cheap", "normal", "powerful"] {
        let row: (String, Option<String>) =
            sqlx::query_as("SELECT model,model_tier FROM agents WHERE id=?")
                .bind(alias)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(row, (alias.to_owned(), None));
    }
    assert!(
        sqlx::query("UPDATE agents SET model_tier='cheap' WHERE id='cheap'")
            .execute(&pool)
            .await
            .is_err()
    );
    assert!(
        sqlx::query("UPDATE agents SET model=NULL,model_tier='typo' WHERE id='cheap'")
            .execute(&pool)
            .await
            .is_err()
    );
    sqlx::query("UPDATE agents SET model=NULL,model_tier='cheap' WHERE id='cheap'")
        .execute(&pool)
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn catalog_marker_failure_rolls_back_shapes_and_can_retry() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = DatabaseConfig {
        path: dir.path().join("ladder.db").to_string_lossy().into_owned(),
        ..Default::default()
    };
    let pool = create_pool(&cfg).await.unwrap();
    run_migrations_through(&pool, 33).await.unwrap();
    sqlx::query("CREATE TRIGGER fail_catalog BEFORE INSERT ON schema_migrations WHEN NEW.id=34 BEGIN SELECT RAISE(ABORT,'fixture'); END").execute(&pool).await.unwrap();
    assert!(run_migrations(&pool).await.is_err());
    pool.close().await;
    let pool = create_pool(&cfg).await.unwrap();
    assert_eq!(max_applied(&pool).await, 33);
    let partial:i64=sqlx::query_scalar("SELECT COUNT(*) FROM sqlite_master WHERE name IN ('tool_packages','tool_pins','tool_local_uses','tool_applied_notices','tool_pin_notices')").fetch_one(&pool).await.unwrap();
    assert_eq!(partial, 0);
    sqlx::query("DROP TRIGGER fail_catalog")
        .execute(&pool)
        .await
        .unwrap();
    run_migrations(&pool).await.unwrap();
}

#[tokio::test]
async fn mcp_waiter_migration_marker_failure_rolls_back_table() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = DatabaseConfig {
        path: dir.path().join("waiters.db").to_string_lossy().into_owned(),
        ..Default::default()
    };
    let pool = create_pool(&cfg).await.unwrap();
    run_migrations_through(&pool, 38).await.unwrap();
    sqlx::query("CREATE TRIGGER fail_waiter_marker BEFORE INSERT ON schema_migrations WHEN NEW.id=39 BEGIN SELECT RAISE(ABORT,'fixture'); END")
        .execute(&pool)
        .await
        .unwrap();
    let before = schema(&pool).await;
    assert!(run_migrations(&pool).await.is_err());
    pool.close().await;
    let pool = create_pool(&cfg).await.unwrap();
    assert_eq!(max_applied(&pool).await, 38);
    assert_eq!(schema(&pool).await, before);
    sqlx::query("DROP TRIGGER fail_waiter_marker")
        .execute(&pool)
        .await
        .unwrap();
    run_migrations(&pool).await.unwrap();
    assert_eq!(max_applied(&pool).await, LATEST_MIGRATION_ID);
}

#[tokio::test]
async fn telegram_reply_migration_marker_failure_rolls_back_table() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = DatabaseConfig {
        path: dir
            .path()
            .join("telegram.db")
            .to_string_lossy()
            .into_owned(),
        ..Default::default()
    };
    let pool = create_pool(&cfg).await.unwrap();
    run_migrations_through(&pool, 39).await.unwrap();
    sqlx::query("CREATE TRIGGER fail_reply_marker BEFORE INSERT ON schema_migrations WHEN NEW.id=40 BEGIN SELECT RAISE(ABORT,'fixture'); END")
        .execute(&pool)
        .await
        .unwrap();
    let before = schema(&pool).await;
    assert!(run_migrations(&pool).await.is_err());
    pool.close().await;
    let pool = create_pool(&cfg).await.unwrap();
    assert_eq!(max_applied(&pool).await, 39);
    assert_eq!(schema(&pool).await, before);
    sqlx::query("DROP TRIGGER fail_reply_marker")
        .execute(&pool)
        .await
        .unwrap();
    run_migrations(&pool).await.unwrap();
    assert_eq!(max_applied(&pool).await, LATEST_MIGRATION_ID);
}

#[tokio::test]
async fn communication_reply_migration_marker_failure_rolls_back_table() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = DatabaseConfig {
        path: dir
            .path()
            .join("communication.db")
            .to_string_lossy()
            .into_owned(),
        ..Default::default()
    };
    let pool = create_pool(&cfg).await.unwrap();
    run_migrations_through(&pool, 40).await.unwrap();
    sqlx::query("CREATE TRIGGER fail_reply_marker BEFORE INSERT ON schema_migrations WHEN NEW.id=41 BEGIN SELECT RAISE(ABORT,'fixture'); END")
        .execute(&pool)
        .await
        .unwrap();
    let legacy = "approval_telegram_destination:legacy";
    let unrelated = "approval_telegram_destination_other";
    for key in [legacy, unrelated] {
        set_setting(&pool, key, "fixture").await.unwrap();
    }
    let before = schema(&pool).await;
    assert!(run_migrations(&pool).await.is_err());
    pool.close().await;
    let pool = create_pool(&cfg).await.unwrap();
    assert_eq!(max_applied(&pool).await, 40);
    assert_eq!(schema(&pool).await, before);
    assert!(get_setting(&pool, legacy).await.unwrap().is_some());
    sqlx::query("DROP TRIGGER fail_reply_marker")
        .execute(&pool)
        .await
        .unwrap();
    run_migrations(&pool).await.unwrap();
    assert_eq!(max_applied(&pool).await, LATEST_MIGRATION_ID);
    assert!(get_setting(&pool, legacy).await.unwrap().is_none());
    assert!(get_setting(&pool, unrelated).await.unwrap().is_some());
}

#[tokio::test]
async fn schema_migration_marker_failure_rolls_back_schema() {
    for version in [42, 43, 44, 45, 46, 47, 48] {
        let dir = tempfile::tempdir().unwrap();
        let cfg = DatabaseConfig {
            path: dir.path().join("schema.db").to_string_lossy().into_owned(),
            ..Default::default()
        };
        let pool = create_pool(&cfg).await.unwrap();
        run_migrations_through(&pool, version - 1).await.unwrap();
        sqlx::query(&format!("CREATE TRIGGER fail_marker BEFORE INSERT ON schema_migrations WHEN NEW.id={version} BEGIN SELECT RAISE(ABORT,'fixture'); END"))
        .execute(&pool).await.unwrap();
        let before = schema(&pool).await;
        assert!(run_migrations(&pool).await.is_err());
        pool.close().await;
        let pool = create_pool(&cfg).await.unwrap();
        assert_eq!(max_applied(&pool).await, version - 1);
        assert_eq!(schema(&pool).await, before);
        sqlx::query("DROP TRIGGER fail_marker")
            .execute(&pool)
            .await
            .unwrap();
        run_migrations(&pool).await.unwrap();
        assert_eq!(max_applied(&pool).await, LATEST_MIGRATION_ID);
    }
}
