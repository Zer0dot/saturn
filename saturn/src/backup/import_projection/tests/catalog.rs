use super::*;

#[test]
fn detects_declaration_tokens_without_matching_comments_or_strings() {
    assert!(declaration(
        "CrEaTe /* real table */ \n TaBlE virtual_data (name TEXT)",
        &["CREATE", "TABLE"]
    ));
    assert!(!declaration(
        "cReAtE/*table*/ -- ignore virtual keyword here\n ViRtUaL TABLE data USING fts5(text)",
        &["CREATE", "TABLE"]
    ));
    assert!(!declaration(
        "CREATE$TABLE name (text)",
        &["CREATE", "TABLE"]
    ));
}

#[test]
fn rejects_explicit_and_automatic_indexes_on_sqlite_internal_tables() {
    // Five-field catalog record with one-byte serial types and root 2.
    fn index(table: &str, sql: Option<&str>) -> Vec<u8> {
        fn text_type(text: &str) -> u8 {
            assert!(text.len() < 58);
            (13 + text.len() * 2) as u8
        }
        let mut record = vec![
            6,
            text_type("index"),
            text_type("ind"),
            text_type(table),
            1,
            sql.map_or(0, text_type),
        ];
        record.extend_from_slice(b"indexind");
        record.extend_from_slice(table.as_bytes());
        record.push(2);
        if let Some(sql) = sql {
            record.extend_from_slice(sql.as_bytes());
        }
        record
    }
    for table in [
        "sqlite_stat1",
        "sQLIte_Stat4",
        "sqlite_master",
        "sqlite_schema",
        "sqlite_temp_master",
        "sqlite_temp_schema",
        "sqlite_sequence",
        "agents",
    ] {
        let explicit = format!("CREATE INDEX ind ON {table}(idx)");
        for sql in [None, Some(explicit.as_str())] {
            match table {
                "agents" => assert!(validate_definition(&index(table, sql), 2)
                    .unwrap()
                    .is_none()),
                _ => assert!(matches!(
                    validate_definition(&index(table, sql), 2),
                    Err(BackupError::IntegrityFailed)
                )),
            }
        }
    }
}

#[tokio::test]
async fn rejects_unrelated_virtual_and_large_catalogs_before_sqlite() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("source.db");
    let db = create_output(&path).await.unwrap();
    sqlx::raw_sql(
        "CREATE TABLE ordinary (data TEXT); CREATE VIRTUAL TABLE unrelated USING fts5(text);",
    )
    .execute(&db)
    .await
    .unwrap();
    db.close().await;
    assert!(matches!(
        validate_catalog(&path),
        Err(BackupError::IntegrityFailed)
    ));
    assert!(matches!(
        open_source(&path).await,
        Err(BackupError::IntegrityFailed)
    ));

    let path = dir.path().join("overlarge.db");
    let db = create_output(&path).await.unwrap();
    let literal = "a".repeat(MAX_CATALOG_RECORD);
    sqlx::query(&format!(
        "CREATE TABLE unused (data TEXT DEFAULT '{literal}')"
    ))
    .execute(&db)
    .await
    .unwrap();
    db.close().await;
    assert!(
        matches!(validate_catalog(&path), Err(BackupError::TooLarge { cap }) if cap == MAX_CATALOG_RECORD as u64)
    );
    assert!(
        matches!(open_source(&path).await, Err(BackupError::TooLarge { cap }) if cap == MAX_CATALOG_RECORD as u64)
    );
}

#[tokio::test]
async fn bounds_catalog_row_count_and_implicit_statistics_before_connecting() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("many.db");
    let db = create_output(&path).await.unwrap();
    let mut tx = db.begin().await.unwrap();
    for i in 0..=MAX_CATALOG_ROWS {
        sqlx::query(&format!("CREATE TABLE t{i} (label TEXT)"))
            .execute(&mut *tx)
            .await
            .unwrap();
    }
    tx.commit().await.unwrap();
    db.close().await;
    assert!(
        matches!(open_source(&path).await, Err(BackupError::TooLarge { cap }) if cap == MAX_CATALOG_BYTES as u64)
    );

    let path = dir.path().join("stats.db");
    let db = create_output(&path).await.unwrap();
    sqlx::raw_sql("CREATE TABLE t (data TEXT); INSERT INTO t VALUES ('test'); ANALYZE;")
        .execute(&db)
        .await
        .unwrap();
    sqlx::query("UPDATE sqlite_stat1 SET stat = hex(zeroblob(?))")
        .bind(MAX_CATALOG_RECORD as i64 / 2)
        .execute(&db)
        .await
        .unwrap();
    db.close().await;
    assert!(
        matches!(open_source(&path).await, Err(BackupError::TooLarge { cap }) if cap == MAX_CATALOG_RECORD as u64)
    );
}

#[tokio::test]
async fn rejects_nonordinary_sources_unsafe_ids_and_future_schemas() {
    let dir = tempfile::tempdir().unwrap();
    let host = host(dir.path()).await;
    let out = |n| dir.path().join(format!("out-{n}.db"));
    let viz = dir.path().join("viz.db");
    for (n, ddl) in [
            "CREATE VIEW agents AS SELECT 'x' AS id;",
            "CREATE VIRTUAL TABLE agents USING fts5(id);",
            "CREATE TABLE agents (id TEXT, title TEXT GENERATED ALWAYS AS (id) STORED);",
            "CREATE TABLE schema_migrations (id INTEGER); INSERT INTO schema_migrations VALUES (1000000);",
        ].into_iter().enumerate() {
            let src = dir.path().join(format!("incoming-{n}.db"));
            let input = create_output(&src).await.unwrap();
            sqlx::raw_sql(ddl).execute(&input).await.unwrap();
            input.close().await;
            let result = project(&src, None, None, &out(n), &viz, &host).await;
            if n == 3 {
                assert!(matches!(result, Err(BackupError::SchemaTooNew { found: 1000000, .. })));
            } else {
                assert!(matches!(result, Err(BackupError::IntegrityFailed)));
            }
            assert!(!viz.exists());
        }
    let unsafe_src = dir.path().join("unsafe.db");
    let input = create_output(&unsafe_src).await.unwrap();
    db::run_migrations_through(&input, 1).await.unwrap();
    seed_agent(&input, "../outside", "Won't import").await;
    input.close().await;
    assert!(matches!(
        project(&unsafe_src, None, None, &out(5), &viz, &host).await,
        Err(BackupError::IntegrityFailed)
    ));
    assert!(!viz.exists());
    let corrupt = dir.path().join("not-sqlite.db");
    std::fs::write(&corrupt, b"not sqlite").unwrap();
    assert!(matches!(
        project(&corrupt, None, None, &out(6), &viz, &host).await,
        Err(BackupError::IntegrityFailed)
    ));
    host.close().await;
}
