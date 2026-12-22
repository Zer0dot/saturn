//! Readiness retries are bookkeeping, never external polls or deletion policy.
use crate::common::{
    create_test_agent, exec, exec_tool, test_pool, wait_until, Api, ToolResultExt, WAIT_DEADLINE,
};
use crate::support::*;
use saturn::{api::integrations::WatcherConfig, db};
use serde_json::json;
use std::sync::{Arc, Mutex};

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
    serde_json::from_value(json!({
        "poll_command": command, "interval_seconds": 0,
        "on_fire_message": "fired {stdout}", "persistent": true,
        "last_polled_at": 123, "consecutive_errors": 2,
        "last_errors": ["previous diagnostic"], "last_errors_version": 1,
        "last_poll_outcome": "error", "last_poll_output": "old output",
        "last_poll_duration_ms": 99,
    }))
    .unwrap()
}
async fn force_due(pool: &db::SqlitePool, id: &str) {
    db::set_integration_next_fire_at(pool, id, 0).await.unwrap();
}
async fn detach_all(pool: &db::SqlitePool, id: &str) {
    exec(
        pool,
        "DELETE FROM agent_integrations WHERE integration_id=?",
        &[id],
    )
    .await;
}
async fn set_status(pool: &db::SqlitePool, agent_id: &str, status: &str) {
    exec(
        pool,
        "UPDATE agents SET status=? WHERE id=?",
        &[status, agent_id],
    )
    .await;
}
async fn wait_outcome(pool: &db::SqlitePool, id: &str, outcome: &str) {
    wait_watcher(pool, id, |c| {
        c.last_poll_outcome.as_deref() == Some(outcome)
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
    let pool = test_pool().await;
    let owner = create_test_agent(&pool, "owner", None).await;
    let root = tempfile::tempdir().unwrap();
    let marker = root.path().join("poll-executed");
    let command = format!("printf hit >> {}; printf event", marker.display());
    let id = make_watcher(&pool, &owner.id, &cfg(command), 0).await;
    detach_all(&pool, &id).await;
    let rig = WatcherRig::new();
    assert_eq!(rig.tick(&pool).await, 1);
    wait_outcome(&pool, &id, "skipped_no_target").await;
    let row = integration_row(&pool, &id).await;
    assert!(row.next_fire_at.unwrap() >= chrono::Utc::now().timestamp() + 29);
    assert_eq!(row.config["last_polled_at"], 123);
    assert_eq!(row.config["consecutive_errors"], 2);
    assert_eq!(row.config["last_errors"], json!(["previous diagnostic"]));
    assert!(row.config["enabled"].as_bool().unwrap());
    assert!(row.config["last_poll_output"].is_null());
    assert!(row.config["last_poll_duration_ms"].is_null());
    for _ in 0..12 {
        assert_eq!(rig.tick(&pool).await, 0);
    }
    assert!(!marker.exists());
    // Even later readiness retries emit only the initial transition, not a tick log.
    force_due(&pool, &id).await;
    assert_eq!(rig.tick(&pool).await, 1);
    wait_until("readiness retry reschedules", WAIT_DEADLINE, || async {
        integration_row(&pool, &id).await.next_fire_at.unwrap() > 0
    })
    .await;
    tokio::task::yield_now().await;
    let listed = exec_tool(&pool, &owner.id, "list_watchers", json!({}))
        .await
        .ok();
    assert_eq!(listed["watchers"][0]["integration_id"], id);
    assert_eq!(listed["watchers"][0]["name"], "test-watcher");
    assert_eq!(listed["watchers"][0]["attached_agents"], json!([]));
    assert_eq!(listed["watchers"][0]["has_live_target"], false);
    db::create_agent_integration(&pool, &owner.id, &id)
        .await
        .unwrap();
    set_status(&pool, &owner.id, "executing").await;
    force_due(&pool, &id).await;
    assert_eq!(rig.tick(&pool).await, 1);
    wait_outcome(&pool, &id, "fired").await;
    assert_eq!(std::fs::read_to_string(&marker).unwrap(), "hit");
    assert_eq!(inbox(&pool, &owner.id).await.len(), 1);
    // A previously healthy attachment can disappear and return; neither idle
    // nor callback-waiting (idle lifecycle) is mistaken for termination.
    detach_all(&pool, &id).await;
    force_due(&pool, &id).await;
    rig.tick(&pool).await;
    wait_outcome(&pool, &id, "skipped_no_target").await;
    assert_eq!(std::fs::read_to_string(&marker).unwrap(), "hit");
    assert_eq!(rig.tick(&pool).await, 0);
    db::create_agent_integration(&pool, &owner.id, &id)
        .await
        .unwrap();
    set_status(&pool, &owner.id, "idle").await;
    force_due(&pool, &id).await;
    rig.tick(&pool).await;
    wait_outcome(&pool, &id, "fired").await;
    assert_eq!(std::fs::read_to_string(&marker).unwrap(), "hithit");
    let listed = exec_tool(&pool, &owner.id, "list_watchers", json!({}))
        .await
        .ok();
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
    let pool = test_pool().await;
    let agent = create_test_agent(&pool, "idle target", None).await;
    let id = make_watcher(&pool, &agent.id, &cfg("printf event".into()), 0).await;
    let root = tempfile::tempdir().unwrap();
    let rig = WatcherRig::with_workspace(root.path());
    rig.tick(&pool).await;
    wait_outcome(&pool, &id, "skipped_no_workspace").await;
    assert_eq!(fetch_config(&pool, &id).await.last_polled_at, Some(123));
    assert_eq!(rig.tick(&pool).await, 0);
    std::fs::create_dir_all(root.path().join("agents").join(&agent.id)).unwrap();
    force_due(&pool, &id).await;
    rig.tick(&pool).await;
    wait_outcome(&pool, &id, "fired").await;
    assert_eq!(inbox(&pool, &agent.id).await.len(), 1);
}
#[tokio::test]
async fn terminated_attachment_skips_http_without_network_or_postprocess() {
    // Without the bypass the SSRF guard alone would keep the listener idle.
    allow_loopback_ssrf();
    let pool = test_pool().await;
    let agent = create_test_agent(&pool, "terminated", None).await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/synthetic", listener.local_addr().unwrap());
    let http_poll = json!({"request": {"method": "GET", "url": url}, "post_process": "false"});
    let config = WatcherConfig {
        http_poll: Some(serde_json::from_value(http_poll).unwrap()),
        ..cfg("false".into())
    };
    let id = make_watcher(&pool, &agent.id, &config, 0).await;
    set_status(&pool, &agent.id, "terminated").await;
    WatcherRig::new().tick(&pool).await;
    wait_outcome(&pool, &id, "skipped_no_target").await;
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(50), listener.accept())
            .await
            .is_err()
    );
    assert_eq!(fetch_config(&pool, &id).await.consecutive_errors, 2);
    let row = integration_row(&pool, &id).await;
    assert!(row.config["enabled"].as_bool().unwrap());
    let attached = db::get_agents_for_integration(&pool, &id).await.unwrap();
    assert_eq!(attached.len(), 1);
}

#[tokio::test]
async fn operator_inventory_identifies_retained_watcher_without_sensitive_config() {
    let (api, pool) = Api::authed().await;
    let agent = create_test_agent(&pool, "watcher owner", None).await;
    let command = "printf do-not-publish-config".to_string();
    let id = make_watcher(&pool, &agent.id, &cfg(command), 0).await;
    detach_all(&pool, &id).await;
    WatcherRig::new().tick(&pool).await;
    wait_outcome(&pool, &id, "skipped_no_target").await;
    let shown = api.get("/api/v1/integrations").await.ok();
    let row = shown
        .as_array()
        .unwrap()
        .iter()
        .find(|v| v["id"] == id)
        .unwrap();
    assert_eq!(row["name"], "test-watcher");
    assert_eq!(row["agents"], json!([]));
    let diagnostics = row["diagnostics"].as_array().unwrap();
    assert!(diagnostics.contains(&json!(["enabled", "true"])));
    assert!(diagnostics.contains(&json!(["last_poll_outcome", "skipped_no_target"])));
    assert!(!shown.to_string().contains("do-not-publish-config"));
    assert!(!shown.to_string().contains("old output"));
}
