//! RTK savings: the read-only canvas endpoint, idempotent per-execution
//! rounding, and survival across export/import, restart and migration 024.

use crate::common::*;
use axum::http::{Method, StatusCode};
use saturn::config::DatabaseConfig;
use saturn::db::{self, RtkObservation};
use sqlx::SqlitePool;
use std::io::Read;

const SAVINGS: &str = "/api/v1/canvas/rtk-savings";

fn observation(id: &str, input_bytes: usize, output_bytes: usize) -> RtkObservation {
    RtkObservation {
        id: id.into(),
        filter: "find",
        input_bytes,
        output_bytes,
    }
}

#[tokio::test]
async fn canvas_savings_are_authenticated_read_only_and_not_cross_canvas() {
    let (api, pool) = Api::authed().await;
    let zero = api.get(SAVINGS).await.ok();
    assert_eq!(zero["observations"], 0);
    assert_eq!(zero["estimated_saved_tokens"], 0);
    db::record_rtk_observation(&pool, &observation("one", 5, 4))
        .await
        .unwrap();
    let body = api.get(SAVINGS).await.ok();
    assert_eq!(body["observations"], 1);
    assert_eq!(body["estimated_saved_tokens"], 1);
    assert_eq!(body["canvas_id"], zero["canvas_id"]);
    Api::anon(&api.app)
        .get(SAVINGS)
        .await
        .is(StatusCode::UNAUTHORIZED);
    let reply = api.call(Method::POST, SAVINGS, None).await;
    reply.is(StatusCode::METHOD_NOT_ALLOWED);

    let (other, _) = Api::authed().await;
    let other = other.get(SAVINGS).await.body;
    assert_ne!(other["canvas_id"], body["canvas_id"]);
    assert_eq!(other["observations"], 0);
    exec(&pool, "DROP TABLE rtk_observations", &[]).await;
    api.get(SAVINGS).await.is(StatusCode::INTERNAL_SERVER_ERROR);
}

#[tokio::test]
async fn duplicate_observations_are_idempotent_and_rounding_is_per_execution() {
    let pool = test_pool().await;
    let first = observation("same-execution", 5, 4);
    let (one, two) = tokio::join!(
        db::record_rtk_observation(&pool, &first),
        db::record_rtk_observation(&pool, &first)
    );
    one.unwrap();
    two.unwrap();
    db::record_rtk_observation(&pool, &observation("different-execution", 5, 4))
        .await
        .unwrap();
    db::record_rtk_observation(
        &pool,
        &observation("zero-token-positive-byte-reduction", 4, 3),
    )
    .await
    .unwrap();
    let total = db::get_canvas_rtk_savings(&pool).await.unwrap();
    assert_eq!(
        (
            total.observations,
            total.input_bytes,
            total.output_bytes,
            total.estimated_saved_tokens
        ),
        (3, 14, 11, 2)
    );
    let agent = create_test_agent(&pool, "discarded", None).await;
    exec(&pool, "DELETE FROM agents WHERE id = ?", &[&agent.id]).await;
    assert_eq!(db::get_canvas_rtk_savings(&pool).await.unwrap(), total);
    db::record_rtk_observation(&pool, &observation("invalid-reduction", 4, 4))
        .await
        .unwrap_err();
    assert_eq!(db::get_canvas_rtk_savings(&pool).await.unwrap(), total);
}

/// A file-backed canvas database at `dir/name`, migrated.
async fn canvas_db(dir: &std::path::Path, name: &str) -> (SqlitePool, DatabaseConfig) {
    let config = DatabaseConfig {
        path: dir.join(name).display().to_string(),
        ..Default::default()
    };
    let pool = db::create_pool(&config).await.unwrap();
    db::run_migrations(&pool).await.unwrap();
    (pool, config)
}

/// Exports `pool`, closes it, and imports the bundle at `dir/name`, migrated.
async fn reimport(
    pool: SqlitePool,
    from: &DatabaseConfig,
    dir: &std::path::Path,
    name: &str,
) -> SqlitePool {
    let (mut spool, _) = saturn::backup::export_bundle(&pool, &from.path, None, "default")
        .await
        .unwrap();
    let mut bundle = Vec::new();
    spool.read_to_end(&mut bundle).unwrap();
    pool.close().await;
    let to = DatabaseConfig {
        path: dir.join(name).display().to_string(),
        ..Default::default()
    };
    saturn::backup::stage_import(bundle, &to.path, None, 64 * 1024 * 1024)
        .await
        .unwrap();
    assert!(saturn::backup::apply_staged(&to.path).unwrap());
    let imported = db::create_pool(&to).await.unwrap();
    db::run_migrations(&imported).await.unwrap();
    imported
}

#[tokio::test]
async fn canvas_savings_survive_export_import_and_restart() {
    let dir = tempfile::tempdir().unwrap();
    let (pool, config) = canvas_db(dir.path(), "original.db").await;
    db::record_rtk_observation(&pool, &observation("persisted", 500, 4))
        .await
        .unwrap();
    let before = db::get_canvas_rtk_savings(&pool).await.unwrap();
    let imported = reimport(pool, &config, dir.path(), "imported.db").await;
    let reopened = db::create_pool(&config).await.unwrap();
    assert_eq!(db::get_canvas_rtk_savings(&reopened).await.unwrap(), before);
    reopened.close().await;
    assert_eq!(db::get_canvas_rtk_savings(&imported).await.unwrap(), before);
    db::record_rtk_observation(&imported, &observation("persisted", 500, 4))
        .await
        .unwrap();
    assert_eq!(db::get_canvas_rtk_savings(&imported).await.unwrap(), before);
}

#[tokio::test]
async fn old_canvas_bundle_migrates_to_a_new_zero_estimate() {
    let dir = tempfile::tempdir().unwrap();
    let (pool, config) = canvas_db(dir.path(), "old.db").await;
    sqlx::raw_sql("DROP TABLE rtk_observations; DROP TABLE rtk_canvas; DELETE FROM schema_migrations WHERE id = 24;").execute(&pool).await.unwrap();
    let imported = reimport(pool, &config, dir.path(), "new.db").await;
    let total = db::get_canvas_rtk_savings(&imported).await.unwrap();
    assert!(!total.canvas_id.is_empty());
    assert_eq!(total.observations, 0);
    assert_eq!(total.estimated_saved_tokens, 0);
}

#[tokio::test]
async fn interrupted_migration_retries_preserve_canvas_and_observations() {
    let migration = include_str!("../../migrations/024_rtk_savings.sql");
    let statements: Vec<_> = migration
        .split(';')
        .filter(|part| !part.trim().is_empty())
        .collect();
    for committed_statements in 1..=statements.len() {
        let pool = test_pool().await;
        sqlx::raw_sql("DROP TABLE rtk_observations; DROP TABLE rtk_canvas; DELETE FROM schema_migrations WHERE id = 24;").execute(&pool).await.unwrap();
        for statement in &statements[..committed_statements] {
            sqlx::raw_sql(statement).execute(&pool).await.unwrap();
        }
        let before: Option<String> =
            sqlx::query_scalar("SELECT canvas_id FROM rtk_canvas WHERE singleton = 1")
                .fetch_optional(&pool)
                .await
                .unwrap();
        if committed_statements == statements.len() {
            db::record_rtk_observation(&pool, &observation("survives-missing-receipt", 500, 4))
                .await
                .unwrap();
        }
        db::run_migrations(&pool).await.unwrap();
        let after = db::get_canvas_rtk_savings(&pool).await.unwrap();
        if let Some(before) = before {
            assert_eq!(after.canvas_id, before);
        }
        assert_eq!(
            after.observations,
            u64::from(committed_statements == statements.len())
        );
        db::run_migrations(&pool).await.unwrap();
        assert_eq!(db::get_canvas_rtk_savings(&pool).await.unwrap(), after);
        let receipts = "SELECT COUNT(*) FROM schema_migrations WHERE id = 24";
        assert_eq!(scalar::<i64>(&pool, receipts, &[]).await, 1);
    }
}
