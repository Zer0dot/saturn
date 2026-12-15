use super::*;

#[tokio::test]
async fn export_scrubs_plaintext_secrets_and_keeps_data() {
    let tmp = tempfile::TempDir::new().unwrap();
    let db = tmp.path().join("saturn.db");
    let db_str = db.to_str().unwrap();
    let pool = seed_runtime_db(db_str).await;
    let token = seed_obsolete_github_login(&pool).await;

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
    let snap = open_readonly(&runtime).await.unwrap();

    integrity_check(&snap).await.unwrap();
    let agents: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM agents")
        .fetch_one(&snap)
        .await
        .unwrap();
    assert_eq!(agents, 1);

    let gh: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM github_installation")
        .fetch_one(&snap)
        .await
        .unwrap();
    assert_eq!(gh, 0, "github_installation must be scrubbed");
    let app: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM github_app")
        .fetch_one(&snap)
        .await
        .unwrap();
    assert_eq!(app, 0, "github_app registration must be scrubbed");
    let pat: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM github_pat")
        .fetch_one(&snap)
        .await
        .unwrap();
    assert_eq!(pat, 0, "github_pat must be scrubbed");
    let codex: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM codex_auth")
        .fetch_one(&snap)
        .await
        .unwrap();
    assert_eq!(codex, 0, "codex refresh token must be scrubbed");
    let claude: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM claude_auth")
        .fetch_one(&snap)
        .await
        .unwrap();
    assert_eq!(claude, 0, "Claude refresh token must be scrubbed");
    let managed: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM custom_providers WHERE managed_by IS NOT NULL")
            .fetch_one(&snap)
            .await
            .unwrap();
    assert_eq!(managed, 0, "codex access token rides this row — scrub it");
    let user_owned: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM custom_providers WHERE managed_by IS NULL")
            .fetch_one(&snap)
            .await
            .unwrap();
    assert_eq!(user_owned, 1, "user-registered providers must survive");
    let still_pinned: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM agents WHERE model = 'openai_resp::gpt-5.5'")
            .fetch_one(&snap)
            .await
            .unwrap();
    assert_eq!(still_pinned, 0, "the scrubbed model must not stay pinned");
    assert_no_communication_authority(&snap).await;
    let host_grants: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM agent_host_grant")
        .fetch_one(&snap)
        .await
        .unwrap();
    assert_eq!(
        host_grants, 0,
        "private-host grants must be scrubbed — importing must not re-arm \
             network approvals the importer never gave"
    );
    let live_tokens: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM integrations WHERE webhook_token IS NOT NULL")
            .fetch_one(&snap)
            .await
            .unwrap();
    assert_eq!(live_tokens, 0, "webhook tokens must be nulled");
    // Token must not survive in config.url either — regression for the
    // column-only-scrub leak.
    let leaked: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM integrations WHERE config LIKE '%whsec_plaintext%'",
    )
    .fetch_one(&snap)
    .await
    .unwrap();
    assert_eq!(
        leaked, 0,
        "webhook token must not leak via integrations.config"
    );
    let ints: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM integrations")
        .fetch_one(&snap)
        .await
        .unwrap();
    assert_eq!(ints, 1);
    let prefix: Option<String> =
        sqlx::query_scalar("SELECT json_extract(config, '$.context_prefix') FROM integrations")
            .fetch_one(&snap)
            .await
            .unwrap();
    assert_eq!(
        prefix.as_deref(),
        Some("hook"),
        "non-secret config preserved"
    );
    snap.close().await;
}

#[tokio::test]
async fn vacuum_snapshot_preserves_history_seqs() {
    // `seq` is the public ordering/dedup identity: VACUUM renumbering an
    // implicit rowid would shift every seq and orphan
    // `ephemeral_history_snapshot_rowid` references on restore.
    let tmp = tempfile::TempDir::new().unwrap();
    let db = tmp.path().join("saturn.db");
    let pool = seed_runtime_db(db.to_str().unwrap()).await;

    let agent = crate::db::create_agent(
        &pool,
        "SeqHolder",
        None,
        None,
        None,
        None,
        None,
        None,
        false,
    )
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

    let snap = open_readonly(&dest).await.unwrap();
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

/// The bundle is one canvas: invites, the host's key fingerprints and
/// other canvases' registry and member rows stay behind.
#[tokio::test]
async fn export_keeps_only_the_exporting_canvas_in_the_registry() {
    let tmp = tempfile::TempDir::new().unwrap();
    let db_str = tmp.path().join("saturn.db").to_str().unwrap().to_string();
    let store = tmp.path().join("user.db").to_str().unwrap().to_string();
    let cfg = DatabaseConfig {
        path: db_str.clone(),
        ..Default::default()
    };
    let pool = crate::db::user_store::open(&cfg, Some(&store), "default")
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
    let snap = open_readonly(&user.expect("user.db member")).await.unwrap();
    for (sql, expected) in [
        ("SELECT COUNT(*) FROM tool_pins", 1),
        ("SELECT COUNT(*) FROM tool_pin_notices", 1),
        (
            "SELECT protected_until FROM tool_packages WHERE revision='digest'",
            0,
        ),
        ("SELECT COUNT(*) FROM canvas_invites", 0),
        ("SELECT COUNT(*) FROM key_verifier", 0),
        ("SELECT COUNT(*) FROM retired_canvases", 0),
        ("SELECT COUNT(*) FROM canvases", 1),
        ("SELECT COUNT(*) FROM canvas_members", 1),
    ] {
        let found: i64 = sqlx::query_scalar(sql).fetch_one(&snap).await.unwrap();
        assert_eq!(found, expected, "{sql}");
    }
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
