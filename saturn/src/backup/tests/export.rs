use super::*;

#[tokio::test]
async fn export_scrubs_plaintext_secrets_and_keeps_data() {
    let tmp = tempfile::TempDir::new().unwrap();
    let db = tmp.path().join("saturn.db");
    let db_str = db.to_str().unwrap();
    let pool = seed_runtime_db(db_str).await;
    let token = seed_obsolete_github_login(&pool).await;
    let host_settings = format!(
        "SELECT COUNT(*) FROM settings WHERE key IN ('{}', '{}')",
        crate::db::REPO_SCOPE_KEY,
        crate::mcp::command_allowlist::SETTING_KEY
    );
    assert_eq!(count(&pool, &host_settings).await, 2);

    let bytes = export_bundle_bytes(&pool, db_str, None, "default")
        .await
        .unwrap();
    assert!(!bytes.is_empty());
    let live_token: String = sqlx::query_scalar("SELECT access_token FROM main.github_connection")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(live_token, token);

    let out = tempfile::TempDir::new().unwrap();
    let Members { runtime, viz, .. } =
        import_archive::unpack(bytes.as_slice(), out.path(), 64 * 1024 * 1024).unwrap();
    assert!(viz.is_none(), "no viz_path configured → no viz member");
    let runtime = runtime.unwrap();
    let raw = std::fs::read(&runtime).unwrap();
    let marker = OBSOLETE_GITHUB_TOKEN_MARKER.as_bytes();
    assert!(!raw.windows(marker.len()).any(|w| w == marker));
    let marker = b"moonlight conservatory";
    assert!(!raw.windows(marker.len()).any(|w| w == marker));
    assert_integrity(&runtime).await;
    let snap = open_readonly(&runtime).await;
    assert_counts(
        &snap,
        &[
            ("SELECT COUNT(*) FROM agents", 1),
            ("SELECT COUNT(*) FROM github_installation", 0),
            ("SELECT COUNT(*) FROM github_app", 0),
            ("SELECT COUNT(*) FROM github_pat", 0),
            ("SELECT COUNT(*) FROM github_repo_pool", 0),
            ("SELECT COUNT(*) FROM github_agent_repo", 0),
            ("SELECT COUNT(*) FROM codex_auth", 0),
            // The Codex access token rides the managed provider row.
            (
                "SELECT COUNT(*) FROM custom_providers WHERE managed_by IS NOT NULL",
                0,
            ),
            (
                "SELECT COUNT(*) FROM custom_providers WHERE managed_by IS NULL",
                1,
            ),
            // The scrubbed model must not stay pinned.
            (
                "SELECT COUNT(*) FROM agents WHERE model = 'openai_resp::gpt-5.5'",
                0,
            ),
            (
                "SELECT COUNT(*) FROM integrations WHERE webhook_token IS NOT NULL",
                0,
            ),
            (
                "SELECT COUNT(*) FROM integrations WHERE config LIKE '%whsec_plaintext%'",
                0,
            ),
            ("SELECT COUNT(*) FROM integrations", 1),
            (
                "SELECT COUNT(*) FROM integrations \
                 WHERE json_extract(config, '$.context_prefix') = 'hook'",
                1,
            ),
        ],
    )
    .await;
    assert_eq!(count(&snap, &host_settings).await, 0);
    assert_no_communication_authority(&snap).await;
    snap.close().await;
}

#[tokio::test]
async fn export_carries_rows_that_only_the_logs_hold() {
    const LEN: usize = 5 << 20;
    let tmp = tempfile::TempDir::new().unwrap();
    let files = ["saturn.db", "user.db"].map(|name| tmp.path().join(name));
    let [db, store] = files.each_ref().map(|file| file.to_str().unwrap());
    let pool = crate::db::user_store::open(&db_config(db), Some(store), "default")
        .await
        .unwrap();
    for insert in [
        "INSERT INTO settings (key, value) VALUES ('log', ?)",
        "INSERT INTO skills (name, description, source_dir, created_at, updated_at) \
         VALUES ('log', ?, '', 0, 0)",
    ] {
        let row = "x".repeat(LEN);
        sqlx::query(insert).bind(row).execute(&pool).await.unwrap();
    }
    for file in &files {
        assert!(std::fs::metadata(file).unwrap().len() < LEN as u64);
    }

    let bytes = export_bundle_bytes(&pool, db, None, "default")
        .await
        .unwrap();
    let out = tempfile::TempDir::new().unwrap();
    let members = import_archive::unpack(bytes.as_slice(), out.path(), 64 << 20).unwrap();
    for (member, length) in [
        (
            members.runtime,
            "SELECT length(value) FROM settings WHERE key = 'log'",
        ),
        (
            members.user,
            "SELECT length(description) FROM skills WHERE name = 'log'",
        ),
    ] {
        let snapshot = open_readonly(&member.unwrap()).await;
        assert_eq!(count(&snapshot, length).await, LEN as i64);
    }
}

#[tokio::test]
async fn vacuum_snapshot_preserves_history_seqs() {
    // `seq` is the public ordering/dedup identity: VACUUM renumbering an
    // implicit rowid would shift every seq and orphan
    // `ephemeral_history_snapshot_rowid` references on restore.
    let tmp = tempfile::TempDir::new().unwrap();
    let db = tmp.path().join("saturn.db");
    let pool = seed_runtime_db(db.to_str().unwrap()).await;

    let agent = crate::db::create_agent(&pool, crate::db::NewAgent::new("SeqHolder"))
        .await
        .unwrap();
    let msg = genai::chat::ChatMessage::user("m");
    let mut seqs = Vec::new();
    for _ in 0..3 {
        let row = crate::db::append_history_message(&pool, &agent.id, &msg, None, Some("user"))
            .await
            .unwrap();
        seqs.push(row.seq);
    }
    // Leave a rowid gap: an implicit-rowid table would have it closed by
    // VACUUM, renumbering everything after it.
    sqlx::query("DELETE FROM agent_history WHERE rowid = ?")
        .bind(seqs[1])
        .execute(&pool)
        .await
        .unwrap();

    let dest = tmp.path().join("snapshot.db");
    vacuum_into(&pool, &dest).await.unwrap();
    pool.close().await;

    let snap = open_readonly(&dest).await;
    let snap_seqs: Vec<i64> =
        sqlx::query_scalar("SELECT rowid FROM agent_history WHERE agent_id = ? ORDER BY rowid ASC")
            .bind(&agent.id)
            .fetch_all(&snap)
            .await
            .unwrap();
    snap.close().await;
    assert_eq!(
        snap_seqs,
        vec![seqs[0], seqs[2]],
        "snapshot must preserve seq values verbatim, gap included"
    );
}

/// The bundle is one canvas: invites, import receipts, the host's key
/// fingerprints and other canvases' registry and member rows stay behind.
#[tokio::test]
async fn export_keeps_only_the_exporting_canvas_in_the_registry() {
    let tmp = tempfile::TempDir::new().unwrap();
    let db_str = tmp.path().join("saturn.db").to_str().unwrap().to_string();
    let store = tmp.path().join("user.db").to_str().unwrap().to_string();
    let pool = crate::db::user_store::open(&db_config(&db_str), Some(&store), "default")
        .await
        .unwrap();
    let mine = crate::db::create_canvas(&pool, "Mine", "ada")
        .await
        .unwrap();
    let other = crate::db::create_canvas(&pool, "Other", "bob")
        .await
        .unwrap();
    let retired = crate::db::create_canvas(&pool, "Retired", "bob")
        .await
        .unwrap();
    assert!(crate::db::retire_canvas(&pool, &retired.id, "bob")
        .await
        .unwrap());
    sqlx::query("INSERT INTO tool_packages(name,revision,description,input_schema,requirements,idle_since,archive,protected_until)
         VALUES('fixture','digest','example','{}','{}',0,X'11',42)").execute(&pool).await.unwrap();
    for canvas in [&mine, &other] {
        sqlx::query("INSERT INTO tool_pin_notices(id,canvas,agent,body,created_at) VALUES(?,?,'owner','test',42)")
                .bind(&canvas.id).bind(&canvas.id).execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO tool_pins(canvas,agent,revision) VALUES(?,'owner','digest')")
            .bind(&canvas.id)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query(
                "INSERT INTO us.canvas_invites (token_hash, canvas_id, created_by, created_at, expires_at) \
                 VALUES (?, ?, 'ada', 0, 1)",
            )
            .bind(format!("hash-{}", canvas.id))
            .bind(&canvas.id)
            .execute(&pool)
            .await
            .unwrap();
    }
    sqlx::query(
        "INSERT INTO us.canvas_import_receipts \
         (creator_id, request_key, archive_sha256, requested_name, canvas_id) \
         VALUES ('ada', 'k', 'sha', 'Mine', ?)",
    )
    .bind(&mine.id)
    .execute(&pool)
    .await
    .unwrap();
    let tags = crate::db::user_store::KeyTags::new("credentials-key", "session-secret");
    crate::db::user_store::verify_keys(&pool, &tags, true)
        .await
        .unwrap();

    let bytes = export_bundle_bytes(&pool, &db_str, None, &mine.id)
        .await
        .unwrap();

    let out = tempfile::TempDir::new().unwrap();
    let Members { user, .. } =
        import_archive::unpack(bytes.as_slice(), out.path(), 64 * 1024 * 1024).unwrap();
    let snap = open_readonly(&user.expect("user.db member")).await;
    assert_counts(
        &snap,
        &[
            ("SELECT COUNT(*) FROM tool_pins", 1),
            ("SELECT COUNT(*) FROM tool_pin_notices", 1),
            (
                "SELECT protected_until FROM tool_packages WHERE revision='digest'",
                0,
            ),
            ("SELECT COUNT(*) FROM canvas_invites", 0),
            ("SELECT COUNT(*) FROM key_verifier", 0),
            ("SELECT COUNT(*) FROM retired_canvases", 0),
            ("SELECT COUNT(*) FROM canvas_import_receipts", 0),
            ("SELECT COUNT(*) FROM canvases", 1),
            ("SELECT COUNT(*) FROM canvas_members", 1),
        ],
    )
    .await;
    let kept: (String, String) = sqlx::query_as(
        "SELECT c.id, m.user_id FROM canvases c JOIN canvas_members m ON m.canvas_id = c.id",
    )
    .fetch_one(&snap)
    .await
    .unwrap();
    assert_eq!(kept, (mine.id.clone(), "ada".to_string()));
    snap.close().await;

    // The live store is untouched by the export.
    let live: (i64, i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT COUNT(*) FROM us.canvases), (SELECT COUNT(*) FROM us.canvas_invites), \
             (SELECT COUNT(*) FROM us.key_verifier), (SELECT COUNT(*) FROM us.retired_canvases)",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(live, (3, 2, 1, 1));
}
