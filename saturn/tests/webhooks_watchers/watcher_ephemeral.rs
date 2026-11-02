//! Ephemeral watcher fires (the default): a fire spawns a one-turn fork via
//! spawn callback instead of writing to the target's inbox — mirrors
//! ephemeral schedules. `persistent: true` opts back into inbox delivery.

use saturn::api::integrations::WatcherConfig;
use saturn::config::Config;
use saturn::db::{self, MessageSender, MessageType};
use saturn::events::SystemEvent;
use saturn::tools::sandbox::SandboxPolicy;
use saturn::watcher::WatcherRuntime;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::broadcast;

fn disabled_sandbox() -> Arc<SandboxPolicy> {
    Arc::new(SandboxPolicy {
        enabled: false,
        allowed_roots: Vec::new(),
    })
}

fn watcher_test_config() -> Arc<Config> {
    let mut cfg = Config::default();
    cfg.workspace.enabled = false;
    Arc::new(cfg)
}

fn fire_cfg(persistent: bool) -> WatcherConfig {
    WatcherConfig {
        poll_command: "echo new-event-arrived".into(),
        interval_seconds: 30,
        on_fire_message: "handle: {stdout}".into(),
        timeout_seconds: 5,
        description: None,
        persistent,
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

async fn seed_due_watcher(pool: &db::SqlitePool, agent_id: &str, cfg: &WatcherConfig) -> String {
    let config_str = serde_json::to_string(cfg).expect("serialize WatcherConfig");
    let integration = db::create_integration(
        pool,
        "watcher",
        "watcher",
        "ephemeral-test-watcher",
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
    sqlx::query("UPDATE integrations SET next_fire_at = ? WHERE id = ?")
        .bind(chrono::Utc::now().timestamp())
        .bind(&integration.id)
        .execute(pool)
        .await
        .expect("set next_fire_at");
    integration.id
}

async fn tick_once(
    pool: &db::SqlitePool,
    events_tx: &broadcast::Sender<SystemEvent>,
    interrupt_map: &saturn::InterruptMap,
) {
    let runtime = WatcherRuntime::new();
    runtime
        .tick(
            pool,
            events_tx,
            &watcher_test_config(),
            &disabled_sandbox(),
            &crate::common::test_credential_key(),
            interrupt_map,
        )
        .await
        .expect("tick");
}

/// Polls until `predicate` returns Some (the poll task runs detached).
async fn wait_for<T, F, Fut>(mut predicate: F) -> T
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Option<T>>,
{
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(v) = predicate().await {
            return v;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "condition not reached within 10s"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

async fn wait_for_fork(pool: &db::SqlitePool, target_id: &str) -> String {
    let pool = pool.clone();
    let target_id = target_id.to_string();
    wait_for(move || {
        let pool = pool.clone();
        let target_id = target_id.clone();
        async move {
            sqlx::query_scalar::<_, String>("SELECT id FROM agents WHERE ephemeral_parent_id = ?")
                .bind(&target_id)
                .fetch_optional(&pool)
                .await
                .expect("fork query")
        }
    })
    .await
}

#[tokio::test]
async fn default_fire_spawns_fork_and_leaves_target_untouched() {
    let pool = crate::common::test_pool().await;
    let target = crate::common::create_test_agent(&pool, "ephemeral-target", None).await;
    let watcher_id = seed_due_watcher(&pool, &target.id, &fire_cfg(false)).await;

    let history_before =
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM agent_history WHERE agent_id = ?")
            .bind(&target.id)
            .fetch_one(&pool)
            .await
            .unwrap();

    let (events_tx, _rx) = broadcast::channel(256);
    tick_once(&pool, &events_tx, &crate::common::empty_interrupt_map()).await;
    let fork_id = wait_for_fork(&pool, &target.id).await;

    // Fork setup writes the trigger message last — wait on it so the spawn
    // callback and guidance marker are already in place when asserted below.
    let pool_clone = pool.clone();
    let fork_id_clone = fork_id.clone();
    let inbox = wait_for(move || {
        let pool = pool_clone.clone();
        let fork_id = fork_id_clone.clone();
        async move {
            let inbox = db::get_agent_inbox(&pool, &fork_id, true).await.unwrap();
            if inbox.is_empty() {
                None
            } else {
                Some(inbox)
            }
        }
    })
    .await;

    // Spawn callback pinned to the fork with a system asker, like schedules.
    let row: (String, Option<String>) = sqlx::query_as(
        "SELECT c.sender_kind, c.sender_id
         FROM callbacks c
         JOIN agents a ON a.spawn_callback_id = c.id
         WHERE a.id = ?",
    )
    .bind(&fork_id)
    .fetch_one(&pool)
    .await
    .expect("fork must have a pinned spawn callback");
    assert_eq!(row.0, "system");
    assert!(row.1.is_none());

    // Trigger delivered to the fork as a CallbackRequest with the rendered body.
    assert_eq!(inbox.len(), 1);
    assert_eq!(inbox[0].msg_type, MessageType::CallbackRequest);
    assert!(matches!(inbox[0].sender, MessageSender::System));
    assert!(
        inbox[0].payload.contains("[trigger:watcher:"),
        "fork payload must carry trigger framing; got: {}",
        inbox[0].payload
    );
    assert!(
        inbox[0].payload.contains("handle: new-event-arrived"),
        "fork payload must carry the rendered on_fire_message; got: {}",
        inbox[0].payload
    );

    // Target untouched: empty inbox, no new history rows.
    let target_inbox = db::get_agent_inbox(&pool, &target.id, true).await.unwrap();
    assert!(
        target_inbox.is_empty(),
        "ephemeral fire must not enqueue into the target's inbox"
    );
    let history_after =
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM agent_history WHERE agent_id = ?")
            .bind(&target.id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(history_after, history_before);

    // Guidance marker lands in the fork's history, not the target's.
    let fork_history: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM agent_history WHERE agent_id = ? AND from_label = 'system'",
    )
    .bind(&fork_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(fork_history >= 1, "fork must carry the guidance marker row");

    let _ = watcher_id;
}

#[tokio::test]
async fn ephemeral_fire_does_not_signal_target_interrupt() {
    let pool = crate::common::test_pool().await;
    let target = crate::common::create_test_agent(&pool, "busy-target", None).await;
    seed_due_watcher(&pool, &target.id, &fire_cfg(false)).await;

    let interrupt_map = crate::common::empty_interrupt_map();
    let (tx, mut rx) =
        tokio::sync::watch::channel::<Option<saturn::interrupt::InterruptCause>>(None);
    interrupt_map
        .lock()
        .unwrap()
        .insert(target.id.clone(), tx.into());

    let (events_tx, _rx) = broadcast::channel(256);
    tick_once(&pool, &events_tx, &interrupt_map).await;
    wait_for_fork(&pool, &target.id).await;

    assert!(
        !rx.has_changed().unwrap(),
        "ephemeral watcher fire must NOT signal the target's interrupt channel"
    );
    assert!(rx.borrow_and_update().is_none());
}

#[tokio::test]
async fn ephemeral_fire_emits_watcher_fire_forked_and_fork_trigger_fired() {
    let pool = crate::common::test_pool().await;
    let target = crate::common::create_test_agent(&pool, "sse-target", None).await;
    let watcher_id = seed_due_watcher(&pool, &target.id, &fire_cfg(false)).await;

    let (events_tx, mut events_rx) = broadcast::channel(256);
    tick_once(&pool, &events_tx, &crate::common::empty_interrupt_map()).await;
    let fork_id = wait_for_fork(&pool, &target.id).await;

    let mut forked = None;
    let mut trigger_fired_agent: Option<String> = None;
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while std::time::Instant::now() < deadline
        && (forked.is_none() || trigger_fired_agent.is_none())
    {
        match tokio::time::timeout(Duration::from_millis(100), events_rx.recv()).await {
            Ok(Ok(SystemEvent::WatcherFireForked {
                watcher_id: wid,
                target_id,
                fork_id: fid,
                callback_id,
                message,
            })) => forked = Some((wid, target_id, fid, callback_id, message)),
            Ok(Ok(SystemEvent::TriggerFired { agent_id, kind, .. })) => {
                assert_eq!(kind, "watcher");
                trigger_fired_agent = Some(agent_id);
            }
            _ => {}
        }
    }

    let (wid, target_id, fid, callback_id, message) =
        forked.expect("ephemeral watcher fire must emit WatcherFireForked");
    assert_eq!(wid, watcher_id);
    assert_eq!(target_id, target.id);
    assert_eq!(fid, fork_id);
    assert!(!callback_id.is_empty());
    assert!(
        message.contains("handle: new-event-arrived"),
        "forked event carries the rendered (unprefixed) body; got: {message}"
    );

    assert_eq!(
        trigger_fired_agent.expect("TriggerFired must still be emitted"),
        fork_id,
        "ephemeral fire's TriggerFired names the fork, mirroring schedules"
    );
}

#[tokio::test]
async fn persistent_fire_enqueues_inbox_message_and_spawns_no_fork() {
    let pool = crate::common::test_pool().await;
    let target = crate::common::create_test_agent(&pool, "persistent-target", None).await;
    seed_due_watcher(&pool, &target.id, &fire_cfg(true)).await;

    let (events_tx, _rx) = broadcast::channel(256);
    tick_once(&pool, &events_tx, &crate::common::empty_interrupt_map()).await;

    let pool_clone = pool.clone();
    let target_id = target.id.clone();
    let inbox = wait_for(move || {
        let pool = pool_clone.clone();
        let target_id = target_id.clone();
        async move {
            let inbox = db::get_agent_inbox(&pool, &target_id, true).await.unwrap();
            if inbox.is_empty() {
                None
            } else {
                Some(inbox)
            }
        }
    })
    .await;
    assert_eq!(inbox[0].msg_type, MessageType::System);
    assert!(inbox[0].payload.contains("handle: new-event-arrived"));

    let forks: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM agents WHERE ephemeral_parent_id IS NOT NULL")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(forks, 0, "persistent fire must not spawn a fork");
}

#[test]
fn create_watcher_schema_and_description_name_ephemeral_default() {
    let defs = saturn::tools::get_tool_definitions();
    let t = defs
        .iter()
        .find(|t| t.name.as_str() == "create_watcher")
        .expect("create_watcher must be registered");
    let desc = t.description.as_deref().unwrap_or("");
    assert!(
        desc.contains("ephemeral"),
        "description must explain the ephemeral default: {desc}"
    );
    assert!(
        desc.contains("persistent: true") || desc.contains("`persistent: true`"),
        "description must name the persistent opt-in: {desc}"
    );
    let schema = t.schema.as_ref().expect("schema");
    assert!(
        schema["properties"]["persistent"].is_object(),
        "create_watcher schema must expose the persistent flag"
    );
}

#[test]
fn update_watcher_schema_exposes_persistent() {
    let defs = saturn::tools::get_tool_definitions();
    let t = defs
        .iter()
        .find(|t| t.name.as_str() == "update_watcher")
        .expect("update_watcher must be registered");
    let schema = t.schema.as_ref().expect("schema");
    assert!(
        schema["properties"]["persistent"].is_object(),
        "update_watcher schema must expose the persistent flag"
    );
}

#[tokio::test]
async fn ephemeral_fire_skipped_when_target_terminated_mid_poll() {
    // Long polls widen the fire window; the fire-time recheck must not spawn
    // a live fork turn for a target terminated while the poll ran.
    let pool = crate::common::test_pool().await;
    let target = crate::common::create_test_agent(&pool, "doomed-target", None).await;
    // Marker proves the poll passed its target lookup before we terminate —
    // otherwise the pre-existing no-target skip absorbs the race untested.
    let dir = tempfile::tempdir().expect("tempdir");
    let marker = dir.path().join("started");
    let mut cfg = fire_cfg(false);
    cfg.poll_command = format!("touch {}; sleep 1; echo late-event", marker.display());
    let watcher_id = seed_due_watcher(&pool, &target.id, &cfg).await;

    let (events_tx, _rx) = broadcast::channel(256);
    tick_once(&pool, &events_tx, &crate::common::empty_interrupt_map()).await;
    let marker_clone = marker.clone();
    wait_for(move || {
        let marker = marker_clone.clone();
        async move { marker.exists().then_some(()) }
    })
    .await;
    // Terminate while the poll sleeps.
    db::transition_agent_status(
        &pool,
        &target.id,
        db::AgentStatus::Idle,
        db::AgentStatus::Terminated,
    )
    .await
    .expect("terminate target");

    // Skip path still records the fire — wait on last_fire_at, then assert.
    let pool_clone = pool.clone();
    let watcher_id_clone = watcher_id.clone();
    wait_for(move || {
        let pool = pool_clone.clone();
        let watcher_id = watcher_id_clone.clone();
        async move {
            sqlx::query_scalar::<_, Option<i64>>(
                "SELECT last_fire_at FROM integrations WHERE id = ?",
            )
            .bind(&watcher_id)
            .fetch_one(&pool)
            .await
            .expect("query")
        }
    })
    .await;

    let forks: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM agents WHERE ephemeral_parent_id IS NOT NULL")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(forks, 0, "terminated target must not get a fork");

    let next: Option<i64> =
        sqlx::query_scalar("SELECT next_fire_at FROM integrations WHERE id = ?")
            .bind(&watcher_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(next.is_some(), "skip path must still advance next_fire_at");
}

#[test]
fn watcher_fire_forked_wire_shape_is_pinned() {
    let ev = SystemEvent::WatcherFireForked {
        watcher_id: "w".into(),
        target_id: "t".into(),
        fork_id: "f".into(),
        callback_id: "c".into(),
        message: "m".into(),
    };
    assert_eq!(ev.event_name(), "watcher.fire_forked");
    let v = serde_json::to_value(&ev).expect("serialize");
    assert_eq!(v["type"], "watcher_fire_forked");
    assert_eq!(v["watcher_id"], "w");
    assert_eq!(v["target_id"], "t");
    assert_eq!(v["fork_id"], "f");
    assert_eq!(v["callback_id"], "c");
    assert_eq!(v["message"], "m");
}

/// Positive + negative controls exercise the real poll, inbox, interrupt bus,
/// SSE urgency and dequeue paths, not only serialized option names.
#[tokio::test]
async fn persistent_priority_fire_interrupts_and_overtakes_normal_but_normal_does_not() {
    for priority in [false, true] {
        let pool = crate::common::test_pool().await;
        let target = crate::common::create_test_agent(&pool, "busy-receiver", None).await;
        let mut cfg = fire_cfg(true);
        cfg.priority = priority;
        let watcher_id = seed_due_watcher(&pool, &target.id, &cfg).await;
        let ordinary = db::create_message(
            &pool,
            &MessageSender::System,
            &target.id,
            MessageType::System,
            db::Urgency::Normal,
            None,
            "older ordinary message",
            None,
            None,
        )
        .await
        .unwrap();
        sqlx::query("UPDATE messages SET created_at = created_at - 60 WHERE id = ?")
            .bind(&ordinary.id)
            .execute(&pool)
            .await
            .unwrap();
        let interrupts = crate::common::empty_interrupt_map();
        let (tx, mut rx) = tokio::sync::watch::channel(None);
        interrupts
            .lock()
            .unwrap()
            .insert(target.id.clone(), tx.into());
        let (events, mut events_rx) = broadcast::channel(256);
        tick_once(&pool, &events, &interrupts).await;
        let id = watcher_id.clone();
        let p = pool.clone();
        let a = target.id.clone();
        let message = wait_for(move || {
            let p = p.clone();
            let a = a.clone();
            let id = id.clone();
            async move {
                db::get_agent_inbox(&p, &a, true)
                    .await
                    .unwrap()
                    .into_iter()
                    .find(|msg| msg.payload.starts_with(&format!("[trigger:watcher:{id}]")))
            }
        })
        .await;
        assert_eq!(message.msg_type, MessageType::System);
        assert_eq!(message.urgency.is_priority(), priority);
        assert_eq!(rx.has_changed().unwrap(), priority);
        assert_eq!(
            *rx.borrow_and_update(),
            priority.then_some(saturn::interrupt::InterruptCause::PriorityMessage)
        );
        let next = db::get_next_message(&pool, &target.id, Some("unrelated-workstream"))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            next.id,
            if priority { &message.id } else { &ordinary.id }.to_string()
        );
        let mut sent = None;
        while let Ok(event) = events_rx.try_recv() {
            if let SystemEvent::MessageSent { id, urgency, .. } = event {
                if id == message.id {
                    sent = Some(urgency);
                }
            }
        }
        assert_eq!(
            sent.as_deref(),
            Some(if priority { "priority" } else { "normal" })
        );
        // Completion releases the in-flight slot and advances the timer; a
        // second tick must not duplicate the consumed fire.
        let p = pool.clone();
        let id = watcher_id.clone();
        wait_for(move || {
            let p = p.clone();
            let id = id.clone();
            async move {
                db::get_integration(&p, &id)
                    .await
                    .unwrap()
                    .and_then(|i| i.last_fire_at)
            }
        })
        .await;
        tick_once(&pool, &events, &interrupts).await;
        assert_eq!(
            db::get_agent_inbox(&pool, &target.id, true)
                .await
                .unwrap()
                .len(),
            2
        );
        let forks: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM agents WHERE ephemeral_parent_id IS NOT NULL")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(forks, 0);
    }
}

#[tokio::test]
async fn delivery_updates_during_held_poll_apply_to_its_next_fire() {
    // Both priority directions and both persistent/fork directions must use
    // the successful update, not the options captured when polling began.
    for (persistent, priority, next_persistent, next_priority) in [
        (true, false, true, true),
        (true, true, true, false),
        (false, false, true, true),
        (true, true, false, false),
    ] {
        let pool = crate::common::test_pool().await;
        let target = crate::common::create_test_agent(&pool, "held-poll-receiver", None).await;
        let dir = tempfile::tempdir().unwrap();
        let started = dir.path().join("started");
        let release = dir.path().join("release");
        let mut cfg = fire_cfg(persistent);
        cfg.priority = priority;
        cfg.poll_command = format!(
            "touch '{}'; while [ ! -f '{}' ]; do sleep 0.01; done; printf held-event",
            started.display(),
            release.display()
        );
        let id = seed_due_watcher(&pool, &target.id, &cfg).await;
        let interrupts = crate::common::empty_interrupt_map();
        let (tx, mut rx) = tokio::sync::watch::channel(None);
        interrupts
            .lock()
            .unwrap()
            .insert(target.id.clone(), tx.into());
        let (events, _events_rx) = broadcast::channel(256);
        tick_once(&pool, &events, &interrupts).await;
        wait_for(|| async { started.exists().then_some(()) }).await;
        match crate::watcher_priority::call(&pool, &target.id, "update_watcher",
            serde_json::json!({"integration_id":id,"persistent":next_persistent,"priority":next_priority})).await {
            saturn::tools::ToolResult::Success(_) => (),
            saturn::tools::ToolResult::Error(error) => panic!("delivery edit failed: {error}"),
            _ => panic!("unexpected binary update"),
        }
        std::fs::write(&release, "go").unwrap();
        let p = pool.clone();
        let wid = id.clone();
        wait_for(move || {
            let p = p.clone();
            let wid = wid.clone();
            async move {
                db::get_integration(&p, &wid)
                    .await
                    .unwrap()
                    .and_then(|i| i.last_fire_at)
            }
        })
        .await;
        let inbox = db::get_agent_inbox(&pool, &target.id, true).await.unwrap();
        let forks: Vec<String> =
            sqlx::query_scalar("SELECT id FROM agents WHERE ephemeral_parent_id = ?")
                .bind(&target.id)
                .fetch_all(&pool)
                .await
                .unwrap();
        if next_persistent {
            assert_eq!(inbox.len(), 1);
            assert!(forks.is_empty());
            assert_eq!(inbox[0].urgency.is_priority(), next_priority);
            assert!(inbox[0].payload.contains("held-event"));
        } else {
            assert!(inbox.is_empty());
            assert_eq!(forks.len(), 1);
            let fork_inbox = db::get_agent_inbox(&pool, &forks[0], true).await.unwrap();
            assert!(fork_inbox
                .iter()
                .any(|message| message.payload.contains("held-event")));
        }
        assert_eq!(rx.has_changed().unwrap(), next_priority);
        assert_eq!(
            *rx.borrow_and_update(),
            next_priority.then_some(saturn::interrupt::InterruptCause::PriorityMessage)
        );
    }
}
