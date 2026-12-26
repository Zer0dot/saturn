use super::*;

#[tokio::test]
async fn rejects_oversized_history_and_metadata_without_projecting() {
    let dir = tempfile::tempdir().unwrap();
    let path = |name: &str| dir.path().join(name);
    let host = host(dir.path()).await;
    let incoming = path("incoming.db");
    let archive = create_output(&incoming).await.unwrap();
    db::run_migrations_through(&archive, 1).await.unwrap();
    seed_agent(&archive, CHILD, "Legacy").await;
    insert_history(
        &archive,
        CHILD,
        1,
        "user",
        &json!({"role":"User","content":"fine"}),
    )
    .await;
    // The literal is valid JSON and oversized before SQLx has to fetch it.
    sqlx::query("UPDATE agent_history SET message_json = '{\"role\":\"User\",\"content\":\"' || hex(zeroblob(?)) || '\"}'")
            .bind((MAX_HISTORY_JSON_BYTES / 2) as i64)
            .execute(&archive).await.unwrap();
    archive.close().await;
    let output = path("output.db");
    let viz = path("positions.db");
    assert!(matches!(
        project(&incoming, None, None, &output, &viz, &host).await,
        Err(BackupError::TooLarge { cap }) if cap == MAX_HISTORY_JSON_BYTES as u64
    ));
    assert!(!viz.exists());
    let discarded = open_source(&output).await.unwrap();
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM agents")
            .fetch_one(&discarded)
            .await
            .unwrap(),
        0
    );
    discarded.close().await;

    let users_path = path("users.db");
    let users = create_output(&users_path).await.unwrap();
    sqlx::query("CREATE TABLE users(id TEXT, display_name TEXT)")
        .execute(&users)
        .await
        .unwrap();
    // NULs are still bytes; SQLite's text length() would undercount.
    sqlx::query("INSERT INTO users VALUES ('fixture', CAST(zeroblob(?) AS TEXT))")
        .bind(MAX_METADATA_BYTES as i64 + 1)
        .execute(&users)
        .await
        .unwrap();
    users.close().await;
    let private_out = path("uncreated.db");
    assert!(matches!(
        project(&incoming, Some(&users_path), None, &private_out, &viz, &host).await,
        Err(BackupError::TooLarge { cap }) if cap == MAX_METADATA_BYTES as u64
    ));
    assert!(!private_out.exists() && !viz.exists());
    host.close().await;
}

#[tokio::test]
async fn bounds_total_input_even_when_each_row_fits() {
    let dir = tempfile::tempdir().unwrap();
    let archive = create_output(&dir.path().join("rows.db")).await.unwrap();
    sqlx::raw_sql("CREATE TABLE demo (data TEXT); INSERT INTO demo VALUES ('é'), ('a');")
        .execute(&archive)
        .await
        .unwrap();
    let fields = [Field::Text("data", 2)];
    let mut exact = Budget(ROW_OVERHEAD * 2 + 3);
    preflight_rows(&archive, "demo", &fields, &mut exact)
        .await
        .unwrap();
    assert_eq!(exact.0, 0);
    let mut short = Budget(ROW_OVERHEAD * 2 + 2);
    assert!(matches!(
        preflight_rows(&archive, "demo", &fields, &mut short).await,
        Err(BackupError::TooLarge { cap }) if cap == MAX_PROJECTION_BYTES as u64
    ));
    archive.close().await;
}

#[tokio::test]
async fn rejects_duplicate_and_nonpositive_source_sequences() {
    let dir = tempfile::tempdir().unwrap();
    let path = |name: &str| dir.path().join(name);
    let host = host(dir.path()).await;
    for (n, sequences) in [[1, 1], [0, 1], [-1, 1]].into_iter().enumerate() {
        let incoming = path(&format!("source-{n}.db"));
        let archive = create_output(&incoming).await.unwrap();
        db::run_migrations_through(&archive, 1).await.unwrap();
        seed_agent(&archive, CHILD, "Legacy").await;
        // Source tables need not carry the trusted PK or check constraints.
        sqlx::query("ALTER TABLE agent_history ADD COLUMN seq INTEGER")
            .execute(&archive)
            .await
            .unwrap();
        for (i, seq) in sequences.into_iter().enumerate() {
            sqlx::query("INSERT INTO agent_history (seq,id,agent_id,message_json,created_at) VALUES (?, ?, ?, ?, 10)")
                    .bind(seq).bind(format!("entry-{i}")).bind(CHILD)
                    .bind(r#"{"role":"User","content":"test"}"#)
                    .execute(&archive).await.unwrap();
        }
        archive.close().await;
        let viz = path("uncreated-positions.db");
        assert!(matches!(
            project(
                &incoming,
                None,
                None,
                &path(&format!("out-{n}.db")),
                &viz,
                &host
            )
            .await,
            Err(BackupError::IntegrityFailed)
        ));
        assert!(!viz.exists());
    }
    host.close().await;
}

#[test]
fn bounds_json_structure_parts_and_escaped_output() {
    let nested = "[".repeat(MAX_JSON_DEPTH);
    assert!(check_json_shape(&format!("{nested}[0]{}", "]".repeat(MAX_JSON_DEPTH))).is_err());
    let payload = format!("[{}0]", "0,".repeat(MAX_JSON_STRUCTURE));
    assert!(check_json_shape(&payload).is_err());
    // Structural characters within strings, including escaped quotes, don't count.
    check_json_shape(&json!({"text": format!("{}\"{}", "[[{".repeat(MAX_JSON_DEPTH), ",:".repeat(MAX_JSON_STRUCTURE))}).to_string()).unwrap();
    let many_parts = json!({"role":"User", "content":vec![""; MAX_HISTORY_PARTS + 1]});
    assert!(matches!(
        transcript(&many_parts),
        Err(BackupError::IntegrityFailed)
    ));
    // Framing and JSON escapes count as output bytes even when the text fits.
    let escaped = json!({"role":"User", "content": "\n".repeat(MAX_HISTORY_JSON_BYTES / 2)});
    assert!(
        matches!(transcript(&escaped), Err(BackupError::TooLarge { cap }) if cap == MAX_HISTORY_JSON_BYTES as u64)
    );
}

#[test]
fn a_text_that_the_model_got_an_excerpt_of_is_imported_whole() {
    let row =
        json!({"role":"Assistant", "content":[{"Text":"excerpt"}], "shown":[{"Text":"whole"}]});
    let imported = json!({"role":"Assistant", "content":[{"Text":"whole"}]});
    assert_eq!(transcript(&row).unwrap(), imported.to_string());
}
