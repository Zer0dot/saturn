use super::*;

#[tokio::test]
async fn export_import_round_trip_via_stage_and_apply() {
    assert_runtime_round_trip(true).await;
}

#[tokio::test]
async fn export_import_round_trip_without_obsolete_github_login_table() {
    assert_runtime_round_trip(false).await;
}

async fn assert_runtime_round_trip(has_obsolete_login_table: bool) {
    let tmp = tempfile::TempDir::new().unwrap();
    let db = tmp.path().join("saturn.db");
    let db_str = db.to_str().unwrap();
    let pool = seed_runtime_db(db_str).await;
    let agent: String = sqlx::query_scalar("SELECT id FROM agents")
        .fetch_one(&pool)
        .await
        .unwrap();
    let receipt = crate::db::publish_scene(
        &pool,
        &agent,
        None,
        crate::db::ScenePatch {
            title: Some("Clock".into()),
            source: Some("tick()".into()),
            placement: Some("left".into()),
            resources: Some(vec!["osm".into()]),
            ..Default::default()
        },
    )
    .await
    .unwrap()
    .unwrap();
    if has_obsolete_login_table {
        seed_obsolete_github_login(&pool).await;
    } else {
        sqlx::query("DROP TABLE main.github_connection")
            .execute(&pool)
            .await
            .unwrap();
    }
    let bytes = export_bundle_bytes(&pool, db_str, None, "default")
        .await
        .unwrap();
    pool.close().await;

    let dest_dir = tempfile::TempDir::new().unwrap();
    let dest = dest_dir.path().join("saturn.db");
    let dest_str = dest.to_str().unwrap();
    let staged_viz = stage_import(bytes, dest_str, None, 64 * 1024 * 1024)
        .await
        .unwrap();
    assert!(!staged_viz);
    assert!(Path::new(&import_path(dest_str)).exists());
    assert!(!dest.exists(), "live DB not touched until apply");

    let applied = apply_staged(dest_str).unwrap();
    assert!(applied);
    assert!(dest.exists());
    assert!(!Path::new(&import_path(dest_str)).exists());

    let cfg = DatabaseConfig {
        path: dest_str.to_string(),
        ..Default::default()
    };
    let reopened = crate::create_pool(&cfg).await.unwrap();
    let agents: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM agents")
        .fetch_one(&reopened)
        .await
        .unwrap();
    assert_eq!(agents, 1);
    let scene = crate::db::scene(&reopened, &agent, &receipt.scene_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(scene.source, "tick()");
    assert_eq!(scene.placement, "left");
    assert_eq!(scene.resources, ["osm"]);
    if has_obsolete_login_table {
        let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM main.github_connection")
            .fetch_one(&reopened)
            .await
            .unwrap();
        assert_eq!(rows, 0);
    } else {
        assert!(!table_names(&dest)
            .await
            .iter()
            .any(|t| t == "github_connection"));
    }
    reopened.close().await;
}

async fn table_names(path: &Path) -> Vec<String> {
    let conn = open_readonly(path).await.unwrap();
    let names = sqlx::query_scalar("SELECT name FROM sqlite_master WHERE type = 'table'")
        .fetch_all(&conn)
        .await
        .unwrap();
    conn.close().await;
    names
}

/// A canvas that adopted a user store exports the moved tables as a
/// scrubbed `user.db`; the pre-adoption copies it keeps never leave.
#[tokio::test]
async fn export_with_user_store_strips_legacy_copies_and_round_trips() {
    let tmp = tempfile::TempDir::new().unwrap();
    let db_str = tmp.path().join("saturn.db").to_str().unwrap().to_string();
    let store = tmp.path().join("user.db").to_str().unwrap().to_string();
    let original = seed_runtime_db(&db_str).await;
    let token = seed_obsolete_github_login(&original).await;
    sqlx::query("UPDATE main.github_pat SET connected_by_user_id = ?")
        .bind(crate::db::SYSTEM_USER_ID)
        .execute(&original)
        .await
        .unwrap();
    original.close().await;
    let cfg = DatabaseConfig {
        path: db_str.clone(),
        ..Default::default()
    };
    let pool = crate::db::user_store::open(&cfg, Some(&store), "default")
        .await
        .unwrap();
    let kept: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM main.sqlite_master WHERE name = 'legacy_p2_github_pat'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(kept, 1, "adoption keeps the canvas copy on disk");

    let bytes = export_bundle_bytes(&pool, &db_str, None, "default")
        .await
        .unwrap();
    for sql in [
        "SELECT access_token FROM main.legacy_p2_github_connection",
        "SELECT access_token FROM us.github_connection",
    ] {
        let live_token: String = sqlx::query_scalar(sql).fetch_one(&pool).await.unwrap();
        assert_eq!(live_token, token, "{sql}");
    }
    let legacy_pat: (Vec<u8>, String) =
        sqlx::query_as("SELECT enc_token, connected_by_user_id FROM main.legacy_p2_github_pat")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(legacy_pat.0, b"enc-pat-blob");
    assert_eq!(legacy_pat.1, crate::db::SYSTEM_USER_ID);
    pool.close().await;

    let out = tempfile::TempDir::new().unwrap();
    let Members { runtime, user, .. } =
        import_archive::unpack(bytes.as_slice(), out.path(), 64 * 1024 * 1024).unwrap();
    let (runtime, user) = (runtime.unwrap(), user.expect("user.db member"));
    let runtime_tables = table_names(&runtime).await;
    assert!(runtime_tables.iter().any(|t| t == "agents"));
    assert!(!runtime_tables
        .iter()
        .any(|t| t.starts_with(crate::db::user_store::LEGACY_PREFIX)
            || crate::db::user_store::moved_tables().any(|m| m == t)));
    for file in [&runtime, &user] {
        let raw = std::fs::read(file).unwrap();
        for secret in [
            &b"enc-pat-blob"[..],
            b"enc-private-key-blob",
            OBSOLETE_GITHUB_TOKEN_MARKER.as_bytes(),
        ] {
            assert!(!raw.windows(secret.len()).any(|w| w == secret));
        }
    }
    let snap = open_readonly(&user).await.unwrap();
    integrity_check(&snap).await.unwrap();
    for (sql, expected) in [
        ("SELECT COUNT(*) FROM github_connection", 0),
        ("SELECT COUNT(*) FROM github_pat", 0),
        ("SELECT COUNT(*) FROM github_app", 0),
        ("SELECT COUNT(*) FROM codex_auth", 0),
        (
            "SELECT COUNT(*) FROM custom_providers WHERE managed_by IS NOT NULL",
            0,
        ),
        (
            "SELECT COUNT(*) FROM custom_providers WHERE display_name = 'mine'",
            1,
        ),
        ("SELECT COUNT(*) FROM users WHERE id = 'system'", 1),
    ] {
        let found: i64 = sqlx::query_scalar(sql).fetch_one(&snap).await.unwrap();
        assert_eq!(found, expected, "{sql}");
    }
    snap.close().await;

    // Restored onto a host with no user store yet: boot adopts the
    // bundle's tables into a new one.
    let dest_dir = tempfile::TempDir::new().unwrap();
    let dest = dest_dir
        .path()
        .join("saturn.db")
        .to_str()
        .unwrap()
        .to_string();
    let dest_store = dest_dir
        .path()
        .join("user.db")
        .to_str()
        .unwrap()
        .to_string();
    stage_import(bytes, &dest, None, 64 * 1024 * 1024)
        .await
        .unwrap();
    assert!(apply_staged(&dest).unwrap());
    let cfg = DatabaseConfig {
        path: dest,
        ..Default::default()
    };
    let restored = crate::db::user_store::open(&cfg, Some(&dest_store), "default")
        .await
        .unwrap();
    for sql in [
        "SELECT COUNT(*) FROM agents",
        "SELECT COUNT(*) FROM us.custom_providers WHERE display_name = 'mine'",
        "SELECT COUNT(*) FROM us.users WHERE id = 'system'",
    ] {
        let found: i64 = sqlx::query_scalar(sql).fetch_one(&restored).await.unwrap();
        assert_eq!(found, 1, "{sql}");
    }
    let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM us.github_connection")
        .fetch_one(&restored)
        .await
        .unwrap();
    assert_eq!(rows, 0);
    restored.close().await;
}

#[tokio::test]
async fn imported_split_catalog_retires_old_login_even_without_cascades() {
    let dir = tempfile::tempdir().unwrap();
    let runtime = dir.path().join("canvas.sqlite");
    let user = dir.path().join("catalog.sqlite");
    for (path, setup) in [
        (&runtime, "CREATE TABLE settings (key TEXT, value TEXT);"),
        (&user, "CREATE TABLE claude_auth AS SELECT x'01' AS encrypted_refresh;
            CREATE TABLE custom_providers AS SELECT 'p' AS id, 'claude' AS managed_by, 'anthropic' AS wire_protocol, x'02' AS encrypted_key;
            CREATE TABLE custom_models AS SELECT 'p' AS provider_id, 'legacy' AS model_id;"),
    ] {
        let pool = SqlitePoolOptions::new().connect_with(SqliteConnectOptions::new().filename(path).create_if_missing(true)).await.unwrap();
        sqlx::raw_sql(setup).execute(&pool).await.unwrap();
        pool.close().await;
    }
    fold_user_tables(&runtime, &user).await.unwrap();
    scrub_imported_grants(&runtime).await.unwrap();
    let pool = open_readonly(&runtime).await.unwrap();
    assert!(sqlx::query_scalar::<_, bool>(
        "SELECT NOT EXISTS(SELECT 1 FROM sqlite_master WHERE name='claude_auth')
        AND NOT EXISTS(SELECT 1 FROM custom_providers)
        AND NOT EXISTS(SELECT 1 FROM custom_models)
        AND EXISTS(SELECT 1 FROM retired_model_names WHERE name='anthropic::legacy')"
    )
    .fetch_one(&pool)
    .await
    .unwrap());
}
