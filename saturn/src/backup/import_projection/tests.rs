use super::*;
use crate::db::{self, AgentStatus, HistoryOrder};
use serde_json::json;

mod catalog;
mod limits;

const PARENT: &str = "00000000-0000-4000-8000-000000000001";
const CHILD: &str = "00000000-0000-4000-8000-000000000002";
const OTHER: &str = "00000000-0000-4000-8000-000000000003";

async fn seed_agent(pool: &SqlitePool, id: &str, title: &str) {
    sqlx::query(
        "INSERT INTO agents (id, title, role, workstream, status, model, system_prompt,
              last_activity, created_at) VALUES (?, ?, 'Planning', 'Workshop', 'executing',
              'fixture-model', 'fixture prompt', 123, 10)",
    )
    .bind(id)
    .bind(title)
    .execute(pool)
    .await
    .unwrap();
}

async fn host(dir: &Path) -> SqlitePool {
    let config = crate::config::DatabaseConfig {
        path: dir.join("host-runtime.db").display().to_string(),
        ..Default::default()
    };
    let path = dir.join("host-users.db");
    db::user_store::open(&config, path.to_str(), "default")
        .await
        .unwrap()
}

async fn insert_history(pool: &SqlitePool, agent: &str, seq: i64, label: &str, json: &Value) {
    sqlx::query(
            "INSERT INTO agent_history (rowid,id,agent_id,message_json,message_id,from_label,created_at)
             VALUES (?, ?, ?, ?, 'fixture-message', ?, 100 - ?)",
        )
        .bind(seq).bind(format!("entry-{seq}")).bind(agent).bind(json.to_string())
        .bind(label).bind(seq).execute(pool).await.unwrap();
}

#[tokio::test]
async fn projects_current_archive_without_identity_admission_or_work() {
    let dir = tempfile::tempdir().unwrap();
    let path = |name: &str| dir.path().join(name);
    let host = host(dir.path()).await;
    sqlx::query(
        "INSERT INTO us.users (id, display_name, created_at) VALUES
             ('google:111', 'Host display: current', 0), ('google:222', 'tEaM', 0)",
    )
    .execute(&host)
    .await
    .unwrap();

    let live_users = path("live-users.db");
    let archive = db::user_store::open(
        &crate::config::DatabaseConfig {
            path: path("live-runtime.db").display().to_string(),
            ..Default::default()
        },
        live_users.to_str(),
        "default",
    )
    .await
    .unwrap();
    seed_agent(&archive, PARENT, "Parent").await;
    seed_agent(&archive, CHILD, "Child").await;
    seed_agent(&archive, OTHER, "Other").await;
    sqlx::raw_sql(
            "INSERT INTO us.users (id, display_name, created_at) VALUES
                 ('google:111', 'Archive owner', 0), ('google:333', 'Team', 0), ('u4', 'Team-2', 0);
             INSERT INTO main.legacy_p2_users (id, display_name, created_at)
                 VALUES ('google:333', 'Outdated identity', 0);
             INSERT INTO callbacks (id, sender_kind, sender_id, question, created_at)
                 VALUES ('callback', 'user', 'google:333', 'do not ask', 0);
             INSERT INTO settings (key, value) VALUES ('archived-setting', 'do not inherit');
             INSERT INTO credentials (id, owner_user_id, name, encrypted_value, created_at)
                 VALUES ('cred', 'google:333', 'archive secret', x'00', 0);
             INSERT INTO integrations (id,kind,node_type,title,created_by_kind,created_by_id,created_at,updated_at,next_fire_at)
                 VALUES ('scheduled','schedule','schedule','launch','user','google:333',0,0,1),
                        ('watching','watcher','watcher','poll','user','google:333',0,0,1);
             CREATE TABLE archive_owned (id INTEGER PRIMARY KEY);
             CREATE TRIGGER archive_trigger AFTER UPDATE ON agents BEGIN
                 INSERT INTO archive_owned VALUES (NULL);
             END;",
        ).execute(&archive).await.unwrap();
    sqlx::query(
        "UPDATE agents SET parent_id = ?1, ephemeral_parent_id = ?1,
              auto_terminate_after_callback = 1, spawn_callback_id = 'callback',
              ephemeral_history_snapshot_rowid = 5, avatar_path = '/fixture/avatar',
              skill_scout_model = 'fixture-model', reasoning_effort = 'high',
              tool_scout_model = 'cheap', tool_scout_reasoning_effort = 'low',
              approval_scout_model = 'normal', approval_scout_reasoning_effort = 'medium'
              WHERE id = ?2",
    )
    .bind(PARENT)
    .bind(CHILD)
    .execute(&archive)
    .await
    .unwrap();
    sqlx::query(
            "INSERT INTO messages (id, to_agent, msg_type, payload, processed, created_at, sender_kind, sender_id)
             VALUES ('fixture-message', ?1, 'standard', 'old delivery', 1, 0, 'user', 'google:111'),
                    ('queued', ?1, 'standard', 'do not dispatch', 0, 0, 'user', 'google:333')",
        ).bind(CHILD).execute(&archive).await.unwrap();
    sqlx::query("INSERT INTO agent_host_grant VALUES (?, 'fixture.invalid', '192.0.2.1', 0)")
        .bind(CHILD)
        .execute(&archive)
        .await
        .unwrap();
    sqlx::query("INSERT INTO file_reads VALUES (?, '/fixture/path', 'fixture-hash', 0)")
        .bind(CHILD)
        .execute(&archive)
        .await
        .unwrap();
    sqlx::query("INSERT INTO agent_integrations VALUES ('attached', ?, 'scheduled', 0)")
        .bind(CHILD)
        .execute(&archive)
        .await
        .unwrap();
    let archive_user_text = json!({
        "role": "User", "content": [{"Text": "historic [File: report.txt (text/plain)]"},
            {"Binary": {"source": {"Url": "https://fixture.invalid/path"}}},
            {"ToolCall": {"fn_name": "ignored"}}],
        "from": "user:google:111:forged", "message_id": "forged", "msg_type": "standard"
    });
    for (seq, label) in [
        (29, "user:google:111:Archive: old label"),
        (13, "user:google:333:Team"),
        (45, "user:u4:Team-2"),
        (i64::MAX, "user:google:333:old label"),
    ] {
        insert_history(&archive, CHILD, seq, label, &archive_user_text).await;
    }
    // Import reads standalone snapshots without WAL sidecars. Capture
    // both schemas as export does, rather than relying on a last-close
    // checkpoint of the live fixture databases.
    let source_path = path("incoming-runtime.db");
    let users_path = path("incoming-users.db");
    super::super::vacuum_into(&archive, &source_path)
        .await
        .unwrap();
    sqlx::query(&super::super::vacuum_into_sql("us", &users_path))
        .execute(&archive)
        .await
        .unwrap();
    archive.close().await;
    let viz_path = path("incoming-viz.db");
    let viz = create_output(&viz_path).await.unwrap();
    sqlx::query(POSITIONS).execute(&viz).await.unwrap();
    sqlx::query(
        "INSERT INTO positions (canvas_id, node_id, x, y) VALUES
             ('default', ?1, 1.25, -50.5), ('another', ?1, 8, 9),
             ('default', ?2, 2, ?4), ('default', ?3, 0, 1), ('DEFAULT', ?5, 1, 0)",
    )
    .bind(CHILD)
    .bind(PARENT)
    .bind("unknown")
    .bind(f64::INFINITY)
    .bind(OTHER)
    .execute(&viz)
    .await
    .unwrap();
    viz.close().await;
    let source_snapshots: Vec<_> = [&source_path, &users_path, &viz_path]
        .into_iter()
        .map(|p| std::fs::read(p).unwrap())
        .collect();

    let output = path("runtime.db");
    let out_positions = path("positions.db");
    project(
        &source_path,
        Some(&users_path),
        Some(&viz_path),
        &output,
        &out_positions,
        &host,
    )
    .await
    .unwrap();
    for (input, before) in [&source_path, &users_path, &viz_path]
        .into_iter()
        .zip(source_snapshots)
    {
        assert_eq!(std::fs::read(input).unwrap(), before);
    }
    let runtime = open_source(&output).await.unwrap();
    let child = db::get_agent(&runtime, CHILD).await.unwrap().unwrap();
    assert_eq!(child.status, AgentStatus::Terminated);
    assert_eq!(child.parent_id.as_deref(), Some(PARENT));
    assert_eq!(child.title, "Child");
    assert_eq!(child.role.as_deref(), Some("Planning"));
    assert_eq!(child.workstream.as_deref(), Some("Workshop"));
    assert_eq!(child.last_activity, 123);
    assert!(
        child.system_prompt.is_none() && child.model.is_none() && child.reasoning_effort.is_none()
    );
    assert_eq!(child.ephemeral_parent_id.as_deref(), Some(PARENT));
    assert!(child.spawn_callback_id.is_none());
    assert!(
        child.ephemeral_history_snapshot_rowid.is_none() && !child.auto_terminate_after_callback
    );
    assert!(child.avatar_path.is_none() && child.skill_scout_model.is_none());
    assert!(child.tool_scout_model.is_none() && child.tool_scout_reasoning_effort.is_none());
    assert!(
        child.approval_scout_model.is_none() && child.approval_scout_reasoning_effort.is_none()
    );
    assert!(db::list_ready_agent_candidates(&runtime)
        .await
        .unwrap()
        .is_empty());
    for table in [
        "users",
        "sessions",
        "messages",
        "callbacks",
        "integrations",
        "agent_integrations",
        "credentials",
        "file_reads",
        "agent_host_grant",
        "settings",
    ] {
        let count: i64 = sqlx::query_scalar(&format!("SELECT COUNT(*) FROM {table}"))
            .fetch_one(&runtime)
            .await
            .unwrap();
        assert_eq!(count, 0, "{table}");
    }
    let archive_objects: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM sqlite_schema WHERE name IN ('archive_owned', 'archive_trigger')",
    )
    .fetch_one(&runtime)
    .await
    .unwrap();
    assert_eq!(archive_objects, 0);
    let entries = db::get_history_entries(&runtime, CHILD, 25, 0, HistoryOrder::Asc)
        .await
        .unwrap();
    assert_eq!(
        entries
            .iter()
            .map(|row| row["seq"].as_i64().unwrap())
            .collect::<Vec<_>>(),
        [1, 2, 3, 4]
    );
    let mut seen = Vec::new();
    for (entry, name) in
        entries
            .iter()
            .zip(["Team-3", "Host display： current", "Team-2", "Team-3"])
    {
        let label = entry["from"]
            .as_str()
            .unwrap()
            .strip_prefix("user:archive-")
            .unwrap();
        let (id, display) = label.split_once(':').unwrap();
        assert_eq!(display, name);
        Uuid::parse_str(id).unwrap();
        seen.push(id);
        assert!(entry.get("msg_type").is_none() && entry.get("message_id").is_none());
        assert_eq!(
            entry["content"],
            json!([{"Text": "historic [Archived file: report.txt (text/plain)]"}])
        );
    }
    assert_eq!(seen[0], seen[3]);
    assert_ne!(seen[0], seen[1]);
    assert!(
        db::get_owned_history_anchor(&runtime, CHILD, "fixture-message", "google:111")
            .await
            .unwrap()
            .is_none()
    );
    let actual_host: Vec<(String, String)> =
        sqlx::query_as("SELECT id, display_name FROM us.users ORDER BY id")
            .fetch_all(&host)
            .await
            .unwrap();
    assert_eq!(
        actual_host,
        [
            ("google:111".into(), "Host display: current".into()),
            ("google:222".into(), "tEaM".into())
        ]
    );
    let old_alias = entries[0]["from"].clone();
    runtime.close().await;

    let roundtrip = path("reimport.sqlite");
    project(
        &output,
        None,
        None,
        &roundtrip,
        &path("reimport-positions.sqlite"),
        &host,
    )
    .await
    .unwrap();
    let copy = open_source(&roundtrip).await.unwrap();
    let imported = db::get_history_entries(&copy, CHILD, 25, 0, HistoryOrder::Asc)
        .await
        .unwrap();
    assert!(imported[0]["from"].as_str().unwrap().ends_with(":Team-3"));
    assert_ne!(imported[0]["from"], old_alias);
    copy.close().await;
    host.close().await;

    let restore = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(SqliteConnectOptions::new().filename(&output))
        .await
        .unwrap();
    let appended = db::append_history_message(
        &restore,
        CHILD,
        &genai::chat::ChatMessage::user("first new message"),
        None,
        None,
    )
    .await
    .unwrap();
    assert_eq!(appended.seq, 5);
    assert!(!db::restore_agent(&restore, CHILD).await.unwrap());
    assert!(db::restore_agent(&restore, PARENT).await.unwrap());
    assert!(db::list_ready_agent_candidates(&restore)
        .await
        .unwrap()
        .is_empty());
    restore.close().await;

    let viz = open_source(&out_positions).await.unwrap();
    let rows: Vec<(String, String, f64, f64)> =
        sqlx::query_as("SELECT canvas_id, node_id, x,y FROM positions")
            .fetch_all(&viz)
            .await
            .unwrap();
    assert_eq!(rows, [("default".into(), CHILD.into(), 1.25, -50.5)]);
    viz.close().await;
}

#[tokio::test]
async fn projects_legacy_rowid_insertion_order_and_creates_empty_positions() {
    let dir = tempfile::tempdir().unwrap();
    let host = host(dir.path()).await;
    let old_path = dir.path().join("legacy.db");
    let old = create_output(&old_path).await.unwrap();
    db::run_migrations_through(&old, 1).await.unwrap();
    seed_agent(&old, CHILD, "Legacy Agent").await;
    // Valid but unexpandable views are ignored, including names that
    // would shadow table-valued pragmas. The source stays useful.
    let default = "a".repeat(5_000);
    sqlx::raw_sql(&format!(
        "CREATE VIEW unused AS SELECT * FROM absent;
             CREATE VIEW pragma_table_xinfo AS SELECT * FROM absent;
             CREATE TABLE extra (data TEXT DEFAULT '{default}');
             INSERT INTO extra DEFAULT VALUES;
             ANALYZE;"
    ))
    .execute(&old)
    .await
    .unwrap();
    let statistics: i64 = sqlx::query_scalar("SELECT count(*) FROM main.sqlite_stat1")
        .fetch_one(&old)
        .await
        .unwrap();
    assert!(statistics > 0);
    validate_catalog(&old_path).unwrap();
    sqlx::query("INSERT INTO users (id, display_name, created_at) VALUES ('u1', 'Historian', 0)")
        .execute(&old)
        .await
        .unwrap();
    insert_history(
        &old,
        CHILD,
        9,
        "user:u1:obsolete",
        &json!({"role":"User","content":"later"}),
    )
    .await;
    insert_history(
        &old,
        CHILD,
        4,
        "user",
        &json!({"role":"User","content":[{"Text":"earlier"}]}),
    )
    .await;
    old.close().await;
    let out = dir.path().join("projected.db");
    let viz = dir.path().join("positions.db");
    project(&old_path, None, None, &out, &viz, &host)
        .await
        .unwrap();
    let current = open_source(&out).await.unwrap();
    let rows = db::get_history_entries(&current, CHILD, 5, 0, HistoryOrder::Asc)
        .await
        .unwrap();
    assert_eq!(rows[0]["seq"], 1);
    assert_eq!(rows[0]["content"][0]["Text"], "earlier");
    assert_ne!(rows[0]["from"], "user");
    assert_eq!(rows[1]["seq"], 2);
    assert_eq!(rows[1]["content"][0]["Text"], "later");
    assert!(rows[1]["from"].as_str().unwrap().ends_with(":Historian"));
    assert!(db::get_user(&host, "u1").await.unwrap().is_none());
    current.close().await;
    host.close().await;
    let viz = open_source(&viz).await.unwrap();
    let positions: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM positions")
        .fetch_one(&viz)
        .await
        .unwrap();
    assert_eq!(positions, 0);
    viz.close().await;
}
