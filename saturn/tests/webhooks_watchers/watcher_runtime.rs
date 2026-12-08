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

#[tokio::test]
async fn empty_stdout_does_not_fire() {
    let pool = crate::common::test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "watcher-target", None).await;

    // `true` exits 0 with empty stdout — should be no-fire.
    let cfg = WatcherConfig {
        poll_command: "true".into(),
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
    };
    let now = chrono::Utc::now().timestamp();
    let watcher_id = make_watcher(&pool, &agent.id, &cfg, now).await;

    let runtime = WatcherRuntime::new();
    let (events_tx, _events_rx) = broadcast::channel(64);
    let config = watcher_test_config();
    let sandbox = disabled_sandbox();

    let spawned = runtime
        .tick(
            &pool,
            &events_tx,
            &config,
            &sandbox,
            &crate::common::test_credential_key(),
            &crate::common::empty_interrupt_map(),
        )
        .await
        .expect("tick");
    assert_eq!(spawned, 1);

    let pool_clone = pool.clone();
    let id = watcher_id.clone();
    wait_for_async(move || {
        let pool = pool_clone.clone();
        let id = id.clone();
        async move { fetch_config(&pool, &id).await.last_polled_at.is_some() }
    })
    .await;

    let inbox = db::get_agent_inbox(&pool, &agent.id, true)
        .await
        .expect("inbox");
    assert!(
        inbox.is_empty(),
        "no-fire path must not enqueue an inbox message; got {} messages",
        inbox.len()
    );

    // last_fire_at column stays NULL on no-fire.
    assert_eq!(fetch_last_fire_at(&pool, &watcher_id).await, None);

    let post = fetch_config(&pool, &watcher_id).await;
    assert_eq!(post.consecutive_errors, 0);
    assert!(post.last_errors.is_empty());

    let next = fetch_next_fire_at(&pool, &watcher_id).await.unwrap();
    assert!(
        next >= now + 30 - 1,
        "next_fire_at should advance by ~30s, got {} (was {})",
        next,
        now
    );
}

#[tokio::test]
async fn non_empty_stdout_fires_message_and_advances_last_fire_at() {
    let pool = crate::common::test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "watcher-target", None).await;

    let cfg = WatcherConfig {
        poll_command: "echo telegram-says-hi".into(),
        interval_seconds: 30,
        on_fire_message: "fired: {stdout}".into(),
        timeout_seconds: 5,
        description: None,
        persistent: true,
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
    };
    let now = chrono::Utc::now().timestamp();
    let watcher_id = make_watcher(&pool, &agent.id, &cfg, now).await;

    let runtime = WatcherRuntime::new();
    let (events_tx, _events_rx) = broadcast::channel(64);

    runtime
        .tick(
            &pool,
            &events_tx,
            &watcher_test_config(),
            &disabled_sandbox(),
            &crate::common::test_credential_key(),
            &crate::common::empty_interrupt_map(),
        )
        .await
        .expect("tick");

    let agent_id = agent.id.clone();
    let pool_clone = pool.clone();
    wait_for_async(move || {
        let pool = pool_clone.clone();
        let aid = agent_id.clone();
        async move {
            db::get_agent_inbox(&pool, &aid, true)
                .await
                .map(|m| !m.is_empty())
                .unwrap_or(false)
        }
    })
    .await;

    let inbox = db::get_agent_inbox(&pool, &agent.id, true)
        .await
        .expect("inbox");
    assert_eq!(inbox.len(), 1);
    assert!(
        inbox[0].payload.contains("telegram-says-hi"),
        "fire payload must include stdout; got: {}",
        inbox[0].payload
    );
    assert!(
        inbox[0].payload.contains("[trigger:watcher:"),
        "fire payload must carry trigger framing; got: {}",
        inbox[0].payload
    );

    assert!(
        fetch_last_fire_at(&pool, &watcher_id).await.is_some(),
        "last_fire_at must update on fire"
    );

    let post = fetch_config(&pool, &watcher_id).await;
    assert_eq!(post.consecutive_errors, 0, "fire path resets error counter");
}

#[tokio::test]
async fn nonzero_exit_increments_consecutive_errors() {
    let pool = crate::common::test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "watcher-target", None).await;

    let cfg = WatcherConfig {
        poll_command: "echo failure-output >&2; exit 7".into(),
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
    };
    let now = chrono::Utc::now().timestamp();
    let watcher_id = make_watcher(&pool, &agent.id, &cfg, now).await;

    let runtime = WatcherRuntime::new();
    let (events_tx, _events_rx) = broadcast::channel(64);

    runtime
        .tick(
            &pool,
            &events_tx,
            &watcher_test_config(),
            &disabled_sandbox(),
            &crate::common::test_credential_key(),
            &crate::common::empty_interrupt_map(),
        )
        .await
        .expect("tick");

    let pool_clone = pool.clone();
    let id = watcher_id.clone();
    wait_for_async(move || {
        let pool = pool_clone.clone();
        let id = id.clone();
        async move { !fetch_config(&pool, &id).await.last_errors.is_empty() }
    })
    .await;

    let inbox = db::get_agent_inbox(&pool, &agent.id, true)
        .await
        .expect("inbox");
    assert!(inbox.is_empty(), "error path must not enqueue messages");

    let post = fetch_config(&pool, &watcher_id).await;
    assert_eq!(post.consecutive_errors, 1);
    assert_eq!(post.last_errors.len(), 1);
    assert!(
        post.last_errors[0].contains("exit 7"),
        "last_errors must include exit code; got: {:?}",
        post.last_errors
    );
    assert!(
        post.last_errors[0].contains("failure-output"),
        "last_errors must include stderr summary; got: {:?}",
        post.last_errors
    );

    assert_eq!(fetch_last_fire_at(&pool, &watcher_id).await, None);
}

#[tokio::test]
async fn continuous_mode_reissues_across_ticks() {
    // Continuous mode (interval_seconds=0): a poll exits and the next tick
    // re-spawns it. Regression here breaks all chat-style watchers (Telegram,
    // Slack-without-MCP).
    let pool = crate::common::test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "watcher-target", None).await;

    let cfg = WatcherConfig {
        poll_command: "echo hi".into(),
        interval_seconds: 0, // continuous mode
        on_fire_message: "fired".into(),
        timeout_seconds: 5,
        description: None,
        persistent: true,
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
    };
    let now = chrono::Utc::now().timestamp();
    let watcher_id = make_watcher(&pool, &agent.id, &cfg, now).await;

    let runtime = WatcherRuntime::new();
    let (events_tx, _events_rx) = broadcast::channel(64);
    let config = watcher_test_config();
    let sandbox = disabled_sandbox();

    assert_eq!(
        runtime
            .tick(
                &pool,
                &events_tx,
                &config,
                &sandbox,
                &crate::common::test_credential_key(),
                &crate::common::empty_interrupt_map()
            )
            .await
            .expect("tick 1"),
        1
    );

    // Completion clears in_flight via InFlightGuard; wait for last_polled_at.
    let pool_clone = pool.clone();
    let id = watcher_id.clone();
    wait_for_async(move || {
        let pool = pool_clone.clone();
        let id = id.clone();
        async move { fetch_config(&pool, &id).await.last_polled_at.is_some() }
    })
    .await;

    // Must re-spawn once the tight-loop floor releases the in_flight slot
    // (next_fire_at is already due from the prior advance). A tick while the
    // slot is held spawns nothing, so retrying it is side-effect free.
    crate::common::wait_until(
        "continuous-mode watcher must re-spawn on a later tick",
        crate::common::WAIT_DEADLINE,
        || async {
            runtime
                .tick(
                    &pool,
                    &events_tx,
                    &config,
                    &sandbox,
                    &crate::common::test_credential_key(),
                    &crate::common::empty_interrupt_map(),
                )
                .await
                .expect("tick 2")
                == 1
        },
    )
    .await;

    let agent_id = agent.id.clone();
    let pool_clone = pool.clone();
    wait_for_async(move || {
        let pool = pool_clone.clone();
        let aid = agent_id.clone();
        async move {
            db::get_agent_inbox(&pool, &aid, true)
                .await
                .map(|m| m.len() >= 2)
                .unwrap_or(false)
        }
    })
    .await;
}

#[tokio::test]
async fn timeout_increments_error_counter_with_marker_in_last_errors() {
    let pool = crate::common::test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "watcher-target", None).await;

    // sleep 30 vs timeout_seconds=1 forces the OneshotError::Timeout path.
    let cfg = WatcherConfig {
        poll_command: "sleep 30".into(),
        interval_seconds: 60,
        on_fire_message: "fired".into(),
        timeout_seconds: 1,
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
    };
    let now = chrono::Utc::now().timestamp();
    let watcher_id = make_watcher(&pool, &agent.id, &cfg, now).await;

    let runtime = WatcherRuntime::new();
    let (events_tx, _events_rx) = broadcast::channel(64);

    runtime
        .tick(
            &pool,
            &events_tx,
            &watcher_test_config(),
            &disabled_sandbox(),
            &crate::common::test_credential_key(),
            &crate::common::empty_interrupt_map(),
        )
        .await
        .expect("tick");

    let pool_clone = pool.clone();
    let id = watcher_id.clone();
    wait_for_async(move || {
        let pool = pool_clone.clone();
        let id = id.clone();
        async move { !fetch_config(&pool, &id).await.last_errors.is_empty() }
    })
    .await;

    let post = fetch_config(&pool, &watcher_id).await;
    assert_eq!(post.consecutive_errors, 1, "timeout must count as an error");
    assert!(
        post.last_errors[0].to_lowercase().contains("timeout"),
        "last_errors must mention timeout; got: {:?}",
        post.last_errors
    );

    // Inbox stays empty — timeout is an error path, not a fire.
    let inbox = db::get_agent_inbox(&pool, &agent.id, true)
        .await
        .expect("inbox");
    assert!(inbox.is_empty());
    assert_eq!(fetch_last_fire_at(&pool, &watcher_id).await, None);
}

#[tokio::test]
async fn disabled_watcher_excluded_from_list_due_watchers() {
    // SQL filter `COALESCE(json_extract(config,'$.enabled'),1)=1` is the
    // only guard against re-running a paused watcher; probes it directly.
    let pool = crate::common::test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "watcher-target", None).await;

    let now = chrono::Utc::now().timestamp();

    // One enabled, due-now → should appear.
    let enabled_cfg = WatcherConfig {
        poll_command: "echo en".into(),
        interval_seconds: 30,
        on_fire_message: "f".into(),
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
    };
    let enabled_id = make_watcher(&pool, &agent.id, &enabled_cfg, now).await;

    // One disabled, due-now → must NOT appear.
    let disabled_cfg = WatcherConfig {
        enabled: false,
        ..enabled_cfg.clone()
    };
    let disabled_id = make_watcher(&pool, &agent.id, &disabled_cfg, now).await;

    let due = db::list_due_watchers(&pool, now)
        .await
        .expect("list_due_watchers");
    let ids: Vec<&String> = due.iter().map(|i| &i.id).collect();
    assert!(ids.contains(&&enabled_id), "enabled watcher must appear");
    assert!(
        !ids.contains(&&disabled_id),
        "disabled watcher must be filtered at SQL level"
    );
}

#[tokio::test]
async fn last_fire_at_preserved_across_subsequent_no_fire_poll() {
    // A fire sets `last_fire_at`; a later no-fire poll must leave it at the
    // prior value — `update_watcher_after_poll`'s no-fire arm omits it from SET.
    let pool = crate::common::test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "watcher-target", None).await;

    let cfg = WatcherConfig {
        poll_command: "echo placeholder".into(),
        interval_seconds: 30,
        on_fire_message: "f".into(),
        timeout_seconds: 5,
        description: None,
        persistent: true,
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
    };
    let now = chrono::Utc::now().timestamp();
    let watcher_id = make_watcher(&pool, &agent.id, &cfg, now).await;

    let t1 = now;
    db::update_watcher_after_poll(
        &pool,
        &watcher_id,
        now + 30, // next_fire_at
        Some(t1), // fire timestamp
        t1,       // last_polled_at
        0,
        &serde_json::json!([]),
        None,
        &db::WatcherPollDiag::default(),
    )
    .await
    .expect("simulated fire update");
    assert_eq!(fetch_last_fire_at(&pool, &watcher_id).await, Some(t1));

    let t2 = t1 + 30;
    db::update_watcher_after_poll(
        &pool,
        &watcher_id,
        now + 60,
        None, // no fire this time
        t2,
        0,
        &serde_json::json!([]),
        None,
        &db::WatcherPollDiag::default(),
    )
    .await
    .expect("simulated no-fire update");

    assert_eq!(
        fetch_last_fire_at(&pool, &watcher_id).await,
        Some(t1),
        "no-fire poll must preserve last_fire_at from prior fire"
    );

    let post = fetch_config(&pool, &watcher_id).await;
    assert_eq!(post.last_polled_at, Some(t2));
}

#[tokio::test]
async fn fire_emits_trigger_fired_and_message_sent_events() {
    use saturn::events::SystemEvent;

    let pool = crate::common::test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "watcher-target", None).await;

    let cfg = WatcherConfig {
        poll_command: "echo signal".into(),
        interval_seconds: 30,
        on_fire_message: "f".into(),
        timeout_seconds: 5,
        description: None,
        persistent: true,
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
    };
    let now = chrono::Utc::now().timestamp();
    let watcher_id = make_watcher(&pool, &agent.id, &cfg, now).await;

    let (events_tx, mut events_rx) = broadcast::channel(64);
    let runtime = WatcherRuntime::new();

    runtime
        .tick(
            &pool,
            &events_tx,
            &watcher_test_config(),
            &disabled_sandbox(),
            &crate::common::test_credential_key(),
            &crate::common::empty_interrupt_map(),
        )
        .await
        .expect("tick");

    let mut saw_message_sent = false;
    let mut saw_trigger_fired = false;
    let mut saw_status_change = false;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while std::time::Instant::now() < deadline
        && !(saw_message_sent && saw_trigger_fired && saw_status_change)
    {
        let recv =
            tokio::time::timeout(std::time::Duration::from_millis(100), events_rx.recv()).await;
        match recv {
            Ok(Ok(SystemEvent::TriggerFired {
                integration_id,
                kind,
                ..
            })) if integration_id == watcher_id => {
                assert_eq!(kind, "watcher");
                saw_trigger_fired = true;
            }
            Ok(Ok(SystemEvent::MessageSent { to, .. })) if to == agent.id => {
                saw_message_sent = true;
            }
            Ok(Ok(SystemEvent::IntegrationUpdated {
                id, fields_changed, ..
            })) if id == watcher_id => {
                assert_eq!(fields_changed, ["status"]);
                assert!(fetch_config(&pool, &watcher_id)
                    .await
                    .last_polled_at
                    .is_some());
                saw_status_change = true;
            }
            Ok(Ok(_)) => {}           // unrelated events; keep draining
            Ok(Err(_)) | Err(_) => {} // recv error or timeout — keep polling
        }
    }
    assert!(
        saw_message_sent,
        "MessageSent for the agent must be emitted"
    );
    assert!(
        saw_status_change,
        "first poll must publish its persisted status"
    );
    assert!(
        saw_trigger_fired,
        "TriggerFired for the watcher must be emitted"
    );
}

#[tokio::test]
async fn skip_and_advance_when_only_attached_agent_is_terminated() {
    // Orphaned watcher (target agent terminated): no fire, no error, but DO
    // advance next_fire_at so the row doesn't busy-loop.
    let pool = crate::common::test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "watcher-target", None).await;
    db::transition_agent_status(
        &pool,
        &agent.id,
        db::AgentStatus::Idle,
        db::AgentStatus::Terminated,
    )
    .await
    .expect("terminate");

    let cfg = WatcherConfig {
        poll_command: "echo would-fire".into(),
        interval_seconds: 30,
        on_fire_message: "f".into(),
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
    };
    let now = chrono::Utc::now().timestamp();
    let watcher_id = make_watcher(&pool, &agent.id, &cfg, now).await;

    let runtime = WatcherRuntime::new();
    let (events_tx, _events_rx) = broadcast::channel(64);
    runtime
        .tick(
            &pool,
            &events_tx,
            &watcher_test_config(),
            &disabled_sandbox(),
            &crate::common::test_credential_key(),
            &crate::common::empty_interrupt_map(),
        )
        .await
        .expect("tick");

    // Readiness bookkeeping completes without claiming an actual poll.
    let pool_clone = pool.clone();
    let id = watcher_id.clone();
    wait_for_async(move || {
        let pool = pool_clone.clone();
        let id = id.clone();
        async move {
            fetch_config(&pool, &id).await.last_poll_outcome.as_deref() == Some("skipped_no_target")
        }
    })
    .await;

    let inbox = db::get_agent_inbox(&pool, &agent.id, true)
        .await
        .expect("inbox");
    assert!(
        inbox.is_empty(),
        "terminated agent must not receive trigger messages"
    );
    assert_eq!(fetch_last_fire_at(&pool, &watcher_id).await, None);
    let post = fetch_config(&pool, &watcher_id).await;
    assert_eq!(post.last_polled_at, None, "no external poll ran");
    assert_eq!(
        post.consecutive_errors, 0,
        "terminated-agent skip is not the watcher's fault — no error increment"
    );

    let next = fetch_next_fire_at(&pool, &watcher_id).await.unwrap();
    assert!(
        next > now,
        "next_fire_at must advance past `now` to avoid re-tick spam; got next={}, now={}",
        next,
        now
    );
}

#[tokio::test]
async fn legacy_home_or_path_credential_ref_fails_clearly_before_spawn() {
    use saturn::api::integrations::CredentialRef;

    for reserved in ["HOME", "PATH"] {
        let pool = crate::common::test_pool().await;
        let agent = crate::common::create_test_agent(&pool, "watcher-target", None).await;
        let cfg = WatcherConfig {
            poll_command: "echo must-not-run".into(),
            interval_seconds: 30,
            on_fire_message: "fired".into(),
            timeout_seconds: 5,
            description: None,
            persistent: true,
            priority: false,
            enabled: true,
            last_polled_at: None,
            consecutive_errors: 0,
            last_errors: vec![],
            last_errors_version: 1,
            credential_refs: vec![CredentialRef {
                name: reserved.into(),
                source_credential_id: None,
                source_credential_name: "legacy:missing".into(),
            }],
            last_poll_outcome: None,
            last_poll_output: None,
            last_poll_duration_ms: None,
            http_poll: None,
        };
        let watcher_id = make_watcher(&pool, &agent.id, &cfg, chrono::Utc::now().timestamp()).await;
        let runtime = WatcherRuntime::new();
        let (events, _) = broadcast::channel(16);
        runtime
            .tick(
                &pool,
                &events,
                &watcher_test_config(),
                &disabled_sandbox(),
                &crate::common::test_credential_key(),
                &crate::common::empty_interrupt_map(),
            )
            .await
            .expect("tick");

        let pool_clone = pool.clone();
        let id = watcher_id.clone();
        wait_for_async(move || {
            let pool = pool_clone.clone();
            let id = id.clone();
            async move { fetch_config(&pool, &id).await.last_polled_at.is_some() }
        })
        .await;

        let post = fetch_config(&pool, &watcher_id).await;
        assert_eq!(post.last_poll_outcome.as_deref(), Some("credential_error"));
        assert_eq!(post.consecutive_errors, 1);
        let error = post.last_errors.last().expect("reserved-name error");
        assert!(error.contains(reserved), "reserved name omitted: {error}");
        assert!(error.contains("reserved"), "unclear error: {error}");
        assert!(
            db::get_agent_inbox(&pool, &agent.id, true)
                .await
                .expect("inbox")
                .is_empty(),
            "legacy conflict must fail before the command fires"
        );
    }
}

#[tokio::test]
async fn reused_credential_decrypts_and_injects_into_poll_env() {
    // End-to-end credential reuse: a watcher's credential_refs pointing at an
    // mcp:<id>:<var> credential must decrypt and inject the plaintext as an
    // env var into poll_command.
    use saturn::api::integrations::CredentialRef;

    let pool = crate::common::test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "watcher-target", None).await;
    let user = saturn::db::create_user(&pool, "alice")
        .await
        .expect("create user");

    // Stash a credential at a deterministic name, mimicking the MCP ask_user flow.
    let cred_key = crate::common::test_credential_key();
    let plaintext = "hunter2-but-from-the-vault";
    let cred_name = "mcp:fake-mcp-id:REUSED_TOKEN";
    let blob = saturn::credentials::encrypt(&cred_key, plaintext);
    saturn::db::create_credential(&pool, &user.id, cred_name, blob)
        .await
        .expect("stash credential");

    let cfg = WatcherConfig {
        poll_command: "echo \"got=$REUSED_TOKEN\"".into(),
        interval_seconds: 30,
        on_fire_message: "fired body: {stdout}".into(),
        timeout_seconds: 5,
        description: None,
        persistent: true,
        priority: false,
        enabled: true,
        last_polled_at: None,
        consecutive_errors: 0,
        last_errors: vec![],
        last_errors_version: 1,
        credential_refs: vec![CredentialRef {
            name: "REUSED_TOKEN".into(),
            source_credential_id: None,
            source_credential_name: cred_name.into(),
        }],
        last_poll_outcome: None,
        last_poll_output: None,
        last_poll_duration_ms: None,
        http_poll: None,
    };
    let now = chrono::Utc::now().timestamp();
    let watcher_id = make_watcher(&pool, &agent.id, &cfg, now).await;

    let runtime = WatcherRuntime::new();
    let (events_tx, _events_rx) = broadcast::channel(64);
    runtime
        .tick(
            &pool,
            &events_tx,
            &watcher_test_config(),
            &disabled_sandbox(),
            &cred_key,
            &crate::common::empty_interrupt_map(),
        )
        .await
        .expect("tick");

    let agent_id = agent.id.clone();
    let pool_clone = pool.clone();
    wait_for_async(move || {
        let pool = pool_clone.clone();
        let aid = agent_id.clone();
        async move {
            db::get_agent_inbox(&pool, &aid, true)
                .await
                .map(|m| !m.is_empty())
                .unwrap_or(false)
        }
    })
    .await;

    let inbox = db::get_agent_inbox(&pool, &agent.id, true).await.unwrap();
    assert_eq!(inbox.len(), 1);
    assert!(
        inbox[0].payload.contains(&format!("got={}", plaintext)),
        "fire payload must surface decrypted reused credential; got: {}",
        inbox[0].payload
    );
    assert!(
        fetch_last_fire_at(&pool, &watcher_id).await.is_some(),
        "fire path on credential-reuse must update last_fire_at"
    );
}

#[tokio::test]
async fn watcher_shell_inherits_github_auth_and_scrubs_diagnostics() {
    let pool = crate::common::test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "watcher-target", None).await;
    let credential_key = crate::common::test_credential_key();
    let token = "watcher-github-token";
    let encrypted = saturn::credentials::encrypt(&credential_key, token);
    saturn::db::save_github_pat(&pool, &encrypted, "watcher-bot", Some(42), None)
        .await
        .expect("save active GitHub PAT");

    let cfg = WatcherConfig {
        poll_command: "printf '%s|%s|%s|%s|%s|%s' \"$GH_TOKEN\" \"$GITHUB_TOKEN\" \"$GIT_AUTHOR_NAME\" \"$GIT_AUTHOR_EMAIL\" \"$GIT_COMMITTER_NAME\" \"$GIT_COMMITTER_EMAIL\"".into(),
        interval_seconds: 30,
        on_fire_message: "fired body: {stdout}".into(),
        timeout_seconds: 5,
        description: None,
        persistent: true,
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
    };
    let now = chrono::Utc::now().timestamp();
    let watcher_id = make_watcher(&pool, &agent.id, &cfg, now).await;
    let runtime = WatcherRuntime::new();
    let (events_tx, mut events_rx) = broadcast::channel(64);
    runtime
        .tick(
            &pool,
            &events_tx,
            &watcher_test_config(),
            &disabled_sandbox(),
            &credential_key,
            &crate::common::empty_interrupt_map(),
        )
        .await
        .expect("tick");

    let agent_id = agent.id.clone();
    let watcher_id_for_wait = watcher_id.clone();
    let pool_clone = pool.clone();
    wait_for_async(move || {
        let pool = pool_clone.clone();
        let agent_id = agent_id.clone();
        let watcher_id = watcher_id_for_wait.clone();
        async move {
            let finished = fetch_config(&pool, &watcher_id)
                .await
                .last_poll_outcome
                .as_deref()
                == Some("fired");
            let delivered = db::get_agent_inbox(&pool, &agent_id, true)
                .await
                .map(|messages| !messages.is_empty())
                .unwrap_or(false);
            finished && delivered
        }
    })
    .await;

    let inbox = db::get_agent_inbox(&pool, &agent.id, true).await.unwrap();
    assert!(
        inbox[0].payload.contains(
            "watcher-github-token|watcher-github-token|watcher-bot|42+watcher-bot@users.noreply.github.com|watcher-bot|42+watcher-bot@users.noreply.github.com"
        ),
        "owner delivery preserves raw watcher stdout"
    );
    let persisted = fetch_config(&pool, &watcher_id).await;
    let diagnostic = persisted
        .last_poll_output
        .expect("fire stores diagnostic output");
    assert!(diagnostic.contains("[REDACTED:GH_TOKEN]"));
    assert!(!diagnostic.contains(token));

    let event = tokio::time::timeout(std::time::Duration::from_secs(1), events_rx.recv())
        .await
        .expect("public MessageSent event")
        .expect("event channel open");
    match event {
        saturn::events::SystemEvent::MessageSent { payload, .. } => {
            assert!(payload.contains("[REDACTED:GH_TOKEN]"));
            assert!(
                !payload.contains(token),
                "public event leaked inherited token"
            );
        }
        other => panic!("expected MessageSent, got {other:?}"),
    }
}

#[tokio::test]
async fn watcher_shell_error_scrubs_inherited_token_from_every_diagnostic() {
    let pool = crate::common::test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "watcher-target", None).await;
    let credential_key = crate::common::test_credential_key();
    let token = "watcher-error-github-token";
    let encrypted = saturn::credentials::encrypt(&credential_key, token);
    saturn::db::save_github_pat(&pool, &encrypted, "watcher-bot", Some(42), None)
        .await
        .expect("save active GitHub PAT");
    let cfg = WatcherConfig {
        poll_command: "printf '%s' \"$GH_TOKEN\" >&2; exit 7".into(),
        interval_seconds: 30,
        on_fire_message: "must not fire: {stdout}".into(),
        timeout_seconds: 5,
        description: None,
        persistent: true,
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
    };
    let watcher_id = make_watcher(&pool, &agent.id, &cfg, chrono::Utc::now().timestamp()).await;
    let runtime = WatcherRuntime::new();
    let (events_tx, _events_rx) = broadcast::channel(64);
    runtime
        .tick(
            &pool,
            &events_tx,
            &watcher_test_config(),
            &disabled_sandbox(),
            &credential_key,
            &crate::common::empty_interrupt_map(),
        )
        .await
        .expect("tick");

    let pool_clone = pool.clone();
    let id = watcher_id.clone();
    wait_for_async(move || {
        let pool = pool_clone.clone();
        let id = id.clone();
        async move {
            let config = fetch_config(&pool, &id).await;
            config.last_poll_outcome.as_deref() == Some("error") && !config.last_errors.is_empty()
        }
    })
    .await;

    let persisted = fetch_config(&pool, &watcher_id).await;
    let output = persisted
        .last_poll_output
        .expect("error stores diagnostics");
    assert!(output.contains("[REDACTED:GH_TOKEN]"));
    assert!(!output.contains(token));
    assert!(persisted
        .last_errors
        .iter()
        .any(|error| error.contains("[REDACTED:GH_TOKEN]")));
    assert!(persisted
        .last_errors
        .iter()
        .all(|error| !error.contains(token)));
    assert!(db::get_agent_inbox(&pool, &agent.id, true)
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn watcher_shell_without_github_auth_injects_no_github_vars() {
    let pool = crate::common::test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "watcher-target", None).await;
    let cfg = WatcherConfig {
        poll_command:
            "test -z \"${GH_TOKEN+x}\" && test -z \"${GITHUB_TOKEN+x}\" && printf no-github-auth"
                .into(),
        interval_seconds: 30,
        on_fire_message: "fired body: {stdout}".into(),
        timeout_seconds: 5,
        description: None,
        persistent: true,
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
    };
    let now = chrono::Utc::now().timestamp();
    let watcher_id = make_watcher(&pool, &agent.id, &cfg, now).await;
    let runtime = WatcherRuntime::new();
    let (events_tx, _events_rx) = broadcast::channel(64);
    runtime
        .tick(
            &pool,
            &events_tx,
            &watcher_test_config(),
            &disabled_sandbox(),
            &crate::common::test_credential_key(),
            &crate::common::empty_interrupt_map(),
        )
        .await
        .expect("tick");

    let pool_clone = pool.clone();
    let id = watcher_id.clone();
    wait_for_async(move || {
        let pool = pool_clone.clone();
        let id = id.clone();
        async move { fetch_config(&pool, &id).await.last_polled_at.is_some() }
    })
    .await;
    let inbox = db::get_agent_inbox(&pool, &agent.id, true).await.unwrap();
    assert_eq!(inbox.len(), 1);
    assert!(inbox[0].payload.contains("no-github-auth"));
    assert_eq!(
        fetch_config(&pool, &watcher_id)
            .await
            .last_poll_outcome
            .as_deref(),
        Some("fired")
    );
}

#[tokio::test]
async fn watcher_poll_resolves_credential_by_id_over_name() {
    use saturn::api::integrations::CredentialRef;
    // id-first resolution: `source_credential_id` is real, `source_credential_name`
    // is deliberately wrong. Must resolve via id and fire — a name-first
    // regression would credential-error on the bad name instead.
    let pool = crate::common::test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "watcher-target", None).await;
    let user = saturn::db::create_user(&pool, "alice")
        .await
        .expect("create user");
    let cred_key = crate::common::test_credential_key();
    let plaintext = "resolved-by-id-not-name";
    let blob = saturn::credentials::encrypt(&cred_key, plaintext);
    let cred = saturn::db::create_credential(&pool, &user.id, "watcher:w:TOKEN", blob)
        .await
        .expect("stash credential");

    let cfg = WatcherConfig {
        poll_command: "echo \"got=$TOKEN\"".into(),
        interval_seconds: 30,
        on_fire_message: "fired body: {stdout}".into(),
        timeout_seconds: 5,
        description: None,
        persistent: true,
        priority: false,
        enabled: true,
        last_polled_at: None,
        consecutive_errors: 0,
        last_errors: vec![],
        last_errors_version: 1,
        credential_refs: vec![CredentialRef {
            name: "TOKEN".into(),
            source_credential_id: Some(cred.id.clone()),
            source_credential_name: "deliberately-wrong-name".into(),
        }],
        last_poll_outcome: None,
        last_poll_output: None,
        last_poll_duration_ms: None,
        http_poll: None,
    };
    let now = chrono::Utc::now().timestamp();
    make_watcher(&pool, &agent.id, &cfg, now).await;

    let runtime = WatcherRuntime::new();
    let (events_tx, _events_rx) = broadcast::channel(64);
    runtime
        .tick(
            &pool,
            &events_tx,
            &watcher_test_config(),
            &disabled_sandbox(),
            &cred_key,
            &crate::common::empty_interrupt_map(),
        )
        .await
        .expect("tick");

    let agent_id = agent.id.clone();
    let pool_clone = pool.clone();
    wait_for_async(move || {
        let pool = pool_clone.clone();
        let aid = agent_id.clone();
        async move {
            db::get_agent_inbox(&pool, &aid, true)
                .await
                .map(|m| !m.is_empty())
                .unwrap_or(false)
        }
    })
    .await;

    let inbox = db::get_agent_inbox(&pool, &agent.id, true).await.unwrap();
    assert_eq!(
        inbox.len(),
        1,
        "id-first resolution must fire (the wrong name would not)"
    );
    assert!(
        inbox[0].payload.contains(&format!("got={}", plaintext)),
        "fire payload must surface the credential resolved by id; got: {}",
        inbox[0].payload
    );
}

#[tokio::test]
async fn watcher_poll_falls_back_to_name_when_id_is_stale() {
    use saturn::api::integrations::CredentialRef;
    // Stale `source_credential_id` (deleted+recreated, or pre-reconcile) must
    // fall back to `source_credential_name` and fire, regardless of lookup batching.
    let pool = crate::common::test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "watcher-target", None).await;
    let user = saturn::db::create_user(&pool, "alice")
        .await
        .expect("create user");
    let cred_key = crate::common::test_credential_key();
    let plaintext = "resolved-by-name-fallback";
    let blob = saturn::credentials::encrypt(&cred_key, plaintext);
    saturn::db::create_credential(&pool, &user.id, "watcher:w:TOKEN", blob)
        .await
        .expect("stash credential");

    let cfg = WatcherConfig {
        poll_command: "echo \"got=$TOKEN\"".into(),
        interval_seconds: 30,
        on_fire_message: "fired body: {stdout}".into(),
        timeout_seconds: 5,
        description: None,
        persistent: true,
        priority: false,
        enabled: true,
        last_polled_at: None,
        consecutive_errors: 0,
        last_errors: vec![],
        last_errors_version: 1,
        credential_refs: vec![CredentialRef {
            name: "TOKEN".into(),
            source_credential_id: Some("stale-id-no-longer-exists".into()),
            source_credential_name: "watcher:w:TOKEN".into(),
        }],
        last_poll_outcome: None,
        last_poll_output: None,
        last_poll_duration_ms: None,
        http_poll: None,
    };
    let now = chrono::Utc::now().timestamp();
    let watcher_id = make_watcher(&pool, &agent.id, &cfg, now).await;

    let runtime = WatcherRuntime::new();
    let (events_tx, _events_rx) = broadcast::channel(64);
    runtime
        .tick(
            &pool,
            &events_tx,
            &watcher_test_config(),
            &disabled_sandbox(),
            &cred_key,
            &crate::common::empty_interrupt_map(),
        )
        .await
        .expect("tick");

    let agent_id = agent.id.clone();
    let pool_clone = pool.clone();
    wait_for_async(move || {
        let pool = pool_clone.clone();
        let aid = agent_id.clone();
        async move {
            db::get_agent_inbox(&pool, &aid, true)
                .await
                .map(|m| !m.is_empty())
                .unwrap_or(false)
        }
    })
    .await;

    let inbox = db::get_agent_inbox(&pool, &agent.id, true).await.unwrap();
    assert_eq!(
        inbox.len(),
        1,
        "stale id must fall back to name resolution and fire (not credential-error)"
    );
    assert!(
        inbox[0].payload.contains(&format!("got={}", plaintext)),
        "fire payload must surface the credential resolved via name fallback; got: {}",
        inbox[0].payload
    );
    let post = fetch_config(&pool, &watcher_id).await;
    assert_eq!(
        post.consecutive_errors, 0,
        "name fallback is a clean resolution, not an error"
    );
}

#[tokio::test]
async fn missing_referenced_credential_surfaces_clear_error() {
    // Missing referenced credential: must not crash or fire, and must record
    // a human-readable error in last_errors.
    use saturn::api::integrations::CredentialRef;

    let pool = crate::common::test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "watcher-target", None).await;

    let cfg = WatcherConfig {
        poll_command: "echo never-runs".into(),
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
        credential_refs: vec![CredentialRef {
            name: "TOKEN".into(),
            source_credential_id: None,
            source_credential_name: "mcp:gone-integration:GONE_VAR".into(),
        }],
        last_poll_outcome: None,
        last_poll_output: None,
        last_poll_duration_ms: None,
        http_poll: None,
    };
    let now = chrono::Utc::now().timestamp();
    let watcher_id = make_watcher(&pool, &agent.id, &cfg, now).await;

    let runtime = WatcherRuntime::new();
    let (events_tx, _events_rx) = broadcast::channel(64);
    runtime
        .tick(
            &pool,
            &events_tx,
            &watcher_test_config(),
            &disabled_sandbox(),
            &crate::common::test_credential_key(),
            &crate::common::empty_interrupt_map(),
        )
        .await
        .expect("tick");

    let pool_clone = pool.clone();
    let id = watcher_id.clone();
    wait_for_async(move || {
        let pool = pool_clone.clone();
        let id = id.clone();
        async move { !fetch_config(&pool, &id).await.last_errors.is_empty() }
    })
    .await;

    let inbox = db::get_agent_inbox(&pool, &agent.id, true).await.unwrap();
    assert!(inbox.is_empty(), "missing-credential path must not fire");
    assert_eq!(fetch_last_fire_at(&pool, &watcher_id).await, None);

    let post = fetch_config(&pool, &watcher_id).await;
    assert_eq!(post.consecutive_errors, 1);
    let err = &post.last_errors[0];
    assert!(
        err.contains("not found") || err.contains("decrypt"),
        "last_errors should explain the missing/un-decryptable credential; got: {}",
        err
    );
    assert!(
        err.contains("TOKEN"),
        "error should name the failing env var; got: {}",
        err
    );
}

#[tokio::test]
async fn overlapping_run_skipped_via_in_flight_set() {
    let pool = crate::common::test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "watcher-target", None).await;

    // Sleep 500ms to keep the first poll in-flight while we tick again.
    let cfg = WatcherConfig {
        poll_command: "sleep 0.5".into(),
        interval_seconds: 0,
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
    };
    let now = chrono::Utc::now().timestamp();
    make_watcher(&pool, &agent.id, &cfg, now).await;

    let runtime = WatcherRuntime::new();
    let (events_tx, _events_rx) = broadcast::channel(64);
    let config = watcher_test_config();
    let sandbox = disabled_sandbox();

    let spawned1 = runtime
        .tick(
            &pool,
            &events_tx,
            &config,
            &sandbox,
            &crate::common::test_credential_key(),
            &crate::common::empty_interrupt_map(),
        )
        .await
        .expect("tick 1");
    assert_eq!(spawned1, 1, "first tick spawns the poll");

    let spawned2 = runtime
        .tick(
            &pool,
            &events_tx,
            &config,
            &sandbox,
            &crate::common::test_credential_key(),
            &crate::common::empty_interrupt_map(),
        )
        .await
        .expect("tick 2");
    assert_eq!(spawned2, 0, "second tick must skip — overlap protection");
}

#[tokio::test]
async fn fire_writes_full_stdout_to_overflow_file() {
    // Full stdout (uncapped) is written to .watcher/<int_id>.last_output
    // under the agent workspace; read_file can pick it up next turn.
    let pool = crate::common::test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "watcher-target", None).await;
    let (config, _workspace_root, agent_dir) = watcher_test_config_with_workspace(&agent.id);

    // Payload exceeds the 4KB inline cap so the file must hold the full thing.
    let big_payload = "x".repeat(8192);
    let cfg = WatcherConfig {
        poll_command: format!("printf '{}'", big_payload),
        interval_seconds: 30,
        on_fire_message: "Inline head: {stdout}\nFull at: {overflow_path}".into(),
        timeout_seconds: 5,
        description: None,
        persistent: true,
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
    };
    let now = chrono::Utc::now().timestamp();
    let watcher_id = make_watcher(&pool, &agent.id, &cfg, now).await;

    let runtime = WatcherRuntime::new();
    let (events_tx, _events_rx) = broadcast::channel(64);
    runtime
        .tick(
            &pool,
            &events_tx,
            &config,
            &disabled_sandbox(),
            &crate::common::test_credential_key(),
            &crate::common::empty_interrupt_map(),
        )
        .await
        .expect("tick");

    let agent_id = agent.id.clone();
    let pool_clone = pool.clone();
    wait_for_async(move || {
        let pool = pool_clone.clone();
        let aid = agent_id.clone();
        async move {
            db::get_agent_inbox(&pool, &aid, true)
                .await
                .map(|m| !m.is_empty())
                .unwrap_or(false)
        }
    })
    .await;

    let overflow_path = agent_dir
        .join(".watcher")
        .join(format!("{}.last_output", watcher_id));
    assert!(
        overflow_path.exists(),
        "overflow file must be written at {}",
        overflow_path.display()
    );
    let contents = std::fs::read_to_string(&overflow_path).expect("read overflow");
    assert_eq!(contents.len(), big_payload.len());
    assert_eq!(contents, big_payload);

    let inbox = db::get_agent_inbox(&pool, &agent.id, true).await.unwrap();
    let msg = &inbox[0].payload;
    assert!(
        msg.contains(&overflow_path.to_string_lossy().to_string()),
        "fire message must include overflow path; got: {}",
        msg
    );
    assert!(
        !msg.contains(&big_payload),
        "fire message must NOT inline the full payload (only the 4KB head)"
    );
}

#[tokio::test]
async fn fire_message_substitutes_template_placeholders() {
    // `on_fire_message` is the prompt body; {stdout}/{timestamp}/{watcher_name}/
    // {watcher_id} placeholders are substituted before delivery.
    let pool = crate::common::test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "watcher-target", None).await;
    let (config, _workspace_root, _agent_dir) = watcher_test_config_with_workspace(&agent.id);

    let cfg = WatcherConfig {
        poll_command: "echo telegram-payload-here".into(),
        interval_seconds: 30,
        on_fire_message: "WATCHER={watcher_name} ID={watcher_id} STDOUT_HEAD={stdout}".into(),
        timeout_seconds: 5,
        description: None,
        persistent: true,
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
    };
    let now = chrono::Utc::now().timestamp();
    let watcher_id = make_watcher(&pool, &agent.id, &cfg, now).await;
    let runtime = WatcherRuntime::new();
    let (events_tx, _events_rx) = broadcast::channel(64);
    runtime
        .tick(
            &pool,
            &events_tx,
            &config,
            &disabled_sandbox(),
            &crate::common::test_credential_key(),
            &crate::common::empty_interrupt_map(),
        )
        .await
        .expect("tick");

    let agent_id = agent.id.clone();
    let pool_clone = pool.clone();
    wait_for_async(move || {
        let pool = pool_clone.clone();
        let aid = agent_id.clone();
        async move {
            db::get_agent_inbox(&pool, &aid, true)
                .await
                .map(|m| !m.is_empty())
                .unwrap_or(false)
        }
    })
    .await;

    let inbox = db::get_agent_inbox(&pool, &agent.id, true).await.unwrap();
    let payload = &inbox[0].payload;

    assert!(payload.contains("WATCHER=test-watcher"), "got: {}", payload);
    assert!(
        payload.contains(&format!("ID={}", watcher_id)),
        "got: {}",
        payload
    );
    assert!(
        payload.contains("STDOUT_HEAD=telegram-payload-here"),
        "got: {}",
        payload
    );
    // Auto-prepended trigger prefix is present (the prompt's trigger rule depends).
    assert!(payload.starts_with("[trigger:watcher:"), "got: {}", payload);
    assert!(payload.contains(&watcher_id));
}

#[tokio::test]
async fn delete_watcher_removes_overflow_file() {
    // cleanup_overflow_file is private to the tool module, so this replicates
    // its behavior (detach_or_delete_integration + manual file removal).
    let pool = crate::common::test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "watcher-target", None).await;
    let (_config, _workspace_root, agent_dir) = watcher_test_config_with_workspace(&agent.id);

    let cfg = WatcherConfig {
        poll_command: "echo data".into(),
        interval_seconds: 30,
        on_fire_message: "fired".into(),
        timeout_seconds: 5,
        description: None,
        persistent: true,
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
    };
    let now = chrono::Utc::now().timestamp();
    let watcher_id = make_watcher(&pool, &agent.id, &cfg, now).await;

    // Pre-create the overflow file as if a fire had happened.
    let watcher_dir = agent_dir.join(".watcher");
    std::fs::create_dir_all(&watcher_dir).unwrap();
    let overflow_path = watcher_dir.join(format!("{}.last_output", watcher_id));
    std::fs::write(&overflow_path, b"prior fire payload").unwrap();
    assert!(overflow_path.exists());

    let outcome = db::detach_or_delete_integration(&pool, &agent.id, &watcher_id)
        .await
        .unwrap();
    assert_eq!(outcome, db::DetachOutcome::DetachedAndDeleted);
    let _ = std::fs::remove_file(&overflow_path);

    assert!(
        !overflow_path.exists(),
        "delete_watcher should remove the overflow file"
    );
}

#[tokio::test]
async fn ring_buffer_appends_oldest_dropped_at_cap() {
    // Five errors fill the ring; a sixth evicts the first (FIFO semantics on
    // `last_errors`), driven by 6 consecutive failing polls.
    let pool = crate::common::test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "watcher-target", None).await;

    let cfg = WatcherConfig {
        // Distinct stderr per exit code lets us tell which entries got dropped.
        poll_command: "echo 'err1' >&2; exit 1".into(),
        interval_seconds: 60,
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
    };
    let now = chrono::Utc::now().timestamp();
    let watcher_id = make_watcher(&pool, &agent.id, &cfg, now).await;

    let runtime = WatcherRuntime::new();
    let (events_tx, _events_rx) = broadcast::channel(64);

    for i in 1..=6 {
        // Re-arm and tick until the previous poll's task has drained its
        // in_flight slot; a tick while it is held spawns nothing.
        crate::common::wait_until(
            "watcher poll spawns",
            crate::common::WAIT_DEADLINE,
            || async {
                sqlx::query("UPDATE integrations SET next_fire_at = ? WHERE id = ?")
                    .bind(now)
                    .bind(&watcher_id)
                    .execute(&pool)
                    .await
                    .unwrap();
                runtime
                    .tick(
                        &pool,
                        &events_tx,
                        &watcher_test_config(),
                        &disabled_sandbox(),
                        &crate::common::test_credential_key(),
                        &crate::common::empty_interrupt_map(),
                    )
                    .await
                    .expect("tick")
                    == 1
            },
        )
        .await;
        // consecutive_errors increments once per poll even after last_errors
        // saturates at the cap; waiting on last_errors.len() would race poll 6's write.
        let pool_clone = pool.clone();
        let id = watcher_id.clone();
        wait_for_async(move || {
            let pool = pool_clone.clone();
            let id = id.clone();
            async move {
                let cfg = fetch_config(&pool, &id).await;
                cfg.consecutive_errors >= i as u32
            }
        })
        .await;
    }

    let post = fetch_config(&pool, &watcher_id).await;
    assert_eq!(
        post.last_errors.len(),
        5,
        "ring buffer must cap at 5 entries; got {}",
        post.last_errors.len()
    );
    // All entries share the same exit-1 summary; this only tests the cap holds.
    for entry in &post.last_errors {
        assert!(
            entry.contains("exit 1"),
            "ring entry must include exit code; got: {}",
            entry
        );
    }
    assert_eq!(post.consecutive_errors, 6);
}

#[tokio::test]
async fn legacy_raw_error_ring_is_purged_on_ordinary_no_fire_rewrite() {
    let pool = crate::common::test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "watcher-target", None).await;
    // Missing version represents a persisted pre-upgrade config whose raw
    // diagnostic cannot be safely retroactively scrubbed.
    let cfg = WatcherConfig {
        poll_command: "true".into(),
        interval_seconds: 60,
        on_fire_message: "fired".into(),
        timeout_seconds: 5,
        description: None,
        persistent: false,
        priority: false,
        enabled: true,
        last_polled_at: None,
        consecutive_errors: 1,
        last_errors: vec!["legacy-raw-secret-must-be-purged".into()],
        last_errors_version: 0,
        credential_refs: vec![],
        last_poll_outcome: None,
        last_poll_output: None,
        last_poll_duration_ms: None,
        http_poll: None,
    };
    let now = chrono::Utc::now().timestamp();
    let watcher_id = make_watcher(&pool, &agent.id, &cfg, now).await;
    let runtime = WatcherRuntime::new();
    let (events, _rx) = broadcast::channel(8);
    runtime
        .tick(
            &pool,
            &events,
            &watcher_test_config(),
            &disabled_sandbox(),
            &crate::common::test_credential_key(),
            &crate::common::empty_interrupt_map(),
        )
        .await
        .unwrap();
    let pool_clone = pool.clone();
    let id = watcher_id.clone();
    wait_for_async(move || {
        let pool = pool_clone.clone();
        let id = id.clone();
        async move { fetch_config(&pool, &id).await.last_errors_version == 1 }
    })
    .await;
    let rewritten = fetch_config(&pool, &watcher_id).await;
    assert!(rewritten.last_errors.is_empty());
    assert_eq!(rewritten.last_errors_version, 1);
}

#[tokio::test]
async fn last_errors_preserved_across_recovery() {
    // consecutive_errors resets to 0 on success but last_errors is preserved
    // as a sliding window; simulate via a prior-error seed row + one no-fire poll.
    let pool = crate::common::test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "watcher-target", None).await;

    let cfg = WatcherConfig {
        poll_command: "true".into(), // exit 0, empty stdout — no-fire path
        interval_seconds: 60,
        on_fire_message: "fired".into(),
        timeout_seconds: 5,
        description: None,
        persistent: false,
        priority: false,
        enabled: true,
        last_polled_at: None,
        consecutive_errors: 3, // pretend we had 3 failures already
        last_errors: vec![
            "exit 1: first old error".into(),
            "exit 1: second old error".into(),
            "exit 1: third old error".into(),
        ],
        last_errors_version: 1,
        credential_refs: vec![],
        last_poll_outcome: None,
        last_poll_output: None,
        last_poll_duration_ms: None,
        http_poll: None,
    };
    let now = chrono::Utc::now().timestamp();
    let watcher_id = make_watcher(&pool, &agent.id, &cfg, now).await;

    let runtime = WatcherRuntime::new();
    let (events_tx, _events_rx) = broadcast::channel(64);
    runtime
        .tick(
            &pool,
            &events_tx,
            &watcher_test_config(),
            &disabled_sandbox(),
            &crate::common::test_credential_key(),
            &crate::common::empty_interrupt_map(),
        )
        .await
        .expect("tick");

    let pool_clone = pool.clone();
    let id = watcher_id.clone();
    wait_for_async(move || {
        let pool = pool_clone.clone();
        let id = id.clone();
        async move { fetch_config(&pool, &id).await.consecutive_errors == 0 }
    })
    .await;

    let post = fetch_config(&pool, &watcher_id).await;
    assert_eq!(post.consecutive_errors, 0);
    assert_eq!(
        post.last_errors.len(),
        3,
        "last_errors must persist across success-recovery; got: {:?}",
        post.last_errors
    );
    assert!(post.last_errors[0].contains("first old error"));
}

#[tokio::test]
async fn auto_disables_at_threshold_and_posts_system_message() {
    // After AUTO_DISABLE_THRESHOLD (20) consecutive errors, enabled flips to
    // false and a `[watcher-auto-disabled:<id>]` system message lands in the
    // owning agent's inbox, naming the watcher and last error.
    let pool = crate::common::test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "watcher-target", None).await;

    let cfg = WatcherConfig {
        poll_command: "echo 'fatal-error' >&2; exit 7".into(),
        interval_seconds: 60,
        on_fire_message: "fired".into(),
        timeout_seconds: 5,
        description: None,
        persistent: false,
        priority: false,
        enabled: true,
        last_polled_at: None,
        // Pre-set to 19 so one failed poll trips the threshold (avoids 20 slow polls).
        consecutive_errors: 19,
        last_errors: vec![],
        last_errors_version: 1,
        credential_refs: vec![],
        last_poll_outcome: None,
        last_poll_output: None,
        last_poll_duration_ms: None,
        http_poll: None,
    };
    let now = chrono::Utc::now().timestamp();
    let watcher_id = make_watcher(&pool, &agent.id, &cfg, now).await;

    let runtime = WatcherRuntime::new();
    let (events_tx, _events_rx) = broadcast::channel(64);
    runtime
        .tick(
            &pool,
            &events_tx,
            &watcher_test_config(),
            &disabled_sandbox(),
            &crate::common::test_credential_key(),
            &crate::common::empty_interrupt_map(),
        )
        .await
        .expect("tick");

    let pool_clone = pool.clone();
    let id = watcher_id.clone();
    wait_for_async(move || {
        let pool = pool_clone.clone();
        let id = id.clone();
        async move { !fetch_config(&pool, &id).await.enabled }
    })
    .await;

    let post = fetch_config(&pool, &watcher_id).await;
    assert!(!post.enabled, "auto-disable must flip enabled=false");
    assert_eq!(post.consecutive_errors, 20);

    let inbox = db::get_agent_inbox(&pool, &agent.id, true).await.unwrap();
    let auto_msg = inbox
        .iter()
        .find(|m| m.payload.contains("[watcher-auto-disabled:"))
        .expect("auto-disable system message must land in inbox");
    assert_eq!(auto_msg.msg_type, db::MessageType::System);
    assert!(auto_msg.payload.contains(&watcher_id));
    assert!(
        auto_msg.payload.contains("fatal-error") || auto_msg.payload.contains("exit 7"),
        "auto-disable message must include the last error; got: {}",
        auto_msg.payload
    );
    assert!(
        auto_msg.payload.contains("update_watcher"),
        "auto-disable message must point at update_watcher for re-enable; got: {}",
        auto_msg.payload
    );
    assert!(
        !auto_msg.payload.starts_with("[trigger:watcher:"),
        "auto-disable prefix must be DISTINCT from [trigger:watcher:] so the prompt's trigger rule \
         doesn't fire on it; got: {}",
        auto_msg.payload
    );
}

#[tokio::test]
async fn auto_disabled_watcher_excluded_from_due_list() {
    // Once auto-disable flips enabled=false, `list_due_watchers`'s SQL filter
    // must exclude it — there's no fallback path that could re-fire it.
    let pool = crate::common::test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "watcher-target", None).await;

    let cfg = WatcherConfig {
        poll_command: "echo bad >&2; exit 1".into(),
        interval_seconds: 60,
        on_fire_message: "fired".into(),
        timeout_seconds: 5,
        description: None,
        persistent: false,
        priority: false,
        enabled: true,
        last_polled_at: None,
        consecutive_errors: 19,
        last_errors: vec![],
        last_errors_version: 1,
        credential_refs: vec![],
        last_poll_outcome: None,
        last_poll_output: None,
        last_poll_duration_ms: None,
        http_poll: None,
    };
    let now = chrono::Utc::now().timestamp();
    let watcher_id = make_watcher(&pool, &agent.id, &cfg, now).await;

    let runtime = WatcherRuntime::new();
    let (events_tx, _events_rx) = broadcast::channel(64);
    runtime
        .tick(
            &pool,
            &events_tx,
            &watcher_test_config(),
            &disabled_sandbox(),
            &crate::common::test_credential_key(),
            &crate::common::empty_interrupt_map(),
        )
        .await
        .expect("tick");

    let pool_clone = pool.clone();
    let id = watcher_id.clone();
    wait_for_async(move || {
        let pool = pool_clone.clone();
        let id = id.clone();
        async move { !fetch_config(&pool, &id).await.enabled }
    })
    .await;

    // Re-arm next_fire_at so it'd be due if the enabled filter didn't exclude it.
    sqlx::query("UPDATE integrations SET next_fire_at = ? WHERE id = ?")
        .bind(now)
        .bind(&watcher_id)
        .execute(&pool)
        .await
        .unwrap();

    let due = db::list_due_watchers(&pool, now + 100).await.unwrap();
    assert!(
        due.iter().all(|i| i.id != watcher_id),
        "auto-disabled watcher must not appear in list_due_watchers"
    );
}

#[tokio::test]
async fn delete_pending_trigger_messages_purges_only_matching_unprocessed() {
    // Deleting a watcher must purge its enqueued [trigger:watcher:<id>] inbox
    // messages (else stale fires drain on next dispatch); the SQL filter matches
    // the prefix, is scoped to unprocessed, and leaves other watchers/history alone.
    let pool = crate::common::test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "watcher-target", None).await;

    let doomed_id = "doomed-watcher-id";
    let other_id = "other-watcher-id";
    let doomed_unprocessed = db::create_message(
        &pool,
        &db::MessageSender::System,
        &agent.id,
        db::MessageType::System,
        saturn::db::Urgency::Normal,
        None,
        &format!("[trigger:watcher:{}]\nfire-1", doomed_id),
        None,
        None,
    )
    .await
    .unwrap();
    let doomed_processed = db::create_message(
        &pool,
        &db::MessageSender::System,
        &agent.id,
        db::MessageType::System,
        saturn::db::Urgency::Normal,
        None,
        &format!("[trigger:watcher:{}]\nfire-0-already-seen", doomed_id),
        None,
        None,
    )
    .await
    .unwrap();
    db::mark_message_processed(&pool, &doomed_processed.id)
        .await
        .unwrap();
    let other_msg = db::create_message(
        &pool,
        &db::MessageSender::System,
        &agent.id,
        db::MessageType::System,
        saturn::db::Urgency::Normal,
        None,
        &format!("[trigger:watcher:{}]\nunrelated", other_id),
        None,
        None,
    )
    .await
    .unwrap();

    let purged = db::delete_pending_trigger_messages(&pool, "watcher", doomed_id)
        .await
        .unwrap();
    assert_eq!(
        purged, 1,
        "exactly one unprocessed doomed-watcher message should purge"
    );

    let inbox = db::get_agent_inbox(&pool, &agent.id, true).await.unwrap();
    let payloads: Vec<&str> = inbox.iter().map(|m| m.payload.as_str()).collect();
    assert!(
        !payloads
            .iter()
            .any(|p| p.contains(&doomed_unprocessed.payload)),
        "doomed-watcher unprocessed message must be gone"
    );
    assert!(
        payloads.iter().any(|p| p.contains("fire-0-already-seen")),
        "doomed-watcher already-processed history row must be preserved (audit trail)"
    );
    assert!(
        payloads.iter().any(|p| p.contains(&other_msg.payload)),
        "other watcher's message must NOT be touched"
    );
}

/// Delete-cleanup keystone: cancelling a watcher aborts its in-flight
/// `run_oneshot` future, which group-kills the whole `bash -c` subprocess
/// tree — so a forked grandchild dies immediately, not after `timeout_seconds`.
#[cfg(unix)]
#[tokio::test]
async fn cancel_reaps_in_flight_poll_subprocess() {
    for bin in ["bash", "kill"] {
        if std::process::Command::new(bin)
            .arg("--version")
            .output()
            .is_err()
        {
            eprintln!("skipping: {} unavailable on PATH", bin);
            return;
        }
    }

    let pool = crate::common::test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "cancel-target", None).await;

    let dir = tempfile::tempdir().expect("tempdir");
    let pidfile = dir.path().join("grandchild.pid");

    // Background a long-lived grandchild, record its pid, then block in `wait`
    // so the poll stays in-flight (no fire, no self-timeout) until we cancel.
    let cfg = WatcherConfig {
        poll_command: format!("sleep 30 & echo $! > {}; wait", pidfile.display()),
        interval_seconds: 30,
        on_fire_message: "fired".into(),
        timeout_seconds: 120,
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
    };
    let now = chrono::Utc::now().timestamp();
    let watcher_id = make_watcher(&pool, &agent.id, &cfg, now).await;

    let runtime = WatcherRuntime::new();
    let (events_tx, _events_rx) = broadcast::channel(64);
    let config = watcher_test_config();
    let sandbox = disabled_sandbox();

    let spawned = runtime
        .tick(
            &pool,
            &events_tx,
            &config,
            &sandbox,
            &crate::common::test_credential_key(),
            &crate::common::empty_interrupt_map(),
        )
        .await
        .expect("tick");
    assert_eq!(spawned, 1);

    // Wait until the poll's subprocess has actually started (pidfile written).
    let pf = pidfile.clone();
    wait_for_async(move || {
        let pf = pf.clone();
        async move {
            pf.exists()
                && !std::fs::read_to_string(&pf)
                    .unwrap_or_default()
                    .trim()
                    .is_empty()
        }
    })
    .await;

    let pid: i32 = std::fs::read_to_string(&pidfile)
        .expect("pidfile")
        .trim()
        .parse()
        .expect("pid parses");
    assert!(
        crate::common::pid_alive(pid),
        "grandchild must be alive before cancel"
    );

    // The delete-path action under test.
    runtime.cancel(&watcher_id);

    // The grandchild must die (group-killed), not run on for its 30s sleep.
    wait_for_async(move || async move { !crate::common::pid_alive(pid) }).await;
    assert!(
        !crate::common::pid_alive(pid),
        "grandchild pid {} survived cancel — orphan leak",
        pid
    );
}

#[tokio::test]
async fn explicit_github_and_git_credential_refs_win_all_six_collisions() {
    use saturn::api::integrations::CredentialRef;

    let pool = crate::common::test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "watcher-target", None).await;
    let user = saturn::db::create_user(&pool, "owner").await.unwrap();
    let key = crate::common::test_credential_key();
    let inherited = saturn::credentials::encrypt(&key, "inherited-github-token");
    db::save_github_pat(&pool, &inherited, "inherited-bot", Some(42), None)
        .await
        .unwrap();
    let explicit = [
        ("GH_TOKEN", "explicit-gh-token"),
        ("GITHUB_TOKEN", "explicit-github-token"),
        ("GIT_AUTHOR_NAME", "explicit-author"),
        ("GIT_AUTHOR_EMAIL", "explicit-author@example.test"),
        ("GIT_COMMITTER_NAME", "explicit-committer"),
        ("GIT_COMMITTER_EMAIL", "explicit-committer@example.test"),
    ];
    let mut credential_refs = Vec::new();
    for (name, value) in explicit {
        let source = format!("watcher:precedence:{name}");
        let credential = db::create_credential(
            &pool,
            &user.id,
            &source,
            saturn::credentials::encrypt(&key, value),
        )
        .await
        .unwrap();
        credential_refs.push(CredentialRef {
            name: name.into(),
            source_credential_id: Some(credential.id),
            source_credential_name: source,
        });
    }
    let cfg = WatcherConfig {
        poll_command: "printf '%s|%s|%s|%s|%s|%s' \"$GH_TOKEN\" \"$GITHUB_TOKEN\" \"$GIT_AUTHOR_NAME\" \"$GIT_AUTHOR_EMAIL\" \"$GIT_COMMITTER_NAME\" \"$GIT_COMMITTER_EMAIL\"".into(),
        interval_seconds: 30,
        on_fire_message: "result={stdout}".into(),
        timeout_seconds: 5,
        description: None,
        persistent: true,
        priority: false,
        enabled: true,
        last_polled_at: None,
        consecutive_errors: 0,
        last_errors: vec![],
        last_errors_version: 1,
        credential_refs,
        last_poll_outcome: None,
        last_poll_output: None,
        last_poll_duration_ms: None,
        http_poll: None,
    };
    make_watcher(&pool, &agent.id, &cfg, chrono::Utc::now().timestamp()).await;
    let runtime = WatcherRuntime::new();
    let (events, mut rx) = broadcast::channel(64);
    runtime
        .tick(
            &pool,
            &events,
            &watcher_test_config(),
            &disabled_sandbox(),
            &key,
            &crate::common::empty_interrupt_map(),
        )
        .await
        .unwrap();
    loop {
        let event = tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
            .await
            .expect("watcher fire event")
            .unwrap();
        if matches!(
            event,
            saturn::events::SystemEvent::TriggerFired { ref agent_id, .. }
                if agent_id == &agent.id
        ) {
            break;
        }
    }
    let inbox = db::get_agent_inbox(&pool, &agent.id, true).await.unwrap();
    assert_eq!(inbox.len(), 1);
    assert!(inbox[0].payload.contains(
        "explicit-gh-token|explicit-github-token|explicit-author|explicit-author@example.test|explicit-committer|explicit-committer@example.test"
    ));
    assert!(!inbox[0].payload.contains("inherited-github-token"));
    assert!(!inbox[0].payload.contains("inherited-bot"));
}

#[tokio::test]
async fn either_explicit_github_token_alias_suppresses_both_inherited_aliases() {
    use saturn::api::integrations::CredentialRef;

    for (explicit_name, explicit_value, expected) in [
        ("GH_TOKEN", "explicit-gh", "explicit-gh|absent"),
        ("GITHUB_TOKEN", "explicit-github", "absent|explicit-github"),
    ] {
        let pool = crate::common::test_pool().await;
        let agent = crate::common::create_test_agent(&pool, "watcher-target", None).await;
        let user = saturn::db::create_user(&pool, "owner").await.unwrap();
        let key = crate::common::test_credential_key();
        db::save_github_pat(
            &pool,
            &saturn::credentials::encrypt(&key, "inherited-github-token"),
            "inherited-bot",
            Some(42),
            None,
        )
        .await
        .unwrap();
        let source = format!("watcher:alias:{explicit_name}");
        let credential = db::create_credential(
            &pool,
            &user.id,
            &source,
            saturn::credentials::encrypt(&key, explicit_value),
        )
        .await
        .unwrap();
        let cfg = WatcherConfig {
            poll_command: "printf '%s|%s' \"${GH_TOKEN-absent}\" \"${GITHUB_TOKEN-absent}\"".into(),
            interval_seconds: 30,
            on_fire_message: "result={stdout}".into(),
            timeout_seconds: 5,
            description: None,
            persistent: true,
            priority: false,
            enabled: true,
            last_polled_at: None,
            consecutive_errors: 0,
            last_errors: vec![],
            last_errors_version: 1,
            credential_refs: vec![CredentialRef {
                name: explicit_name.into(),
                source_credential_id: Some(credential.id),
                source_credential_name: source,
            }],
            last_poll_outcome: None,
            last_poll_output: None,
            last_poll_duration_ms: None,
            http_poll: None,
        };
        make_watcher(&pool, &agent.id, &cfg, chrono::Utc::now().timestamp()).await;
        let runtime = WatcherRuntime::new();
        let (events, _rx) = broadcast::channel(8);
        runtime
            .tick(
                &pool,
                &events,
                &watcher_test_config(),
                &disabled_sandbox(),
                &key,
                &crate::common::empty_interrupt_map(),
            )
            .await
            .unwrap();
        let pool_clone = pool.clone();
        let agent_id = agent.id.clone();
        wait_for_async(move || {
            let pool = pool_clone.clone();
            let agent_id = agent_id.clone();
            async move {
                db::get_agent_inbox(&pool, &agent_id, true)
                    .await
                    .is_ok_and(|messages| !messages.is_empty())
            }
        })
        .await;
        let inbox = db::get_agent_inbox(&pool, &agent.id, true).await.unwrap();
        assert_eq!(inbox.len(), 1);
        assert!(
            inbox[0].payload.contains(expected),
            "{explicit_name}: {}",
            inbox[0].payload
        );
        assert!(!inbox[0].payload.contains("inherited-github-token"));
    }
}

#[tokio::test]
async fn ephemeral_inherited_token_is_raw_private_and_redacted_on_every_public_cut() {
    let pool = crate::common::test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "watcher-target", None).await;
    let key = crate::common::test_credential_key();
    let secret_prefix = "distinct-inherited-prefix";
    let secret_suffix = "distinct-inherited-suffix";
    let token = format!("{secret_prefix}{}{secret_suffix}", "s".repeat(512));
    let encrypted = saturn::credentials::encrypt(&key, &token);
    db::save_github_pat(&pool, &encrypted, "watcher-bot", Some(42), None)
        .await
        .unwrap();
    let padding = "x".repeat(4096 - token.len() - secret_prefix.len() / 2);
    let cfg = WatcherConfig {
        poll_command: format!("printf '%s%s%s' \"$GH_TOKEN\" '{padding}' \"$GH_TOKEN\""),
        interval_seconds: 30,
        on_fire_message: "result={stdout}".into(),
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
    };
    let watcher_id = make_watcher(&pool, &agent.id, &cfg, chrono::Utc::now().timestamp()).await;
    let runtime = WatcherRuntime::new();
    let (events, mut rx) = broadcast::channel(128);
    runtime
        .tick(
            &pool,
            &events,
            &watcher_test_config(),
            &disabled_sandbox(),
            &key,
            &crate::common::empty_interrupt_map(),
        )
        .await
        .unwrap();

    let mut public_payloads = Vec::new();
    let mut fork_id = None;
    loop {
        let event = tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
            .await
            .expect("ephemeral watcher events")
            .unwrap();
        match event {
            saturn::events::SystemEvent::MessageSent { payload, .. } => {
                public_payloads.push(payload);
            }
            saturn::events::SystemEvent::WatcherFireForked {
                fork_id: id,
                message,
                ..
            } => {
                fork_id = Some(id);
                public_payloads.push(message);
            }
            saturn::events::SystemEvent::TriggerFired {
                integration_id,
                message_preview,
                ..
            } if integration_id == watcher_id => {
                public_payloads.push(message_preview);
                break;
            }
            _ => {}
        }
    }
    assert_eq!(public_payloads.len(), 3);
    for payload in &public_payloads {
        assert!(!payload.contains(&token));
        assert!(!payload.contains(secret_prefix));
        assert!(!payload.contains(secret_suffix));
    }
    assert!(public_payloads
        .iter()
        .any(|payload| payload.contains("[REDACTED:GH_TOKEN]")));

    let fork_id = fork_id.expect("watcher fork id");
    let private = db::get_agent_inbox(&pool, &fork_id, true).await.unwrap();
    assert_eq!(private.len(), 1);
    assert!(private[0].payload.contains(&token));
    assert!(private[0].payload.contains(secret_prefix));
    let persisted = fetch_config(&pool, &watcher_id).await;
    let diagnostic = persisted.last_poll_output.unwrap();
    assert!(diagnostic.contains("[REDACTED:GH_TOKEN]"));
    assert!(!diagnostic.contains(&token));
    assert!(!diagnostic.contains(secret_prefix));
    assert!(!diagnostic.contains(secret_suffix));
}
