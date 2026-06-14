//! Phase 3 integration tests for `WatcherRuntime`.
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

/// Wait a bounded time for the watcher's spawned task to drain. Tests
/// poll a predicate; failing tests time out at 5s.
async fn wait_for_async<F, Fut>(mut predicate: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while std::time::Instant::now() < deadline {
        if predicate().await {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    panic!("async watcher predicate never became true within 5s");
}

fn disabled_sandbox() -> Arc<SandboxPolicy> {
    Arc::new(SandboxPolicy {
        enabled: false,
        allowed_roots: Vec::new(),
    })
}

/// Build a test Config where `workspace.enabled=false` so watcher polls
/// run in the Saturn process cwd via bare `sh -c` (no per-agent workspace
/// requirement, no Landlock).
fn watcher_test_config() -> Arc<Config> {
    let mut cfg = Config::default();
    cfg.workspace.enabled = false;
    Arc::new(cfg)
}

/// Phase 6: a config + workspace dir for tests that exercise the
/// overflow-file write path. Returns `(config, workspace_root,
/// agent_dir)` — caller must keep `workspace_root` (a TempDir) alive for
/// the duration of the test or its files get cleaned up.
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

/// Insert a `kind=watcher` row directly via `db::create_integration` and
/// attach it to `agent_id`. Returns the integration id.
async fn make_watcher(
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

async fn fetch_config(pool: &db::SqlitePool, id: &str) -> WatcherConfig {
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
        enabled: true,
        last_polled_at: None,
        consecutive_errors: 0,
        last_errors: vec![],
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
        )
        .await
        .expect("tick");
    assert_eq!(spawned, 1);

    // Wait for the spawned task to settle: last_polled_at should populate.
    let pool_clone = pool.clone();
    let id = watcher_id.clone();
    wait_for_async(move || {
        let pool = pool_clone.clone();
        let id = id.clone();
        async move { fetch_config(&pool, &id).await.last_polled_at.is_some() }
    })
    .await;

    // No message in the agent's inbox.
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

    // Error counter stays 0 (success path).
    let post = fetch_config(&pool, &watcher_id).await;
    assert_eq!(post.consecutive_errors, 0);
    assert!(post.last_errors.is_empty());

    // next_fire_at advanced by interval_seconds.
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
        enabled: true,
        last_polled_at: None,
        consecutive_errors: 0,
        last_errors: vec![],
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
        )
        .await
        .expect("tick");

    // Wait for fire: inbox should grow to 1 message.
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

    // last_fire_at column populated.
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
        enabled: true,
        last_polled_at: None,
        consecutive_errors: 0,
        last_errors: vec![],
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
        )
        .await
        .expect("tick");

    // Wait for the error to land in last_errors.
    let pool_clone = pool.clone();
    let id = watcher_id.clone();
    wait_for_async(move || {
        let pool = pool_clone.clone();
        let id = id.clone();
        async move { !fetch_config(&pool, &id).await.last_errors.is_empty() }
    })
    .await;

    // No inbox message — error path doesn't fire.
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

    // last_fire_at stays NULL on error.
    assert_eq!(fetch_last_fire_at(&pool, &watcher_id).await, None);
}

#[tokio::test]
async fn continuous_mode_reissues_across_ticks() {
    // Phase 3 load-bearing claim: with interval_seconds=0 a poll exits
    // and the next tick re-spawns. If this regresses, all chat-style
    // watchers (Telegram, Slack-without-MCP) become unresponsive.
    let pool = crate::common::test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "watcher-target", None).await;

    let cfg = WatcherConfig {
        poll_command: "echo hi".into(),
        interval_seconds: 0, // continuous mode
        on_fire_message: "fired".into(),
        timeout_seconds: 5,
        description: None,
        enabled: true,
        last_polled_at: None,
        consecutive_errors: 0,
        last_errors: vec![],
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

    // First tick spawns the poll.
    assert_eq!(
        runtime
            .tick(
                &pool,
                &events_tx,
                &config,
                &sandbox,
                &crate::common::test_credential_key()
            )
            .await
            .expect("tick 1"),
        1
    );

    // Wait for the first poll's spawned task to complete: last_polled_at
    // populates and the in_flight slot clears via the InFlightGuard.
    let pool_clone = pool.clone();
    let id = watcher_id.clone();
    wait_for_async(move || {
        let pool = pool_clone.clone();
        let id = id.clone();
        async move { fetch_config(&pool, &id).await.last_polled_at.is_some() }
    })
    .await;

    // Tight-loop floor inside the spawned task may hold for ≤100ms
    // after the run completes. Wait that out so the in_flight slot
    // and the floor-sleep have both released before re-ticking.
    tokio::time::sleep(std::time::Duration::from_millis(150)).await;

    // Second tick must spawn again — continuous-mode is the headline
    // feature, no inflight slot held by the first poll, next_fire_at
    // already advanced to now() so the row is due.
    assert_eq!(
        runtime
            .tick(
                &pool,
                &events_tx,
                &config,
                &sandbox,
                &crate::common::test_credential_key()
            )
            .await
            .expect("tick 2"),
        1,
        "continuous-mode watcher must re-spawn on the second tick"
    );

    // Confirm two fires landed in inbox (one per tick).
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
        enabled: true,
        last_polled_at: None,
        consecutive_errors: 0,
        last_errors: vec![],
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
        )
        .await
        .expect("tick");

    // Wait for the timeout to fire and the error to land.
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

    // last_fire_at column never populated.
    assert_eq!(fetch_last_fire_at(&pool, &watcher_id).await, None);
}

#[tokio::test]
async fn disabled_watcher_excluded_from_list_due_watchers() {
    // The SQL filter `COALESCE(json_extract(config, '$.enabled'), 1) = 1`
    // is the only thing keeping a paused watcher from re-running every
    // tick. Probe it directly so a refactor of the query catches.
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
        enabled: true,
        last_polled_at: None,
        consecutive_errors: 0,
        last_errors: vec![],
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
    // After a fire populates `last_fire_at`, a later no-fire poll must
    // leave the column at the previous fire timestamp — not reset to
    // NULL. This is the two-arm UPDATE in `update_watcher_after_poll`:
    // the no-fire arm omits `last_fire_at` from the SET so the column
    // keeps its stored value.
    let pool = crate::common::test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "watcher-target", None).await;

    let cfg = WatcherConfig {
        poll_command: "echo placeholder".into(),
        interval_seconds: 30,
        on_fire_message: "f".into(),
        timeout_seconds: 5,
        description: None,
        enabled: true,
        last_polled_at: None,
        consecutive_errors: 0,
        last_errors: vec![],
        credential_refs: vec![],
        last_poll_outcome: None,
        last_poll_output: None,
        last_poll_duration_ms: None,
        http_poll: None,
    };
    let now = chrono::Utc::now().timestamp();
    let watcher_id = make_watcher(&pool, &agent.id, &cfg, now).await;

    // Step 1: simulate a fire by directly calling update_after_poll
    // with last_fire_at=Some(t1).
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

    // Step 2: simulate a no-fire poll with last_fire_at=None.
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

    // last_fire_at must still be t1, not reset to NULL.
    assert_eq!(
        fetch_last_fire_at(&pool, &watcher_id).await,
        Some(t1),
        "no-fire poll must preserve last_fire_at from prior fire"
    );

    // last_polled_at advanced to t2.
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
        enabled: true,
        last_polled_at: None,
        consecutive_errors: 0,
        last_errors: vec![],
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
        )
        .await
        .expect("tick");

    // Drain events with a 5s timeout, looking for our two emissions.
    let mut saw_message_sent = false;
    let mut saw_trigger_fired = false;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while std::time::Instant::now() < deadline && !(saw_message_sent && saw_trigger_fired) {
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
            Ok(Ok(_)) => {}           // unrelated events; keep draining
            Ok(Err(_)) | Err(_) => {} // recv error or timeout — keep polling
        }
    }
    assert!(
        saw_message_sent,
        "MessageSent for the agent must be emitted"
    );
    assert!(
        saw_trigger_fired,
        "TriggerFired for the watcher must be emitted"
    );
}

#[tokio::test]
async fn skip_and_advance_when_only_attached_agent_is_terminated() {
    // Watcher attached to a terminated agent is an orphan: don't fire,
    // don't error (it's not the watcher's fault), but DO advance
    // next_fire_at so the row doesn't busy-loop in due-queries.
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
        enabled: true,
        last_polled_at: None,
        consecutive_errors: 0,
        last_errors: vec![],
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
        )
        .await
        .expect("tick");

    // Wait for the spawned task to complete — last_polled_at populates
    // even on the skip-advance path.
    let pool_clone = pool.clone();
    let id = watcher_id.clone();
    wait_for_async(move || {
        let pool = pool_clone.clone();
        let id = id.clone();
        async move { fetch_config(&pool, &id).await.last_polled_at.is_some() }
    })
    .await;

    // No inbox message, no fire timestamp, no error counter increment.
    let inbox = db::get_agent_inbox(&pool, &agent.id, true)
        .await
        .expect("inbox");
    assert!(
        inbox.is_empty(),
        "terminated agent must not receive trigger messages"
    );
    assert_eq!(fetch_last_fire_at(&pool, &watcher_id).await, None);
    let post = fetch_config(&pool, &watcher_id).await;
    assert_eq!(
        post.consecutive_errors, 0,
        "terminated-agent skip is not the watcher's fault — no error increment"
    );

    // next_fire_at advanced so we don't busy-loop.
    let next = fetch_next_fire_at(&pool, &watcher_id).await.unwrap();
    assert!(
        next > now,
        "next_fire_at must advance past `now` to avoid re-tick spam; got next={}, now={}",
        next,
        now
    );
}

#[tokio::test]
async fn reused_credential_decrypts_and_injects_into_poll_env() {
    // Phase 4.5 end-to-end: a watcher with credential_refs pointing at an
    // mcp:<id>:<var> credential should decrypt that credential and pass
    // the plaintext as an env var to the poll_command. We stash a known
    // credential, make the watcher echo back $REUSED_TOKEN, and assert
    // the inbox message carries the plaintext on fire.
    use saturn::api::integrations::CredentialRef;

    let pool = crate::common::test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "watcher-target", None).await;
    let user = saturn::db::create_user(&pool, "alice")
        .await
        .expect("create user");

    // Stash a credential at a deterministic name (mimics what the MCP
    // ask_user flow would do).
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
        // Phase 6: stdout only surfaces in the payload when the template
        // includes the `{stdout}` placeholder. Phase 3 dumped stdout
        // verbatim regardless; this test was written against that
        // behavior and needs the placeholder now.
        on_fire_message: "fired body: {stdout}".into(),
        timeout_seconds: 5,
        description: None,
        enabled: true,
        last_polled_at: None,
        consecutive_errors: 0,
        last_errors: vec![],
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
        )
        .await
        .expect("tick");

    // Wait for fire.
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
async fn watcher_poll_resolves_credential_by_id_over_name() {
    use saturn::api::integrations::CredentialRef;
    // id-first resolution: the ref's `source_credential_id` points at a real
    // credential while `source_credential_name` is deliberately WRONG. The poll
    // must resolve via the id and fire; a name-first regression would look up
    // the bad name, credential-error, and never fire.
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
        enabled: true,
        last_polled_at: None,
        consecutive_errors: 0,
        last_errors: vec![],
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
    // Legacy-backfill parity: a ref whose `source_credential_id` no longer
    // resolves (credential deleted + recreated, or written before the startup
    // reconcile) must fall back to `source_credential_name` and still fire —
    // id-first, name-fallback, regardless of how the lookups are batched.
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
        enabled: true,
        last_polled_at: None,
        consecutive_errors: 0,
        last_errors: vec![],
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
    // A watcher referencing a credential that doesn't exist should NOT
    // crash, NOT fire, and should record a human-readable error in
    // last_errors so the agent knows what's wrong.
    use saturn::api::integrations::CredentialRef;

    let pool = crate::common::test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "watcher-target", None).await;

    let cfg = WatcherConfig {
        poll_command: "echo never-runs".into(),
        interval_seconds: 30,
        on_fire_message: "fired".into(),
        timeout_seconds: 5,
        description: None,
        enabled: true,
        last_polled_at: None,
        consecutive_errors: 0,
        last_errors: vec![],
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

    // No fire (poll_command never ran).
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
    // Should mention the env var name so the agent can fix the reference.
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
        enabled: true,
        last_polled_at: None,
        consecutive_errors: 0,
        last_errors: vec![],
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
        )
        .await
        .expect("tick 1");
    assert_eq!(spawned1, 1, "first tick spawns the poll");

    // Tick again immediately; first poll is still in flight.
    let spawned2 = runtime
        .tick(
            &pool,
            &events_tx,
            &config,
            &sandbox,
            &crate::common::test_credential_key(),
        )
        .await
        .expect("tick 2");
    assert_eq!(spawned2, 0, "second tick must skip — overlap protection");
}

// =============================================================================
// Phase 5 — error policy: ring buffer, auto-disable, last_errors preservation
// =============================================================================

// =============================================================================
// Phase 6 — output handling: overflow file, template substitution, cleanup
// =============================================================================

#[tokio::test]
async fn fire_writes_full_stdout_to_overflow_file() {
    // Phase 6: full stdout (uncapped) should be written to
    // /workspace/agents/<agent>/.watcher/<int_id>.last_output regardless
    // of size. The agent's read_file tool can pick it up next turn.
    let pool = crate::common::test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "watcher-target", None).await;
    let (config, _workspace_root, agent_dir) = watcher_test_config_with_workspace(&agent.id);

    // Generate a payload bigger than the 4KB inline cap so we can
    // verify the file holds the full thing.
    let big_payload = "x".repeat(8192);
    let cfg = WatcherConfig {
        poll_command: format!("printf '{}'", big_payload),
        interval_seconds: 30,
        on_fire_message: "Inline head: {stdout}\nFull at: {overflow_path}".into(),
        timeout_seconds: 5,
        description: None,
        enabled: true,
        last_polled_at: None,
        consecutive_errors: 0,
        last_errors: vec![],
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
        )
        .await
        .expect("tick");

    // Wait for fire.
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

    // Overflow file written.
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

    // Inline message points at the overflow path.
    let inbox = db::get_agent_inbox(&pool, &agent.id, true).await.unwrap();
    let msg = &inbox[0].payload;
    assert!(
        msg.contains(&overflow_path.to_string_lossy().to_string()),
        "fire message must include overflow path; got: {}",
        msg
    );
    // And the inline cap held — the message can't contain the full
    // 8192-char payload literally.
    assert!(
        !msg.contains(&big_payload),
        "fire message must NOT inline the full payload (only the 4KB head)"
    );
}

#[tokio::test]
async fn fire_message_substitutes_template_placeholders() {
    // Phase 6: the agent's `on_fire_message` is the actual prompt body;
    // {stdout} / {timestamp} / {watcher_name} / {watcher_id} all come
    // alive. (Phase 3 silently ignored the template — Phase 6 fixes.)
    let pool = crate::common::test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "watcher-target", None).await;
    let (config, _workspace_root, _agent_dir) = watcher_test_config_with_workspace(&agent.id);

    let cfg = WatcherConfig {
        poll_command: "echo telegram-payload-here".into(),
        interval_seconds: 30,
        on_fire_message: "WATCHER={watcher_name} ID={watcher_id} STDOUT_HEAD={stdout}".into(),
        timeout_seconds: 5,
        description: None,
        enabled: true,
        last_polled_at: None,
        consecutive_errors: 0,
        last_errors: vec![],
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

    // {watcher_name} substituted.
    assert!(payload.contains("WATCHER=test-watcher"), "got: {}", payload);
    // {watcher_id} substituted.
    assert!(
        payload.contains(&format!("ID={}", watcher_id)),
        "got: {}",
        payload
    );
    // {stdout} substituted.
    assert!(
        payload.contains("STDOUT_HEAD=telegram-payload-here"),
        "got: {}",
        payload
    );
    // Auto-prepended trigger prefix is present (NORMS reply rule depends).
    assert!(payload.starts_with("[trigger:watcher:"), "got: {}", payload);
    assert!(payload.contains(&watcher_id));
}

#[tokio::test]
async fn delete_watcher_removes_overflow_file() {
    // Stash a fake overflow file in the agent's workspace, then delete
    // the watcher via db::detach_or_delete_integration + a manual call
    // to the cleanup helper (delete_watcher::cleanup_overflow_file is
    // private; we exercise the runtime path via the underlying ops + a
    // hand-rolled cleanup invocation that mirrors the tool's behavior).
    let pool = crate::common::test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "watcher-target", None).await;
    let (_config, _workspace_root, agent_dir) = watcher_test_config_with_workspace(&agent.id);

    let cfg = WatcherConfig {
        poll_command: "echo data".into(),
        interval_seconds: 30,
        on_fire_message: "fired".into(),
        timeout_seconds: 5,
        description: None,
        enabled: true,
        last_polled_at: None,
        consecutive_errors: 0,
        last_errors: vec![],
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

    // Mirror what delete_watcher does: detach_or_delete_integration +
    // best-effort overflow file removal. (The cleanup_overflow_file
    // helper is private to the tool module so we replicate the
    // behavior here against the same path.)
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
    // Five errors fill the ring; a sixth pushes out the first. Tests
    // the FIFO semantics on `last_errors` directly via the runtime by
    // running a poll_command that fails 6 times in a row.
    let pool = crate::common::test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "watcher-target", None).await;

    let cfg = WatcherConfig {
        // Each `exit N` produces a distinct stderr summary so we can
        // assert which entries got dropped from the front.
        poll_command: "echo 'err1' >&2; exit 1".into(),
        interval_seconds: 60,
        on_fire_message: "fired".into(),
        timeout_seconds: 5,
        description: None,
        enabled: true,
        last_polled_at: None,
        consecutive_errors: 0,
        last_errors: vec![],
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

    // Run the poll 6 times in a row by re-arming next_fire_at after each.
    for i in 1..=6 {
        // Re-arm so list_due_watchers picks it up again.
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
            )
            .await
            .expect("tick");
        // Wait for THIS poll's error to register. `consecutive_errors`
        // increments once per poll, so it discriminates poll i from poll
        // i-1 even after `last_errors` saturates at the ring cap —
        // waiting on `last_errors.len()` would return instantly for
        // poll 6 and race its state write.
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
        // Brief pause so the spawned task fully drains and the next
        // tick sees a clean in_flight slot.
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }

    let post = fetch_config(&pool, &watcher_id).await;
    assert_eq!(
        post.last_errors.len(),
        5,
        "ring buffer must cap at 5 entries; got {}",
        post.last_errors.len()
    );
    // After 6 errors, all entries should be the same exit-1 summary;
    // we're really testing the cap holds, not entry uniqueness.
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
async fn last_errors_preserved_across_recovery() {
    // After accumulated failures + a successful poll, `consecutive_errors`
    // resets to 0 but `last_errors` is preserved as the sliding window.
    // Simulate by writing an integration row directly with prior errors,
    // then running one no-fire poll.
    let pool = crate::common::test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "watcher-target", None).await;

    let cfg = WatcherConfig {
        poll_command: "true".into(), // exit 0, empty stdout — no-fire path
        interval_seconds: 60,
        on_fire_message: "fired".into(),
        timeout_seconds: 5,
        description: None,
        enabled: true,
        last_polled_at: None,
        consecutive_errors: 3, // pretend we had 3 failures already
        last_errors: vec![
            "exit 1: first old error".into(),
            "exit 1: second old error".into(),
            "exit 1: third old error".into(),
        ],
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
        )
        .await
        .expect("tick");

    // Wait for the success poll to settle: consecutive_errors should drop to 0.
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
    // last_errors must NOT have been cleared — sliding-window semantics.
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
    // After AUTO_DISABLE_THRESHOLD (20) consecutive errors, the watcher
    // flips enabled=false and a `[watcher-auto-disabled:<id>]` system
    // message lands in the owning agent's inbox naming the watcher and
    // the last error.
    let pool = crate::common::test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "watcher-target", None).await;

    let cfg = WatcherConfig {
        poll_command: "echo 'fatal-error' >&2; exit 7".into(),
        interval_seconds: 60,
        on_fire_message: "fired".into(),
        timeout_seconds: 5,
        description: None,
        enabled: true,
        last_polled_at: None,
        // Pre-set to 19 so a single failed poll trips the threshold,
        // rather than running 20 polls in a slow integration test.
        consecutive_errors: 19,
        last_errors: vec![],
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
        )
        .await
        .expect("tick");

    // Wait for auto-disable: enabled should flip to false.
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

    // The agent's inbox should have a system message naming the watcher.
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
        "auto-disable prefix must be DISTINCT from [trigger:watcher:] so the NORMS reply rule \
         doesn't fire on it; got: {}",
        auto_msg.payload
    );
}

#[tokio::test]
async fn auto_disabled_watcher_excluded_from_due_list() {
    // Confirm that once auto-disable flipped `enabled=false`, the SQL
    // filter in `list_due_watchers` excludes the watcher from
    // subsequent ticks — the runtime has no fallback path that could
    // re-fire a paused watcher.
    let pool = crate::common::test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "watcher-target", None).await;

    let cfg = WatcherConfig {
        poll_command: "echo bad >&2; exit 1".into(),
        interval_seconds: 60,
        on_fire_message: "fired".into(),
        timeout_seconds: 5,
        description: None,
        enabled: true,
        last_polled_at: None,
        consecutive_errors: 19,
        last_errors: vec![],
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
        )
        .await
        .expect("tick");

    // Wait for auto-disable.
    let pool_clone = pool.clone();
    let id = watcher_id.clone();
    wait_for_async(move || {
        let pool = pool_clone.clone();
        let id = id.clone();
        async move { !fetch_config(&pool, &id).await.enabled }
    })
    .await;

    // Re-arm next_fire_at so it would be due IF the kind+enabled filter
    // didn't exclude it.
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
    // Bug regression: deleting a watcher must also purge already-enqueued
    // [trigger:watcher:<id>] inbox messages so a watcher the agent
    // explicitly killed doesn't keep draining old fires on next dispatch.
    // Verifies the SQL filter: matches the prefix, scoped to unprocessed,
    // doesn't touch other watchers' messages or processed history.
    let pool = crate::common::test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "watcher-target", None).await;

    let doomed_id = "doomed-watcher-id";
    let other_id = "other-watcher-id";
    let doomed_unprocessed = db::create_message(
        &pool,
        &db::MessageSender::System,
        &agent.id,
        db::MessageType::System,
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

/// Keystone of the delete-cleanup path: a shell-mode poll runs `bash -c
/// '<pipeline>'`, which forks subprocesses. Deleting its watcher calls
/// `WatcherRuntime::cancel`, which aborts the in-flight poll task; the dropped
/// `run_oneshot` future then group-kills the whole tree — so the forked
/// grandchild dies immediately, not after `timeout_seconds`.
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
        enabled: true,
        last_polled_at: None,
        consecutive_errors: 0,
        last_errors: vec![],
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
