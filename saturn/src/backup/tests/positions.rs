use super::*;

async fn export_with_positions(x: f64, y: f64) -> Vec<u8> {
    let tmp = tempfile::TempDir::new().unwrap();
    let db = tmp.path().join("saturn.db");
    let db_str = db.to_str().unwrap();
    let pool = seed_runtime_db(db_str).await;

    // Minimal positions DB, as saturn-app-server would create it.
    let viz = tmp.path().join("viz.db");
    let viz_str = viz.to_str().unwrap();
    let viz_pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(
            SqliteConnectOptions::new()
                .filename(&viz)
                .create_if_missing(true),
        )
        .await
        .unwrap();
    sqlx::query(
        "CREATE TABLE positions (canvas_id TEXT, node_id TEXT, x REAL, y REAL, \
         PRIMARY KEY (canvas_id, node_id))",
    )
    .execute(&viz_pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO positions VALUES ('default', 'n1', ?, ?)")
        .bind(x)
        .bind(y)
        .execute(&viz_pool)
        .await
        .unwrap();
    viz_pool.close().await;

    let bytes = export_bundle_bytes(&pool, db_str, Some(viz_str), "default")
        .await
        .unwrap();
    pool.close().await;
    bytes
}

#[tokio::test]
async fn export_includes_viz_when_configured() {
    let bytes = export_with_positions(1.0, 2.0).await;
    let out = tempfile::TempDir::new().unwrap();
    let viz_member = import_archive::unpack(bytes.as_slice(), out.path(), 64 * 1024 * 1024)
        .unwrap()
        .viz;
    let viz_snap = open_readonly(&viz_member.expect("viz member present"))
        .await
        .unwrap();
    let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM positions")
        .fetch_one(&viz_snap)
        .await
        .unwrap();
    assert_eq!(n, 1);
    viz_snap.close().await;
}

#[tokio::test]
async fn viz_round_trip_via_stage_and_apply() {
    let bytes = export_with_positions(7.0, 8.0).await;

    let dest = tempfile::TempDir::new().unwrap();
    let dest_db = dest.path().join("saturn.db");
    let dest_db_str = dest_db.to_str().unwrap();
    let dest_viz = dest.path().join("viz.db");
    let dest_viz_str = dest_viz.to_str().unwrap();
    let staged_viz = stage_import(bytes, dest_db_str, Some(dest_viz_str), 64 * 1024 * 1024)
        .await
        .unwrap();
    assert!(
        staged_viz,
        "viz member must be staged when viz_path is given"
    );
    assert!(Path::new(&import_path(dest_viz_str)).exists());

    assert!(apply_staged(dest_db_str).unwrap());
    assert!(apply_staged(dest_viz_str).unwrap());

    let viz_reopened = open_readonly(&dest_viz).await.unwrap();
    let xy: (f64, f64) = sqlx::query_as("SELECT x, y FROM positions WHERE node_id = 'n1'")
        .fetch_one(&viz_reopened)
        .await
        .unwrap();
    assert_eq!(xy, (7.0, 8.0));
    viz_reopened.close().await;
}
