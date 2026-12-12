use super::*;

/// Export scrubbing alone is not enough: a bundle from an older build, or
/// a hand-edited one, must not pre-arm private-host reach on the importer's
/// network. Builds the archive from a DB whose grants were never scrubbed.
#[tokio::test]
async fn stage_import_scrubs_private_host_grants() {
    let tmp = tempfile::TempDir::new().unwrap();
    let db = tmp.path().join("saturn.db");
    let db_str = db.to_str().unwrap();
    let pool = seed_runtime_db(db_str).await;

    // Snapshot + pack directly, deliberately skipping `export_bundle`'s
    // scrub so the archive carries live grants the way an old build's would.
    let snap_dir = tempfile::TempDir::new().unwrap();
    let snap = snap_dir.path().join("runtime.db");
    vacuum_into(&pool, &snap).await.unwrap();
    pool.close().await;
    let grants_in_bundle: i64 = {
        let c = open_readonly(&snap).await.unwrap();
        let n = sqlx::query_scalar("SELECT COUNT(*) FROM agent_host_grant")
            .fetch_one(&c)
            .await
            .unwrap();
        c.close().await;
        n
    };
    assert_eq!(grants_in_bundle, 1, "bundle must actually carry a grant");
    let bytes = pack_tar_gz(&[(&snap, RUNTIME_DB_MEMBER)]).unwrap();

    let dest_dir = tempfile::TempDir::new().unwrap();
    let dest = dest_dir.path().join("saturn.db");
    let dest_str = dest.to_str().unwrap();
    stage_import(bytes, dest_str, None, 64 * 1024 * 1024)
        .await
        .unwrap();
    apply_staged(dest_str).unwrap();

    let cfg = DatabaseConfig {
        path: dest_str.to_string(),
        ..Default::default()
    };
    let reopened = crate::create_pool(&cfg).await.unwrap();
    assert_no_communication_authority(&reopened).await;
    let grants: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM agent_host_grant")
        .fetch_one(&reopened)
        .await
        .unwrap();
    assert_eq!(
        grants, 0,
        "import must drop grants the importer never approved"
    );
    let agents: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM agents")
        .fetch_one(&reopened)
        .await
        .unwrap();
    assert_eq!(agents, 1, "the rest of the canvas must survive");
    reopened.close().await;
}

/// A bundle predating migration 020 has no `agent_host_grant` table; the
/// scrub must treat that as success. Nothing else exercises the tolerant
/// error match, so a sqlx change could silently break every old import.
#[tokio::test]
async fn stage_import_accepts_a_bundle_predating_the_grants_table() {
    let tmp = tempfile::TempDir::new().unwrap();
    let db = tmp.path().join("saturn.db");
    let db_str = db.to_str().unwrap();
    let pool = seed_runtime_db(db_str).await;
    sqlx::query("DROP TABLE agent_host_grant")
        .execute(&pool)
        .await
        .unwrap();

    let snap_dir = tempfile::TempDir::new().unwrap();
    let snap = snap_dir.path().join("runtime.db");
    vacuum_into(&pool, &snap).await.unwrap();
    pool.close().await;
    let bytes = pack_tar_gz(&[(&snap, RUNTIME_DB_MEMBER)]).unwrap();

    let dest_dir = tempfile::TempDir::new().unwrap();
    let dest = dest_dir.path().join("saturn.db");
    let dest_str = dest.to_str().unwrap();
    stage_import(bytes, dest_str, None, 64 * 1024 * 1024)
        .await
        .expect("a pre-020 bundle must import, not error on the missing table");
    assert!(apply_staged(dest_str).unwrap());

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
    let mut buf = Vec::new();
    {
        use flate2::write::GzEncoder;
        use flate2::Compression;
        let enc = GzEncoder::new(&mut buf, Compression::default());
        let mut tb = tar::Builder::new(enc);
        let data = b"hi";
        let mut h = tar::Header::new_gnu();
        h.set_size(data.len() as u64);
        h.set_cksum();
        tb.append_data(&mut h, VIZ_DB_MEMBER, &data[..]).unwrap();
        tb.into_inner().unwrap().finish().unwrap();
    }
    let tmp = tempfile::TempDir::new().unwrap();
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
    let pool = crate::db::create_pool(&crate::config::DatabaseConfig {
        path: db.display().to_string(),
        ..Default::default()
    })
    .await
    .unwrap();
    crate::db::run_migrations(&pool).await.unwrap();
    let snap = tmp.path().join("snap.db");
    vacuum_into(&pool, &snap).await.unwrap();
    pool.close().await;
    let dest = tmp.path().join("saturn.db");
    let dest = dest.to_str().unwrap();
    let ok = pack_tar_gz(&[(&snap, RUNTIME_DB_MEMBER)]).unwrap();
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
