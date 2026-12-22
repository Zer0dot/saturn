//! Ephemeral schedule fires spawn a one-turn fork instead of waking the
//! target with a Priority message; target history untouched, no interrupt
//! sent. Mirrors `ask_agent`'s setup_fork pattern with `asker = System`.

use crate::common::{create_test_agent, drain, fork, history_len, scalar, test_pool};
use crate::support::{
    every_minute, inbox, now, seed, seed_due, terminated, tick, tick_with, watch_interrupt,
};
use saturn::db::{self, MessageSender, MessageType};
use saturn::events::SystemEvent;
use saturn::scheduler::ScheduleView;
use serde_json::json;
use tokio::sync::broadcast;

#[tokio::test]
async fn ephemeral_schedule_fire_spawns_fork_without_touching_target() {
    let pool = test_pool().await;
    let (events_tx, mut events_rx) = broadcast::channel(64);
    let interrupts = Default::default();
    let target = create_test_agent(&pool, "target_a", None).await;
    let schedule_id = seed_due(
        &pool,
        every_minute("daily report", true),
        &target.id,
        now() - 60,
    )
    .await;
    let mut interrupt = watch_interrupt(&interrupts, &target.id);
    let history_before = history_len(&pool, &target.id).await;

    assert_eq!(tick_with(&pool, &events_tx, &interrupts).await, 1);

    assert_eq!(
        history_len(&pool, &target.id).await,
        history_before,
        "ephemeral fire must not append to target's history"
    );
    assert!(
        !interrupt.has_changed().unwrap(),
        "ephemeral schedule fire must NOT signal the target's interrupt channel"
    );
    assert!(interrupt.borrow_and_update().is_none());

    let fork_id: String = scalar(
        &pool,
        "SELECT id FROM agents WHERE ephemeral_parent_id = ?",
        &[&target.id],
    )
    .await;
    let (asker_kind, asker_id): (String, Option<String>) = sqlx::query_as(
        "SELECT c.sender_kind, c.sender_id FROM callbacks c
         JOIN agents a ON a.spawn_callback_id = c.id WHERE a.id = ?",
    )
    .bind(&fork_id)
    .fetch_one(&pool)
    .await
    .expect("fork must have a pinned spawn callback");
    assert_eq!(asker_kind, "system");
    assert!(
        asker_id.is_none(),
        "system-asker callback must have NULL sender_id"
    );

    let fork_inbox = inbox(&pool, &fork_id).await;
    let trigger = fork_inbox
        .iter()
        .find(|m| m.payload.contains("daily report"))
        .expect("fork's inbox must carry the trigger message");
    assert_eq!(trigger.msg_type, MessageType::CallbackRequest);
    assert!(matches!(trigger.sender, MessageSender::System));

    // Groups fork-answer SSE under the target's panel for the visualizer.
    let forked = drain(&mut events_rx)
        .into_iter()
        .find_map(|event| match event {
            SystemEvent::ScheduleFireForked {
                schedule_id,
                target_id,
                fork_id,
                callback_id,
                message,
            } => Some((schedule_id, target_id, fork_id, callback_id, message)),
            _ => None,
        });
    let (sid, target_id, event_fork_id, callback_id, message) =
        forked.expect("ephemeral fire must emit ScheduleFireForked");
    assert_eq!(sid, schedule_id);
    assert_eq!(target_id, target.id);
    assert!(!event_fork_id.is_empty());
    assert!(!callback_id.is_empty());
    assert_eq!(message, "daily report");
}

#[tokio::test]
async fn ephemeral_schedule_forks_each_live_target() {
    let pool = test_pool().await;
    let a = create_test_agent(&pool, "alpha", None).await;
    let b = create_test_agent(&pool, "bravo", None).await;
    let c = create_test_agent(&pool, "charlie", None).await;
    let dead = terminated(&pool, "dead").await;
    let attach = [a.id.as_str(), &b.id, &c.id, &dead.id];
    let config = every_minute("fan out", true);
    seed(&pool, "schedule", config, &a.id, &attach, Some(now() - 60)).await;

    assert_eq!(tick(&pool).await, 1);

    let mut parents: Vec<String> = sqlx::query_scalar(
        "SELECT ephemeral_parent_id FROM agents WHERE ephemeral_parent_id IS NOT NULL",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    parents.sort();
    let mut live = vec![a.id, b.id, c.id];
    live.sort();
    assert_eq!(
        parents, live,
        "one fork per live target, none for the dead one"
    );
}

/// Forks own no `agent_integrations` rows; tools resolve through `ephemeral_parent_id`.
#[tokio::test]
async fn fork_owns_no_integration_rows() {
    let pool = test_pool().await;
    let parent = create_test_agent(&pool, "parent_with_tools", None).await;
    let config = json!({
        "url": "https://example.test/send",
        "method": "POST",
        "headers": {},
        "body_schema": {"type": "object"},
        "auth_kind": "url_inline",
        "credential_lookup_name": "fake-cred",
        "credential_status": "set",
        "tool_name": "telegram_send_message",
        "tool_description": "send a telegram message",
    });
    let integration_id = seed(&pool, "http", config, &parent.id, &[&parent.id], None).await;

    let fork = fork(&pool, &parent.title, &parent, Some(0)).await;

    let own = db::get_integrations_for_agent(&pool, &fork.id)
        .await
        .unwrap();
    assert!(
        own.is_empty(),
        "ephemeral forks should not have `agent_integrations` rows of their own"
    );
    assert_eq!(
        fork.ephemeral_parent_id.as_deref(),
        Some(parent.id.as_str())
    );
    let inherited: Vec<_> = db::get_integrations_for_agent(&pool, &parent.id)
        .await
        .unwrap()
        .into_iter()
        .map(|i| (i.id, i.kind))
        .collect();
    assert_eq!(inherited, [(integration_id, "http".to_string())]);
}

/// Absent `ephemeral` defaults true; opt-out is the deliberate choice.
#[test]
fn schedule_view_ephemeral_defaults_true() {
    let absent = json!({
        "kind": "schedule",
        "cron": "0 * * * * *",
        "message": "no flag here",
        "enabled": true,
    });
    let view = ScheduleView::from_config(&absent).unwrap();
    assert!(view.ephemeral, "absent flag must default to true");
    let view = ScheduleView::from_config(&every_minute("explicit false", false)).unwrap();
    assert!(!view.ephemeral, "explicit false must round-trip");
}
