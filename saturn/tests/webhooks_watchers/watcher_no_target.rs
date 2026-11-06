//! Readiness retries are bookkeeping, never external polls or deletion policy.
use super::watcher_runtime::{
    disabled_sandbox, fetch_config, make_watcher, wait_for_async, watcher_test_config,
};
use saturn::{
    api::integrations::WatcherConfig, config::Config, credentials::CredentialKey, db,
    watcher::WatcherRuntime,
};
use serde_json::json;
use std::sync::{Arc, Mutex};
use tokio::sync::broadcast;

#[derive(Clone, Default)]
struct Logs(Arc<Mutex<Vec<u8>>>);
impl std::io::Write for Logs {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Logs {
    type Writer = Self;
    fn make_writer(&'a self) -> Self {
        self.clone()
    }
}
fn cfg(command: String) -> WatcherConfig {
    serde_json::from_value(json!({"poll_command":command,"interval_seconds":0,"on_fire_message":"fired {stdout}","persistent":true,
        "last_polled_at":123,"consecutive_errors":2,"last_errors":["previous diagnostic"],"last_errors_version":1,
        "last_poll_outcome":"error","last_poll_output":"old output","last_poll_duration_ms":99})).unwrap()
}
async fn tick(runtime: &WatcherRuntime, pool: &db::SqlitePool, config: &Arc<Config>) -> usize {
    runtime
        .tick(
            pool,
            &broadcast::channel(32).0,
            config,
            &disabled_sandbox(),
            &Arc::new(CredentialKey::from_secret("synthetic-test-key")),
            &Default::default(),
        )
        .await
        .unwrap()
}
async fn force_due(pool: &db::SqlitePool, id: &str) {
    db::set_integration_next_fire_at(pool, id, 0).await.unwrap();
}
async fn wait_outcome(pool: &db::SqlitePool, id: &str, outcome: &str) {
    wait_for_async(|| async {
        fetch_config(pool, id).await.last_poll_outcome.as_deref() == Some(outcome)
    })
    .await;
    // A completed DB write may precede the in-flight guard by one scheduler turn.
    tokio::task::yield_now().await;
}
#[tokio::test]
async fn orphan_ticks_are_deferred_identifiable_and_recover_without_poll_spam() {
    let logs = Logs::default();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_max_level(tracing::Level::DEBUG)
        .with_writer(logs.clone())
        .finish();
    // Spawned polling tasks may run outside a thread-local test dispatch. The
    // collector is process-global; assertions below select this watcher ID only.
    tracing::subscriber::set_global_default(subscriber).unwrap();
    let pool = crate::common::test_pool().await;
    let owner = crate::common::create_test_agent(&pool, "owner", None).await;
    let root = tempfile::tempdir().unwrap();
    let marker = root.path().join("poll-executed");
    let id = make_watcher(
        &pool,
        &owner.id,
        &cfg(format!("printf hit >> {}; printf event", marker.display())),
        0,
    )
    .await;
    sqlx::query("DELETE FROM agent_integrations WHERE integration_id=?")
        .bind(&id)
        .execute(&pool)
        .await
        .unwrap();
    let runtime = WatcherRuntime::new();
    let config = watcher_test_config();
    assert_eq!(tick(&runtime, &pool, &config).await, 1);
    wait_outcome(&pool, &id, "skipped_no_target").await;
    let row = db::get_integration(&pool, &id).await.unwrap().unwrap();
    assert!(row.next_fire_at.unwrap() >= chrono::Utc::now().timestamp() + 29);
    assert_eq!(row.config["last_polled_at"], 123);
    assert_eq!(row.config["consecutive_errors"], 2);
    assert_eq!(row.config["last_errors"], json!(["previous diagnostic"]));
    assert!(row.config["enabled"].as_bool().unwrap());
    assert!(row.config["last_poll_output"].is_null());
    assert!(row.config["last_poll_duration_ms"].is_null());
    for _ in 0..12 {
        assert_eq!(tick(&runtime, &pool, &config).await, 0);
    }
    assert!(!marker.exists());
    // Even later readiness retries emit only the initial transition, not a tick log.
    force_due(&pool, &id).await;
    assert_eq!(tick(&runtime, &pool, &config).await, 1);
    wait_for_async(|| async {
        db::get_integration(&pool, &id)
            .await
            .unwrap()
            .unwrap()
            .next_fire_at
            .unwrap()
            > 0
    })
    .await;
    tokio::task::yield_now().await;
    let listed = super::watcher_priority::call(&pool, &owner.id, "list_watchers", json!({})).await;
    let saturn::tools::ToolResult::Success(listed) = listed else {
        panic!("list failed")
    };
    assert_eq!(listed["watchers"][0]["integration_id"], id);
    assert_eq!(listed["watchers"][0]["name"], "test-watcher");
    assert_eq!(listed["watchers"][0]["attached_agents"], json!([]));
    assert_eq!(listed["watchers"][0]["has_live_target"], false);
    db::create_agent_integration(&pool, &owner.id, &id)
        .await
        .unwrap();
    sqlx::query("UPDATE agents SET status='executing' WHERE id=?")
        .bind(&owner.id)
        .execute(&pool)
        .await
        .unwrap();
    force_due(&pool, &id).await;
    assert_eq!(tick(&runtime, &pool, &config).await, 1);
    wait_outcome(&pool, &id, "fired").await;
    assert_eq!(std::fs::read_to_string(&marker).unwrap(), "hit");
    assert_eq!(
        db::get_agent_inbox(&pool, &owner.id, true)
            .await
            .unwrap()
            .len(),
        1
    );
    // A previously healthy attachment can disappear and return; neither idle
    // nor callback-waiting (idle lifecycle) is mistaken for termination.
    sqlx::query("DELETE FROM agent_integrations WHERE integration_id=?")
        .bind(&id)
        .execute(&pool)
        .await
        .unwrap();
    force_due(&pool, &id).await;
    tick(&runtime, &pool, &config).await;
    wait_outcome(&pool, &id, "skipped_no_target").await;
    assert_eq!(std::fs::read_to_string(&marker).unwrap(), "hit");
    assert_eq!(tick(&runtime, &pool, &config).await, 0);
    db::create_agent_integration(&pool, &owner.id, &id)
        .await
        .unwrap();
    sqlx::query("UPDATE agents SET status='idle' WHERE id=?")
        .bind(&owner.id)
        .execute(&pool)
        .await
        .unwrap();
    force_due(&pool, &id).await;
    tick(&runtime, &pool, &config).await;
    wait_outcome(&pool, &id, "fired").await;
    assert_eq!(std::fs::read_to_string(&marker).unwrap(), "hithit");
    let listed = super::watcher_priority::call(&pool, &owner.id, "list_watchers", json!({})).await;
    let saturn::tools::ToolResult::Success(listed) = listed else {
        panic!("list failed")
    };
    assert_eq!(listed["watchers"][0]["has_live_target"], true);
    assert_eq!(listed["watchers"][0]["attached_agents"][0]["id"], owner.id);
    assert_eq!(
        listed["watchers"][0]["attached_agents"][0]["status"],
        "idle"
    );
    let all = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
    let text = all
        .lines()
        .filter(|line| line.contains(&id))
        .collect::<Vec<_>>()
        .join("\n");
    assert_eq!(
        text.matches("watcher: polling deferred; no poll executed")
            .count(),
        2,
        "{text}"
    );
    assert_eq!(
        text.matches("watcher: target ready; resuming polling")
            .count(),
        2,
        "{text}"
    );
    assert!(text.contains(&id) && text.contains("test-watcher"));
    assert!(!text.contains("old output"));
}
#[tokio::test]
async fn workspace_skip_is_distinct_and_recovers_when_provisioned() {
    let pool = crate::common::test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "idle target", None).await;
    let id = make_watcher(&pool, &agent.id, &cfg("printf event".into()), 0).await;
    let root = tempfile::tempdir().unwrap();
    let mut config = Config::default();
    config.workspace.enabled = true;
    config.workspace.root = root.path().to_string_lossy().into_owned();
    let config = Arc::new(config);
    let runtime = WatcherRuntime::new();
    tick(&runtime, &pool, &config).await;
    wait_outcome(&pool, &id, "skipped_no_workspace").await;
    assert_eq!(fetch_config(&pool, &id).await.last_polled_at, Some(123));
    assert_eq!(tick(&runtime, &pool, &config).await, 0);
    std::fs::create_dir_all(root.path().join("agents").join(&agent.id)).unwrap();
    force_due(&pool, &id).await;
    tick(&runtime, &pool, &config).await;
    wait_outcome(&pool, &id, "fired").await;
    assert_eq!(
        db::get_agent_inbox(&pool, &agent.id, true)
            .await
            .unwrap()
            .len(),
        1
    );
}
#[tokio::test]
async fn terminated_attachment_skips_http_without_network_or_postprocess() {
    let pool = crate::common::test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "terminated", None).await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut config = cfg("false".into());
    config.http_poll=Some(serde_json::from_value(json!({"request":{"method":"GET","url":format!("http://{}/synthetic",listener.local_addr().unwrap())},"post_process":"false"})).unwrap());
    let id = make_watcher(&pool, &agent.id, &config, 0).await;
    sqlx::query("UPDATE agents SET status='terminated' WHERE id=?")
        .bind(&agent.id)
        .execute(&pool)
        .await
        .unwrap();
    let runtime = WatcherRuntime::new();
    tick(&runtime, &pool, &watcher_test_config()).await;
    wait_outcome(&pool, &id, "skipped_no_target").await;
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(50), listener.accept())
            .await
            .is_err()
    );
    assert_eq!(fetch_config(&pool, &id).await.consecutive_errors, 2);
    let row = db::get_integration(&pool, &id).await.unwrap().unwrap();
    assert!(row.config["enabled"].as_bool().unwrap());
    let attached = db::get_agents_for_integration(&pool, &id).await.unwrap();
    assert_eq!(attached.len(), 1);
}

#[tokio::test]
async fn operator_inventory_identifies_retained_watcher_without_sensitive_config() {
    use axum::{body::Body, http::Request};
    use tower::ServiceExt;
    let (app, pool, cookie) = crate::common::test_app_authed().await;
    let agent = crate::common::create_test_agent(&pool, "watcher owner", None).await;
    let id = make_watcher(
        &pool,
        &agent.id,
        &cfg("printf do-not-publish-config".into()),
        0,
    )
    .await;
    sqlx::query("DELETE FROM agent_integrations WHERE integration_id=?")
        .bind(&id)
        .execute(&pool)
        .await
        .unwrap();
    let runtime = WatcherRuntime::new();
    tick(&runtime, &pool, &watcher_test_config()).await;
    wait_outcome(&pool, &id, "skipped_no_target").await;
    let response = app
        .oneshot(
            Request::builder()
                .uri("/api/v1/integrations")
                .header("Cookie", cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(response.status().is_success());
    let shown = crate::common::body_json(response).await;
    let row = shown
        .as_array()
        .unwrap()
        .iter()
        .find(|v| v["id"] == id)
        .unwrap();
    assert_eq!(row["name"], "test-watcher");
    assert_eq!(row["agents"], json!([]));
    assert!(row["diagnostics"]
        .as_array()
        .unwrap()
        .contains(&json!(["enabled", "true"])));
    assert!(row["diagnostics"]
        .as_array()
        .unwrap()
        .contains(&json!(["last_poll_outcome", "skipped_no_target"])));
    assert!(!shown.to_string().contains("do-not-publish-config"));
    assert!(!shown.to_string().contains("old output"));
}
