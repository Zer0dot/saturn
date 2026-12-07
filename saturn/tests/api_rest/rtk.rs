use crate::common::*;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use saturn::db::{self, RtkObservation};
use std::io::Read;
use tower::ServiceExt;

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
    let (app, pool, cookie) = test_app_authed().await;
    let response = app
        .clone()
        .oneshot(get_req("/api/v1/canvas/rtk-savings", &cookie))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let zero = body_json(response).await;
    assert_eq!(zero["observations"], 0);
    assert_eq!(zero["estimated_saved_tokens"], 0);
    db::record_rtk_observation(&pool, &observation("one", 5, 4))
        .await
        .unwrap();
    let response = app
        .clone()
        .oneshot(get_req("/api/v1/canvas/rtk-savings", &cookie))
        .await
        .unwrap();
    let body = body_json(response).await;
    assert_eq!(body["observations"], 1);
    assert_eq!(body["estimated_saved_tokens"], 1);
    assert_eq!(body["canvas_id"], zero["canvas_id"]);
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/canvas/rtk-savings")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/canvas/rtk-savings")
                .header("Cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
    let (other_app, _, other_cookie) = test_app_authed().await;
    let other = body_json(
        other_app
            .oneshot(get_req("/api/v1/canvas/rtk-savings", &other_cookie))
            .await
            .unwrap(),
    )
    .await;
    assert_ne!(other["canvas_id"], body["canvas_id"]);
    assert_eq!(other["observations"], 0);
    sqlx::query("DROP TABLE rtk_observations")
        .execute(&pool)
        .await
        .unwrap();
    let response = app
        .oneshot(get_req("/api/v1/canvas/rtk-savings", &cookie))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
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
    sqlx::query("DELETE FROM agents WHERE id = ?")
        .bind(&agent.id)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(db::get_canvas_rtk_savings(&pool).await.unwrap(), total);
    db::record_rtk_observation(&pool, &observation("invalid-reduction", 4, 4))
        .await
        .unwrap_err();
    assert_eq!(db::get_canvas_rtk_savings(&pool).await.unwrap(), total);
}

#[tokio::test]
async fn canvas_savings_survive_export_import_and_restart() {
    let directory = tempfile::tempdir().unwrap();
    let mut config = saturn::config::DatabaseConfig {
        path: directory.path().join("original.db").display().to_string(),
        ..Default::default()
    };
    let pool = db::create_pool(&config).await.unwrap();
    db::run_migrations(&pool).await.unwrap();
    db::record_rtk_observation(&pool, &observation("persisted", 500, 4))
        .await
        .unwrap();
    let before = db::get_canvas_rtk_savings(&pool).await.unwrap();
    let (mut spool, _) = saturn::backup::export_bundle(&pool, &config.path, None, "default")
        .await
        .unwrap();
    let mut bundle = Vec::new();
    spool.read_to_end(&mut bundle).unwrap();
    pool.close().await;
    let reopened = db::create_pool(&config).await.unwrap();
    assert_eq!(db::get_canvas_rtk_savings(&reopened).await.unwrap(), before);
    reopened.close().await;
    config.path = directory.path().join("imported.db").display().to_string();
    saturn::backup::stage_import(bundle, &config.path, None, 64 * 1024 * 1024)
        .await
        .unwrap();
    assert!(saturn::backup::apply_staged(&config.path).unwrap());
    let imported = db::create_pool(&config).await.unwrap();
    db::run_migrations(&imported).await.unwrap();
    assert_eq!(db::get_canvas_rtk_savings(&imported).await.unwrap(), before);
    db::record_rtk_observation(&imported, &observation("persisted", 500, 4))
        .await
        .unwrap();
    assert_eq!(db::get_canvas_rtk_savings(&imported).await.unwrap(), before);
}

#[tokio::test]
async fn old_canvas_bundle_migrates_to_a_new_zero_estimate() {
    let directory = tempfile::tempdir().unwrap();
    let mut config = saturn::config::DatabaseConfig {
        path: directory.path().join("old.db").display().to_string(),
        ..Default::default()
    };
    let pool = db::create_pool(&config).await.unwrap();
    db::run_migrations(&pool).await.unwrap();
    sqlx::raw_sql("DROP TABLE rtk_observations; DROP TABLE rtk_canvas; DELETE FROM schema_migrations WHERE id = 24;").execute(&pool).await.unwrap();
    let (mut spool, _) = saturn::backup::export_bundle(&pool, &config.path, None, "default")
        .await
        .unwrap();
    let mut archive = Vec::new();
    spool.read_to_end(&mut archive).unwrap();
    pool.close().await;
    config.path = directory.path().join("new.db").display().to_string();
    saturn::backup::stage_import(archive, &config.path, None, 64 * 1024 * 1024)
        .await
        .unwrap();
    assert!(saturn::backup::apply_staged(&config.path).unwrap());
    let imported = db::create_pool(&config).await.unwrap();
    db::run_migrations(&imported).await.unwrap();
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
        let receipt: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM schema_migrations WHERE id = 24")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(receipt, 1);
    }
}
