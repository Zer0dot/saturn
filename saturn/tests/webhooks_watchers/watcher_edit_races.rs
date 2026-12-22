use crate::common::{exec, exec_tool, ToolResultExt};
use crate::support::{integration_row, seed_integration};
use saturn::db::{self, Integration, WatcherPollDiag};
use saturn::tools::ToolResult;
use serde_json::{json, Value};
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions};
use sqlx::SqlitePool;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Notify;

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
    let config = json!({
        "poll_command": "true", "interval_seconds": 30, "on_fire_message": "fired",
        "description": "original description", "enabled": true,
        "http_poll": {
            "request": {"url": "https://example.test/events", "method": "GET"},
            "cursor": "old", "post_process": "cat"
        },
        "extension": {"retain": true}
    });
    let watcher = seed_integration(&pool, "watcher", "original", &config, "owner", &[]).await;
    db::set_integration_next_fire_at(&pool, &watcher.id, 9_999_999_999)
        .await
        .unwrap();
    (dir, pool, gate, watcher)
}

async fn update(pool: &SqlitePool, args: Value) -> ToolResult {
    exec_tool(pool, "owner", "update_watcher", args).await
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
    let credential = json!({
        "name": "TOKEN",
        "source_credential_id": "credential-id",
        "source_credential_name": "watcher-token",
    });
    exec(
        pool,
        "UPDATE integrations SET config = json_set(config, '$.credential_refs', \
         json_insert(COALESCE(json_extract(config, '$.credential_refs'), json('[]')), \
         '$[#]', json(?))) WHERE id = ?",
        &[&credential.to_string(), id],
    )
    .await;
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
            writer.await.unwrap().ok();
        } else {
            update(&pool, args).await.ok();
            runtime_update(&pool, &watcher.id, false).await;
        }
        let stored = integration_row(&pool, &watcher.id).await;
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
    let response = writer.await.unwrap().ok();
    let stored = integration_row(&pool, &watcher.id).await;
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
    let args = json!({"integration_id":watcher.id, "enabled":true, "description":""});
    let response = update(&pool, args).await.ok();
    let stored = integration_row(&pool, &watcher.id).await;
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
    exec(
        &pool,
        "CREATE TRIGGER reject_reseed BEFORE UPDATE OF next_fire_at ON integrations \
         WHEN NEW.next_fire_at != OLD.next_fire_at \
         BEGIN SELECT RAISE(ABORT, 'injected schedule write failure'); END",
        &[],
    )
    .await;
    let args = json!({
        "integration_id": watcher.id, "enabled": true,
        "name": "renamed", "description": "rejected",
    });
    update(&pool, args).await.err();
    let stored = integration_row(&pool, &watcher.id).await;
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
    let args = json!({
        "integration_id":watcher.id, "name":"renamed", "description":"",
        "poll_command":"printf updated", "interval_seconds":0,
        "on_fire_message":"updated", "timeout_seconds":25, "enabled":false, "persistent":true
    });
    let response = update(&pool, args).await.ok();
    let stored = integration_row(&pool, &watcher.id).await;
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
    let opt_in = json!({"integration_id":watcher.id,"persistent":true,"priority":true});
    update(&pool, opt_in).await.ok();
    gate.release.notify_one();
    let error = writer.await.unwrap().err();
    assert!(error.contains("requires persistent: true"), "{error}");
    let stored = integration_row(&pool, &watcher.id).await;
    assert_eq!(stored.config["persistent"], true);
    assert_eq!(stored.config["priority"], true);
    assert_eq!(stored.config["description"], "original description");
}
