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
                    sqlx::query("INSERT INTO schema_migrations (id, applied_at) VALUES (?, 0)")
                        .bind(step)
                        .execute(&pool)
                        .await
                        .unwrap();
                }
                // Code-only data migration: only reachable via run_migrations,
                // which would also apply any later SQL migration.
                None => {
                    run_migrations(&pool).await.unwrap();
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
