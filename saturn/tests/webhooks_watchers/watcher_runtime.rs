//! Integration tests for `WatcherRuntime`.
//!
//! Exercise the end-to-end path: WatcherRuntime::tick → spawned task →
//! `oneshot::run_oneshot` → fire/no-fire/error decision → DB state +
//! inbox enqueue. These are real-process tests that actually spawn `sh`,
//! so they need a sandbox in the disabled state and no Landlock invocation.

use saturn::api::integrations::WatcherConfig;
use saturn::config::Config;
use saturn::db;
use saturn::tools::sandbox::SandboxPolicy;
use saturn::watcher::WatcherRuntime;
use std::sync::Arc;
use tokio::sync::broadcast;

mod credentials;
mod delivery;
mod errors;
mod polling;

fn shell_watcher(poll_command: String) -> WatcherConfig {
    WatcherConfig {
        poll_command,
        interval_seconds: 30,
        on_fire_message: "fired".into(),
        timeout_seconds: 5,
        description: None,
        persistent: false,
        priority: false,
        enabled: true,
        last_polled_at: None,
        consecutive_errors: 0,
        last_errors: vec![],
        last_errors_version: 1,
        credential_refs: vec![],
        last_poll_outcome: None,
        last_poll_output: None,
        last_poll_duration_ms: None,
        http_poll: None,
    }
}

/// Wait a bounded time for the watcher's spawned task to drain.
pub(super) async fn wait_for_async<F, Fut>(predicate: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    crate::common::wait_until(
        "async watcher predicate",
        crate::common::WAIT_DEADLINE,
        predicate,
    )
    .await
}

pub(super) fn disabled_sandbox() -> Arc<SandboxPolicy> {
    Arc::new(SandboxPolicy {
        enabled: false,
        allowed_roots: Vec::new(),
    })
}

/// Test Config with `workspace.enabled=false`: watcher polls run via bare
/// `sh -c` in the process cwd, skipping per-agent workspace and Landlock.
pub(super) fn watcher_test_config() -> Arc<Config> {
    let mut cfg = Config::default();
    cfg.workspace.enabled = false;
    Arc::new(cfg)
}

/// Config + workspace dir for tests exercising the overflow-file write path.
/// Returns `(config, workspace_root, agent_dir)`; caller must keep
/// `workspace_root` (a TempDir) alive or its files get cleaned up.
fn watcher_test_config_with_workspace(
    agent_id: &str,
) -> (Arc<Config>, tempfile::TempDir, std::path::PathBuf) {
    let workspace_root = tempfile::tempdir().expect("tempdir");
    let mut cfg = Config::default();
    cfg.workspace.enabled = true;
    cfg.workspace.root = workspace_root.path().to_string_lossy().to_string();
    let agent_dir = workspace_root.path().join("agents").join(agent_id);
    std::fs::create_dir_all(&agent_dir).expect("create agent workspace dir");
    (Arc::new(cfg), workspace_root, agent_dir)
}

/// Insert + attach a `kind=watcher` integration row; returns its id.
pub(super) async fn make_watcher(
    pool: &db::SqlitePool,
    agent_id: &str,
    cfg: &WatcherConfig,
    next_fire_at: i64,
) -> String {
    let config_str = serde_json::to_string(cfg).expect("serialize WatcherConfig");
    let integration = db::create_integration(
        pool,
        "watcher",
        "watcher",
        "test-watcher",
        &config_str,
        true,
        "self_only",
        "agent",
        agent_id,
    )
    .await
    .expect("create_integration");
    db::create_agent_integration(pool, agent_id, &integration.id)
        .await
        .expect("attach");
    // Set next_fire_at on the row so the tick picks it up immediately.
    sqlx::query("UPDATE integrations SET next_fire_at = ? WHERE id = ?")
        .bind(next_fire_at)
        .bind(&integration.id)
        .execute(pool)
        .await
        .expect("set next_fire_at");
    integration.id
}

pub(super) async fn fetch_config(pool: &db::SqlitePool, id: &str) -> WatcherConfig {
    let integration = db::get_integration(pool, id)
        .await
        .expect("get_integration")
        .expect("integration row");
    serde_json::from_value(integration.config).expect("parse WatcherConfig")
}

async fn fetch_next_fire_at(pool: &db::SqlitePool, id: &str) -> Option<i64> {
    let row: (Option<i64>,) = sqlx::query_as("SELECT next_fire_at FROM integrations WHERE id = ?")
        .bind(id)
        .fetch_one(pool)
        .await
        .expect("query");
    row.0
}

async fn fetch_last_fire_at(pool: &db::SqlitePool, id: &str) -> Option<i64> {
    let row: (Option<i64>,) = sqlx::query_as("SELECT last_fire_at FROM integrations WHERE id = ?")
        .bind(id)
        .fetch_one(pool)
        .await
        .expect("query");
    row.0
}
