//! Behavioral tests for the ephemeral-schedule fire path.
//!
//! Ephemeral schedule fires spawn a one-turn fork of each target instead of
//! waking the target with a Priority message. The target's permanent history
//! is untouched and no interrupt signal is sent. Mirrors `ask_agent`'s
//! setup_fork pattern with `asker = MessageSender::System`.

use saturn::db::{self, AgentStatus, MessageSender, MessageType};
use saturn::events::SystemEvent;
use saturn::scheduler::{self, ScheduleView};
use sqlx::SqlitePool;
use tokio::sync::broadcast;

/// Seed an ephemeral schedule that's already due. Mirrors
/// `tools_create_schedule::seed_due_schedule` but with `ephemeral: true`
/// in the config so `fire_schedule` takes the fork path.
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

    // (a) target's history is unchanged.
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

    // (b) a new fork exists with ephemeral_parent_id = target.id.
    let fork_id: String = sqlx::query_scalar("SELECT id FROM agents WHERE ephemeral_parent_id = ?")
        .bind(&target.id)
        .fetch_one(&pool)
        .await
        .expect("a fork agent must exist with ephemeral_parent_id pointing at target");

    // (c) fork has a spawn callback with asker = System.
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

    // (d) fork's inbox contains the trigger as CallbackRequest.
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
    interrupt_map.lock().unwrap().insert(target.id.clone(), tx);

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
    // The visualizer's "asked" tab agglomerates fork-answer SSE events
    // (agent.ask_agent + user.ask_agent + schedule.fire_forked) under the
    // target's panel. Without this discovery event, the visualizer would
    // have to correlate AgentSpawned + CallbackCreated + MessageSent to
    // recover the (schedule, target, fork, callback, message) tuple.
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

    // Drain events looking for ScheduleFireForked. Must carry the right
    // (schedule_id, target_id, message) tuple and a non-empty fork_id /
    // callback_id.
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
    // Seed against `a` then attach b and c so all three are targets of one schedule.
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
    // The schedule-fork "killer use case": daily report fires on an
    // ephemeral fork that needs to call the target's attached telegram
    // (or other HTTP / MCP) integration to deliver the report.
    //
    // The fork itself has zero rows in `agent_integrations`
    // (`create_ephemeral_agent` deliberately doesn't copy them). The
    // runtime lookup must instead resolve via `ephemeral_parent_id` —
    // otherwise the fork has an empty tool surface and the schedule's
    // intent silently breaks.
    //
    // Also locks the symmetric ask_agent case: a fork answering an
    // ask_agent question can use the target's HTTP / MCP tools.
    let pool = crate::common::test_pool().await;
    let parent = crate::common::create_test_agent(&pool, "parent_with_tools", None).await;

    // Seed an HTTP integration attached to the parent. Shape mirrors what
    // create_http_integration / install_common_integration produces.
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

    // Create an ephemeral fork pointing at the parent — same primitive
    // ask_agent and the schedule path use.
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

    // Direct attachment: the fork has zero `agent_integrations` rows of
    // its own. (Locks the create_ephemeral_agent contract — if a future
    // change starts copying rows on fork creation, this test surfaces
    // the divergence so the executor-side resolver fallback can be
    // re-evaluated.)
    let own = db::get_integrations_for_agent(&pool, &fork.id)
        .await
        .unwrap();
    assert!(
        own.is_empty(),
        "ephemeral forks should not have `agent_integrations` rows of their own"
    );

    // Runtime lookup path: when `ephemeral_parent_id` is set, the
    // executor reads integrations from the parent. Mirrors what
    // `build_tool_artifacts` now does at line 467.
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
    // Defense-in-depth source-level lock: the integration-resolver inside
    // `build_tool_artifacts` must consult `ephemeral_parent_id` so forks
    // inherit the parent's tool surface. Mirrors the existing
    // `build_tool_artifacts_dedupes_tool_names` source-grep pattern; a
    // future refactor that drops the `ephemeral_parent_id` branch fails
    // here before the behavioral test even runs.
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
    // Config without `ephemeral` parses with `ephemeral == true`. This is
    // the spec's "default true; opt out is the deliberate choice" semantic.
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
