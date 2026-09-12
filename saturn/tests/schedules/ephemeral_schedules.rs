//! Ephemeral schedule fires spawn a one-turn fork instead of waking the
//! target with a Priority message; target history untouched, no interrupt
//! sent. Mirrors `ask_agent`'s setup_fork pattern with `asker = System`.

use saturn::db::{self, AgentStatus, MessageSender, MessageType};
use saturn::events::SystemEvent;
use saturn::scheduler::{self, ScheduleView};
use sqlx::SqlitePool;
use tokio::sync::broadcast;

/// Seed an already-due ephemeral schedule (`ephemeral: true`), forcing
/// `fire_schedule` onto the fork path.
async fn seed_due_ephemeral_schedule(
    pool: &SqlitePool,
    cron: &str,
    message: &str,
    target_id: &str,
    next_fire_at: i64,
) -> String {
    let config = serde_json::json!({
        "kind": "schedule",
        "oneshot": false,
        "cron": cron,
        "message": message,
        "enabled": true,
        "ephemeral": true,
    })
    .to_string();
    let int = db::create_integration(
        pool,
        "schedule",
        "schedule",
        "test_ephemeral_schedule",
        &config,
        true,
        "self_only",
        "agent",
        target_id,
    )
    .await
    .unwrap();
    db::set_integration_next_fire_at(pool, &int.id, next_fire_at)
        .await
        .unwrap();
    db::create_agent_integration(pool, target_id, &int.id)
        .await
        .unwrap();
    int.id
}

#[tokio::test]
async fn ephemeral_schedule_fire_spawns_fork() {
    let pool = crate::common::test_pool().await;
    let (events_tx, _events_rx) = broadcast::channel::<saturn::events::SystemEvent>(64);
    let target = crate::common::create_test_agent(&pool, "target_a", None).await;

    let past = chrono::Utc::now().timestamp() - 60;
    seed_due_ephemeral_schedule(&pool, "0 * * * * *", "daily report", &target.id, past).await;

    let history_before =
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM agent_history WHERE agent_id = ?")
            .bind(&target.id)
            .fetch_one(&pool)
            .await
            .unwrap();

    let fired = scheduler::tick(
        &pool,
        &events_tx,
        &crate::common::empty_interrupt_map(),
        &saturn::config::WorkspaceConfig::default(),
    )
    .await
    .unwrap();
    assert_eq!(fired, 1);

    let history_after =
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM agent_history WHERE agent_id = ?")
            .bind(&target.id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        history_after, history_before,
        "ephemeral fire must not append to target's history (got {history_after}, was {history_before})"
    );

    let fork_id: String = sqlx::query_scalar("SELECT id FROM agents WHERE ephemeral_parent_id = ?")
        .bind(&target.id)
        .fetch_one(&pool)
        .await
        .expect("a fork agent must exist with ephemeral_parent_id pointing at target");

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
    assert!(
        row.1.is_none(),
        "system-asker callback must have NULL sender_id"
    );

    let inbox = db::get_agent_inbox(&pool, &fork_id, true).await.unwrap();
    let trigger = inbox
        .iter()
        .find(|m| m.payload.contains("daily report"))
        .expect("fork's inbox must carry the trigger message");
    assert_eq!(trigger.msg_type, MessageType::CallbackRequest);
    assert!(matches!(trigger.sender, MessageSender::System));
}

#[tokio::test]
async fn ephemeral_schedule_does_not_signal_interrupt() {
    let pool = crate::common::test_pool().await;
    let (events_tx, _events_rx) = broadcast::channel::<saturn::events::SystemEvent>(64);
    let target = crate::common::create_test_agent(&pool, "busy_target", None).await;

    let past = chrono::Utc::now().timestamp() - 60;
    seed_due_ephemeral_schedule(
        &pool,
        "0 * * * * *",
        "should not interrupt",
        &target.id,
        past,
    )
    .await;

    let interrupt_map = crate::common::empty_interrupt_map();
    let (tx, mut rx) =
        tokio::sync::watch::channel::<Option<saturn::interrupt::InterruptCause>>(None);
    interrupt_map
        .lock()
        .unwrap()
        .insert(target.id.clone(), tx.into());

    let fired = scheduler::tick(
        &pool,
        &events_tx,
        &interrupt_map,
        &saturn::config::WorkspaceConfig::default(),
    )
    .await
    .unwrap();
    assert_eq!(fired, 1);

    assert!(
        !rx.has_changed().unwrap(),
        "ephemeral schedule fire must NOT signal the target's interrupt channel"
    );
    assert!(rx.borrow_and_update().is_none());
}

#[tokio::test]
async fn ephemeral_schedule_emits_schedule_fire_forked_for_visualizer_agglomeration() {
    // Groups fork-answer SSE under the target's panel; without it, correlating
    // (schedule, target, fork, callback, message) needs 3 separate events.
    let pool = crate::common::test_pool().await;
    let (events_tx, mut events_rx) = broadcast::channel::<SystemEvent>(64);
    let target = crate::common::create_test_agent(&pool, "target_b", None).await;

    let past = chrono::Utc::now().timestamp() - 60;
    let schedule_id =
        seed_due_ephemeral_schedule(&pool, "0 * * * * *", "weekly report", &target.id, past).await;

    let fired = scheduler::tick(
        &pool,
        &events_tx,
        &crate::common::empty_interrupt_map(),
        &saturn::config::WorkspaceConfig::default(),
    )
    .await
    .unwrap();
    assert_eq!(fired, 1);

    let mut got = None;
    while let Ok(ev) = events_rx.try_recv() {
        if let SystemEvent::ScheduleFireForked {
            schedule_id: sid,
            target_id,
            fork_id,
            callback_id,
            message,
        } = ev
        {
            got = Some((sid, target_id, fork_id, callback_id, message));
            break;
        }
    }
    let (sid, target_id, fork_id, callback_id, message) =
        got.expect("ephemeral fire must emit ScheduleFireForked");
    assert_eq!(sid, schedule_id);
    assert_eq!(target_id, target.id);
    assert!(!fork_id.is_empty());
    assert!(!callback_id.is_empty());
    assert_eq!(message, "weekly report");
}

#[tokio::test]
async fn ephemeral_schedule_multi_target_fan_out() {
    let pool = crate::common::test_pool().await;
    let (events_tx, _events_rx) = broadcast::channel::<saturn::events::SystemEvent>(64);

    let a = crate::common::create_test_agent(&pool, "alpha", None).await;
    let b = crate::common::create_test_agent(&pool, "bravo", None).await;
    let c = crate::common::create_test_agent(&pool, "charlie", None).await;

    let past = chrono::Utc::now().timestamp() - 60;
    // Seed against `a`, then attach b/c so all three target one schedule.
    let int_id = seed_due_ephemeral_schedule(&pool, "0 * * * * *", "fan out", &a.id, past).await;
    db::create_agent_integration(&pool, &b.id, &int_id)
        .await
        .unwrap();
    db::create_agent_integration(&pool, &c.id, &int_id)
        .await
        .unwrap();

    let fired = scheduler::tick(
        &pool,
        &events_tx,
        &crate::common::empty_interrupt_map(),
        &saturn::config::WorkspaceConfig::default(),
    )
    .await
    .unwrap();
    assert_eq!(fired, 1);

    let parents: Vec<String> = sqlx::query_scalar(
        "SELECT ephemeral_parent_id FROM agents WHERE ephemeral_parent_id IS NOT NULL",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(parents.len(), 3, "one fork per target");
    assert!(parents.contains(&a.id));
    assert!(parents.contains(&b.id));
    assert!(parents.contains(&c.id));
}

#[tokio::test]
async fn fork_inherits_target_integrations_for_outbound_work() {
    // Forks own zero agent_integrations rows; runtime resolves tools via
    // ephemeral_parent_id instead, else forks get a silently empty tool surface.
    let pool = crate::common::test_pool().await;
    let parent = crate::common::create_test_agent(&pool, "parent_with_tools", None).await;

    // Shape mirrors create_http_integration / install_common_integration output.
    let config = serde_json::json!({
        "url": "https://example.test/send",
        "method": "POST",
        "headers": {},
        "body_schema": {"type": "object"},
        "auth_kind": "url_inline",
        "credential_lookup_name": "fake-cred",
        "credential_status": "set",
        "tool_name": "telegram_send_message",
        "tool_description": "send a telegram message",
    })
    .to_string();
    let integration = db::create_integration(
        &pool,
        "http",
        "http",
        "telegram",
        &config,
        true,
        "self_only",
        "agent",
        &parent.id,
    )
    .await
    .unwrap();
    db::create_agent_integration(&pool, &parent.id, &integration.id)
        .await
        .unwrap();

    // Same fork-creation primitive ask_agent and the schedule path use.
    let fork = db::create_ephemeral_agent(
        &pool,
        &parent.title,
        parent.role.as_deref(),
        parent.parent_id.as_deref(),
        parent.system_prompt.as_deref(),
        parent.model.as_deref(),
        None,
        parent.workstream.as_deref(),
        &parent.id,
        Some(0),
    )
    .await
    .unwrap();

    let own = db::get_integrations_for_agent(&pool, &fork.id)
        .await
        .unwrap();
    assert!(
        own.is_empty(),
        "ephemeral forks should not have `agent_integrations` rows of their own"
    );

    // executor resolves integrations via ephemeral_parent_id when set —
    // mirrors build_tool_artifacts's lookup.
    let parent_id = fork.ephemeral_parent_id.as_deref().unwrap_or(&fork.id);
    let inherited = db::get_integrations_for_agent(&pool, parent_id)
        .await
        .unwrap();
    assert_eq!(
        inherited.len(),
        1,
        "fork must inherit the parent's HTTP integration via ephemeral_parent_id lookup"
    );
    assert_eq!(inherited[0].id, integration.id);
    assert_eq!(inherited[0].kind, "http");
}

#[test]
fn build_tool_artifacts_resolves_integrations_via_ephemeral_parent_id() {
    // Source-grep lock catches a dropped ephemeral_parent_id branch pre-test-run.
    let src = include_str!("../../src/executor/streaming.rs");
    let fn_start = src
        .find("async fn build_tool_artifacts(")
        .expect("build_tool_artifacts must exist");
    let window_end = (fn_start + 4096).min(src.len());
    let window = &src[fn_start..window_end];
    assert!(
        window.contains("ephemeral_parent_id"),
        "build_tool_artifacts must consult ephemeral_parent_id when resolving \
         integrations — otherwise forks have empty tool surfaces and the \
         schedule killer use case (daily report via attached bot APIs) breaks. \
         Window inspected: {}",
        window
    );
    assert!(
        window.contains("get_integrations_for_agent"),
        "build_tool_artifacts must still call get_integrations_for_agent — \
         the fork inherits via lookup, not by copying agent_integrations rows."
    );
}

#[tokio::test]
async fn ephemeral_schedule_skips_terminated_targets() {
    let pool = crate::common::test_pool().await;
    let (events_tx, _events_rx) = broadcast::channel::<saturn::events::SystemEvent>(64);
    let alive = crate::common::create_test_agent(&pool, "alive", None).await;
    let dead = crate::common::create_test_agent(&pool, "dead", None).await;
    db::transition_agent_status(&pool, &dead.id, AgentStatus::Idle, AgentStatus::Terminated)
        .await
        .unwrap();

    let past = chrono::Utc::now().timestamp() - 60;
    let int_id = seed_due_ephemeral_schedule(&pool, "0 * * * * *", "go", &alive.id, past).await;
    db::create_agent_integration(&pool, &dead.id, &int_id)
        .await
        .unwrap();

    let fired = scheduler::tick(
        &pool,
        &events_tx,
        &crate::common::empty_interrupt_map(),
        &saturn::config::WorkspaceConfig::default(),
    )
    .await
    .unwrap();
    assert_eq!(fired, 1);

    let parents: Vec<String> = sqlx::query_scalar(
        "SELECT ephemeral_parent_id FROM agents WHERE ephemeral_parent_id IS NOT NULL",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(parents.len(), 1, "only the live target should get a fork");
    assert_eq!(parents[0], alive.id);
}

#[tokio::test]
async fn schedule_view_from_config_defaults_ephemeral_true() {
    // Absent `ephemeral` defaults true — opt-out is the deliberate choice.
    let cfg = serde_json::json!({
        "kind": "schedule",
        "cron": "0 * * * * *",
        "message": "no flag here",
        "enabled": true,
    });
    let view = ScheduleView::from_config(&cfg).unwrap();
    assert!(view.ephemeral, "absent flag must default to true");
}

#[tokio::test]
async fn schedule_view_from_config_round_trips_ephemeral_false() {
    let cfg = serde_json::json!({
        "kind": "schedule",
        "cron": "0 * * * * *",
        "message": "explicit false",
        "enabled": true,
        "ephemeral": false,
    });
    let view = ScheduleView::from_config(&cfg).unwrap();
    assert!(!view.ephemeral, "explicit false must round-trip");
}

#[test]
fn create_schedule_description_explains_ephemeral_default() {
    let defs = saturn::tools::get_tool_definitions();
    let t = defs
        .iter()
        .find(|t| t.name.as_str() == "create_schedule")
        .expect("create_schedule must be registered");
    let desc = t.description.as_deref().unwrap_or("");
    assert!(
        desc.contains("`ephemeral: true`") || desc.contains("ephemeral: true"),
        "description must name the ephemeral:true default: {desc}"
    );
    assert!(
        desc.contains("ephemeral: false") || desc.contains("`ephemeral: false`"),
        "description must mention the false opt-out: {desc}"
    );
    assert!(
        desc.contains("permanent history") || desc.contains("history is untouched"),
        "description must explain that target's history is untouched: {desc}"
    );
}
