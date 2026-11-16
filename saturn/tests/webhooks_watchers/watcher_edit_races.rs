use saturn::config::Config;
use saturn::db::{self, Integration, WatcherPollDiag};
use saturn::tools::{execute_tool, ToolContext, ToolResult};
use serde_json::{json, Value};
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions};
use sqlx::SqlitePool;
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{broadcast, Notify};

#[derive(Default)]
struct WriteGate {
    remaining: AtomicUsize,
    reached: Notify,
    release: Notify,
}

impl WriteGate {
    fn arm(&self) {
        // Pause the tool's second DB acquisition, after its config snapshot.
        self.remaining.store(2, Ordering::SeqCst);
    }

    async fn wait(&self) {
        tokio::time::timeout(Duration::from_secs(5), self.reached.notified())
            .await
            .expect("metadata writer did not reach its gate");
    }
}

async fn fixture() -> (tempfile::TempDir, SqlitePool, Arc<WriteGate>, Integration) {
    let dir = tempfile::tempdir().unwrap();
    let gate = Arc::new(WriteGate::default());
    let gate_for_pool = gate.clone();
    let pool = SqlitePoolOptions::new()
        .min_connections(3)
        .max_connections(3)
        .before_acquire(move |_, _| {
            let gate = gate_for_pool.clone();
            Box::pin(async move {
                if gate
                    .remaining
                    .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
                    == Ok(1)
                {
                    gate.reached.notify_one();
                    gate.release.notified().await;
                }
                Ok(true)
            })
        })
        .connect_with(
            SqliteConnectOptions::new()
                .filename(dir.path().join("watcher.sqlite"))
                .create_if_missing(true)
                .journal_mode(SqliteJournalMode::Wal)
                .busy_timeout(Duration::from_secs(5)),
        )
        .await
        .unwrap();
    db::run_migrations(&pool).await.unwrap();
    let watcher = db::create_integration(
        &pool,
        "watcher",
        "watcher",
        "original",
        &json!({
            "poll_command": "true", "interval_seconds": 30, "on_fire_message": "fired",
            "description": "original description", "enabled": true,
            "http_poll": {
                "request": {"url": "https://example.test/events", "method": "GET"},
                "cursor": "old", "post_process": "cat"
            },
            "extension": {"retain": true}
        })
        .to_string(),
        true,
        "self_only",
        "agent",
        "owner",
    )
    .await
    .unwrap();
    db::set_integration_next_fire_at(&pool, &watcher.id, 9_999_999_999)
        .await
        .unwrap();
    (dir, pool, gate, watcher)
}

async fn update(pool: &SqlitePool, args: Value) -> ToolResult {
    let config = Config::default();
    let ctx = ToolContext {
        pool,
        agent_id: "owner",
        config: &config.tools,
        workspace: &config.workspace,
        limits: &config.limits,
        skills: &config.skills,
        mcp_config: &config.mcp,
        api: &config.api,
        events: &broadcast::channel(32).0,
        sandbox: &Default::default(),
        protected_paths: &Default::default(),
        uploads_dir: ".",
        injected_integrations: &[],
        resolved_tiers: &config.resolve_tiers().unwrap(),
        workspace_dir: None,
        shared_dir: None,
        github: None,
        github_config: &config.github,
        credential_key: &saturn::credentials::CredentialKey::from_secret("synthetic-test-key"),
        mcp: &saturn::mcp::McpSupervisor::new(pool.clone(), Default::default()),
        demos: Default::default(),
        mcp_namespace_map: &HashMap::new(),
        ephemeral_parent_id: None,
        is_skill_scout: false,
        interrupt_map: &Default::default(),
        sync_parked: &saturn::skills::sync_wait::new_parked(),
        watcher_runtime: &saturn::watcher::WatcherRuntime::new(),
    };
    execute_tool(&ctx, "update_watcher", &args).await
}

fn value(result: ToolResult) -> Value {
    match result {
        ToolResult::Success(value) => value,
        ToolResult::Error(error) => panic!("watcher update failed: {error}"),
        ToolResult::SuccessWithBinary(..) => panic!("unexpected binary output"),
    }
}

async fn runtime_update(pool: &SqlitePool, id: &str, disable: bool) {
    db::set_watcher_poll_cursor(pool, id, "new-cursor")
        .await
        .unwrap();
    db::update_watcher_after_poll(
        pool,
        id,
        8_888_888_888,
        Some(456),
        123,
        4,
        &json!(["diagnostic retained"]),
        disable.then_some(false),
        &WatcherPollDiag {
            outcome: "error",
            output: Some("output retained"),
            duration_ms: Some(37),
        },
    )
    .await
    .unwrap();
    sqlx::query(
        "UPDATE integrations SET config = json_set(config, '$.credential_refs', \
         json_insert(COALESCE(json_extract(config, '$.credential_refs'), json('[]')), \
         '$[#]', json(?))) WHERE id = ?",
    )
    .bind(json!({"name":"TOKEN", "source_credential_id":"credential-id", "source_credential_name":"watcher-token"}).to_string())
    .bind(id)
    .execute(pool)
    .await
    .unwrap();
}

fn assert_runtime_retained(watcher: &Integration) {
    let cfg = &watcher.config;
    assert_eq!(cfg["http_poll"]["cursor"], "new-cursor");
    assert_eq!(
        cfg["credential_refs"][0]["source_credential_id"],
        "credential-id"
    );
    assert_eq!(cfg["last_polled_at"], 123);
    assert_eq!(cfg["last_errors"], json!(["diagnostic retained"]));
    assert_eq!(cfg["last_errors_version"], 1);
    assert_eq!(cfg["last_poll_output"], "output retained");
    assert_eq!(cfg["last_poll_outcome"], "error");
    assert_eq!(cfg["last_poll_duration_ms"], 37);
    assert_eq!(cfg["extension"], json!({"retain":true}));
    assert_eq!(watcher.last_fire_at, Some(456));
}

#[tokio::test]
async fn metadata_edit_retains_cursor_credentials_and_diagnostics_in_both_orders() {
    for runtime_first in [true, false] {
        let (_dir, pool, gate, watcher) = fixture().await;
        let args = json!({"integration_id":watcher.id, "description":"edited", "persistent":true});
        if runtime_first {
            gate.arm();
            let writer_pool = pool.clone();
            let writer = tokio::spawn(async move { update(&writer_pool, args).await });
            gate.wait().await;
            runtime_update(&pool, &watcher.id, false).await;
            gate.release.notify_one();
            value(writer.await.unwrap());
        } else {
            value(update(&pool, args).await);
            runtime_update(&pool, &watcher.id, false).await;
        }
        let stored = db::get_integration(&pool, &watcher.id)
            .await
            .unwrap()
            .unwrap();
        assert_runtime_retained(&stored);
        assert_eq!(stored.config["description"], "edited");
        assert_eq!(stored.config["persistent"], true);
        assert_eq!(stored.config["consecutive_errors"], 4);
        assert_eq!(stored.next_fire_at, Some(8_888_888_888));
    }
}

#[tokio::test]
async fn reenable_uses_current_state_and_atomically_resets_and_reseeds() {
    let (_dir, pool, gate, watcher) = fixture().await;
    gate.arm();
    let writer_pool = pool.clone();
    let id = watcher.id.clone();
    let writer = tokio::spawn(async move {
        update(&writer_pool, json!({"integration_id":id, "enabled":true})).await
    });
    gate.wait().await;
    runtime_update(&pool, &watcher.id, true).await;
    let before = chrono::Utc::now().timestamp();
    gate.release.notify_one();
    let response = value(writer.await.unwrap());
    let stored = db::get_integration(&pool, &watcher.id)
        .await
        .unwrap()
        .unwrap();
    assert_runtime_retained(&stored);
    assert_eq!(stored.config["enabled"], true);
    assert_eq!(stored.config["consecutive_errors"], 0);
    let reseeded = response["next_fire_at_reseeded"].as_i64().unwrap();
    assert!((before..=chrono::Utc::now().timestamp()).contains(&reseeded));
    assert_eq!(stored.next_fire_at, Some(reseeded));
    assert!(response["fields_changed"]
        .as_array()
        .unwrap()
        .contains(&json!("consecutive_errors")));

    runtime_update(&pool, &watcher.id, false).await;
    let response = value(
        update(
            &pool,
            json!({"integration_id":watcher.id, "enabled":true, "description":""}),
        )
        .await,
    );
    let stored = db::get_integration(&pool, &watcher.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.config["description"], Value::Null);
    assert_eq!(stored.config["consecutive_errors"], 4);
    assert_eq!(stored.next_fire_at, Some(8_888_888_888));
    assert_eq!(response["next_fire_at_reseeded"], Value::Null);
    assert!(!response["fields_changed"]
        .as_array()
        .unwrap()
        .contains(&json!("consecutive_errors")));
}

#[tokio::test]
async fn failed_schedule_write_cannot_publish_reenable_or_metadata() {
    let (_dir, pool, _gate, watcher) = fixture().await;
    runtime_update(&pool, &watcher.id, true).await;
    sqlx::query(
        "CREATE TRIGGER reject_reseed BEFORE UPDATE OF next_fire_at ON integrations \
         WHEN NEW.next_fire_at != OLD.next_fire_at \
         BEGIN SELECT RAISE(ABORT, 'injected schedule write failure'); END",
    )
    .execute(&pool)
    .await
    .unwrap();
    let result = update(&pool, json!({"integration_id":watcher.id, "enabled":true, "name":"renamed", "description":"rejected"})).await;
    assert!(matches!(result, ToolResult::Error(_)));
    let stored = db::get_integration(&pool, &watcher.id)
        .await
        .unwrap()
        .unwrap();
    assert_runtime_retained(&stored);
    assert_eq!(stored.title, "original");
    assert_eq!(stored.config["description"], "original description");
    assert_eq!(stored.config["enabled"], false);
    assert_eq!(stored.config["consecutive_errors"], 4);
    assert_eq!(stored.next_fire_at, Some(8_888_888_888));
}

#[tokio::test]
async fn editable_fields_patch_without_resetting_runtime_state() {
    let (_dir, pool, _gate, watcher) = fixture().await;
    runtime_update(&pool, &watcher.id, false).await;
    let response = value(update(&pool, json!({
        "integration_id":watcher.id, "name":"renamed", "description":"",
        "poll_command":"printf updated", "interval_seconds":0,
        "on_fire_message":"updated", "timeout_seconds":25, "enabled":false, "persistent":true
    })).await);
    let stored = db::get_integration(&pool, &watcher.id)
        .await
        .unwrap()
        .unwrap();
    assert_runtime_retained(&stored);
    assert_eq!(stored.title, "renamed");
    for (key, expected) in [
        ("description", Value::Null),
        ("poll_command", json!("printf updated")),
        ("interval_seconds", json!(0)),
        ("on_fire_message", json!("updated")),
        ("timeout_seconds", json!(25)),
        ("enabled", json!(false)),
        ("persistent", json!(true)),
    ] {
        assert_eq!(stored.config[key], expected, "{key}");
    }
    assert_eq!(stored.config["consecutive_errors"], 4);
    assert_eq!(stored.next_fire_at, Some(8_888_888_888));
    assert_eq!(response["next_fire_at_reseeded"], Value::Null);
}

#[tokio::test]
async fn concurrent_priority_opt_in_cannot_be_invalidated_by_stale_persistence_update() {
    let (_dir, pool, gate, watcher) = fixture().await;
    gate.arm();
    let writer_pool = pool.clone();
    let id = watcher.id.clone();
    let writer = tokio::spawn(async move {
        update(
            &writer_pool,
            json!({"integration_id":id,"persistent":false,"description":"must not commit"}),
        )
        .await
    });
    gate.wait().await;
    value(
        update(
            &pool,
            json!({"integration_id":watcher.id,"persistent":true,"priority":true}),
        )
        .await,
    );
    gate.release.notify_one();
    match writer.await.unwrap() {
        ToolResult::Error(error) => assert!(error.contains("requires persistent: true"), "{error}"),
        _ => panic!("stale update must not create a priority ephemeral watcher"),
    }
    let stored = db::get_integration(&pool, &watcher.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.config["persistent"], true);
    assert_eq!(stored.config["priority"], true);
    assert_eq!(stored.config["description"], "original description");
}
