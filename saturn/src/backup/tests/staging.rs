use super::*;

/// Export scrubbing alone is not enough: a bundle from an older build, or
/// a hand-edited one, must not pre-arm private-host reach on the importer's
/// network. Builds the archive from a DB whose grants were never scrubbed.
#[tokio::test]
async fn stage_import_scrubs_private_host_grants() {
    let tmp = tempfile::TempDir::new().unwrap();
    let pool = seed_runtime_db(tmp.path().join("saturn.db").to_str().unwrap()).await;
    let (bytes, snapshot) = raw_bundle(pool, tmp.path()).await;
    let packed = open_readonly(&snapshot).await;
    for table in AUTHORITY_TABLES {
        assert!(
            authority_rows(&packed, table).await > 0,
            "bundle must carry {table}"
        );
    }
    packed.close().await;
    let (_dir, reopened) = restore(bytes).await;
    assert_no_communication_authority(&reopened).await;
    assert_eq!(count(&reopened, "SELECT COUNT(*) FROM agents").await, 1);
    reopened.close().await;
}

/// A bundle predating migration 020 has no `agent_host_grant` table; the
/// scrub must treat a missing table as success.
#[tokio::test]
async fn stage_import_accepts_a_bundle_predating_the_grants_table() {
    let tmp = tempfile::TempDir::new().unwrap();
    let pool = seed_runtime_db(tmp.path().join("saturn.db").to_str().unwrap()).await;
    sqlx::query("DROP TABLE agent_host_grant")
        .execute(&pool)
        .await
        .unwrap();
    let (_dir, reopened) = restore(raw_bundle(pool, tmp.path()).await.0).await;
    assert_eq!(count(&reopened, "SELECT COUNT(*) FROM agents").await, 1);
    reopened.close().await;
}

#[tokio::test]
async fn stage_import_rejects_garbage() {
    let tmp = tempfile::TempDir::new().unwrap();
    let dest = tmp.path().join("saturn.db");
    let err = stage_import(b"not a tar.gz", dest.to_str().unwrap(), None, 1024)
        .await
        .unwrap_err();
    assert!(matches!(err, BackupError::Archive(_)));
    assert!(!Path::new(&import_path(dest.to_str().unwrap())).exists());
}

#[tokio::test]
async fn stage_import_rejects_archive_without_runtime_db() {
    let tmp = tempfile::TempDir::new().unwrap();
    let viz = tmp.path().join("viz.db");
    std::fs::write(&viz, b"hi").unwrap();
    let buf = pack_tar_gz(&[(&viz, VIZ_DB_MEMBER)]).unwrap();
    let dest = tmp.path().join("saturn.db");
    let err = stage_import(buf, dest.to_str().unwrap(), None, 1 << 20)
        .await
        .unwrap_err();
    assert!(matches!(err, BackupError::MissingRuntimeDb));
}

#[tokio::test]
async fn stage_import_rejects_unknown_and_duplicate_members() {
    let tmp = tempfile::TempDir::new().unwrap();
    let db = tmp.path().join("live.db");
    let pool = crate::create_pool(&db_config(db.to_str().unwrap()))
        .await
        .unwrap();
    crate::db::run_migrations(&pool).await.unwrap();
    let (ok, snap) = raw_bundle(pool, tmp.path()).await;
    let dest = tmp.path().join("saturn.db");
    let dest = dest.to_str().unwrap();
    stage_import(ok, dest, None, 64 << 20).await.unwrap();
    for members in [
        vec![
            (snap.as_path(), RUNTIME_DB_MEMBER),
            (snap.as_path(), "extra.db"),
        ],
        vec![
            (snap.as_path(), RUNTIME_DB_MEMBER),
            (snap.as_path(), RUNTIME_DB_MEMBER),
        ],
    ] {
        let bytes = pack_tar_gz(&members).unwrap();
        let err = stage_import(bytes, dest, None, 64 << 20).await.unwrap_err();
        assert!(matches!(err, BackupError::Archive(_)), "{err:?}");
    }
}

#[tokio::test]
async fn stage_import_rejects_schema_too_new() {
    let tmp = tempfile::TempDir::new().unwrap();
    let db = tmp.path().join("saturn.db");
    let db_str = db.to_str().unwrap();
    let pool = seed_runtime_db(db_str).await;
    // Mark a migration id beyond what this binary supports.
    sqlx::query("INSERT INTO schema_migrations (id, applied_at) VALUES (?, 0)")
        .bind(crate::db::LATEST_MIGRATION_ID + 1)
        .execute(&pool)
        .await
        .unwrap();
    let bytes = export_bundle_bytes(&pool, db_str, None, "default")
        .await
        .unwrap();
    pool.close().await;

    let dest = tempfile::TempDir::new().unwrap();
    let dest_db = dest.path().join("saturn.db");
    let err = stage_import(bytes, dest_db.to_str().unwrap(), None, 64 * 1024 * 1024)
        .await
        .unwrap_err();
    assert!(matches!(err, BackupError::SchemaTooNew { .. }));
}

/// The user store and positions members are validated like the runtime DB.
#[tokio::test]
async fn stage_import_rejects_bad_user_and_viz_members() {
    let tmp = tempfile::TempDir::new().unwrap();
    let pool = seed_runtime_db(tmp.path().join("live.db").to_str().unwrap()).await;
    let (_, runtime) = raw_bundle(pool, tmp.path()).await;
    let user = tmp.path().join("user.db");
    let store = sqlx::SqlitePool::connect_with(
        SqliteConnectOptions::new()
            .filename(&user)
            .create_if_missing(true),
    )
    .await
    .unwrap();
    sqlx::query("CREATE TABLE schema_migrations (id INTEGER PRIMARY KEY, applied_at INTEGER)")
        .execute(&store)
        .await
        .unwrap();
    let too_new = crate::db::user_store::LATEST_USER_STORE_MIGRATION_ID + 1;
    sqlx::query("INSERT INTO schema_migrations (id, applied_at) VALUES (?, 0)")
        .bind(too_new)
        .execute(&store)
        .await
        .unwrap();
    store.close().await;
    let corrupt = tmp.path().join("corrupt.db");
    std::fs::write(&corrupt, vec![0x5a; 4096]).unwrap();
    let dest = tmp.path().join("saturn.db");
    let viz_dest = tmp.path().join("viz.db");
    let (dest, viz_dest) = (dest.to_str().unwrap(), viz_dest.to_str().unwrap());

    let bytes = pack_tar_gz(&[(&runtime, RUNTIME_DB_MEMBER), (&user, USER_DB_MEMBER)]).unwrap();
    let err = stage_import(bytes, dest, None, 64 << 20).await.unwrap_err();
    let max = crate::db::user_store::LATEST_USER_STORE_MIGRATION_ID;
    assert!(
        matches!(err, BackupError::SchemaTooNew { found, max: m } if found == too_new && m == max),
        "{err:?}"
    );

    let bytes = pack_tar_gz(&[(&runtime, RUNTIME_DB_MEMBER), (&corrupt, VIZ_DB_MEMBER)]).unwrap();
    let err = stage_import(bytes, dest, Some(viz_dest), 64 << 20)
        .await
        .unwrap_err();
    assert!(matches!(err, BackupError::IntegrityFailed), "{err:?}");
    for target in [dest, viz_dest] {
        assert!(!Path::new(&import_path(target)).exists(), "{target} staged");
    }
}

#[test]
fn apply_staged_noop_without_staged_file() {
    let tmp = tempfile::TempDir::new().unwrap();
    let db = tmp.path().join("saturn.db");
    assert!(!apply_staged(db.to_str().unwrap()).unwrap());
}

#[test]
fn apply_staged_removes_wal_and_shm_sidecars() {
    // Stale WAL/SHM sidecars must be removed before the import is renamed
    // in, or SQLite replays the old WAL over the new DB on next open.
    let tmp = tempfile::TempDir::new().unwrap();
    let db = tmp.path().join("saturn.db");
    let db_str = db.to_str().unwrap();
    std::fs::write(&db, b"OLD").unwrap();
    std::fs::write(tmp.path().join("saturn.db-wal"), b"stale-wal").unwrap();
    std::fs::write(tmp.path().join("saturn.db-shm"), b"stale-shm").unwrap();
    std::fs::write(import_path(db_str), b"NEW").unwrap();

    assert!(apply_staged(db_str).unwrap());
    assert_eq!(std::fs::read(&db).unwrap(), b"NEW");
    assert!(!tmp.path().join("saturn.db-wal").exists());
    assert!(!tmp.path().join("saturn.db-shm").exists());
    assert!(!Path::new(&import_path(db_str)).exists());
}
