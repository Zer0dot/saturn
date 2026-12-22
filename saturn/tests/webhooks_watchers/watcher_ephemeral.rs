//! Ephemeral watcher fires (the default): a fire spawns a one-turn fork via
//! spawn callback instead of writing to the target's inbox, like ephemeral
//! schedules. `persistent: true` opts back into inbox delivery.

use crate::common::{
    create_test_agent, exec, exec_tool, history_len, scalar, test_pool, wait_for, ToolResultExt,
    WAIT_DEADLINE,
};
use crate::support::*;
use saturn::api::integrations::WatcherConfig;
use saturn::db::{self, MessageSender, MessageType};
use saturn::events::SystemEvent;
use saturn::interrupt::InterruptCause;
use serde_json::json;

const FORKS: &str = "SELECT COUNT(*) FROM agents WHERE ephemeral_parent_id IS NOT NULL";

fn fire_cfg(persistent: bool) -> WatcherConfig {
    WatcherConfig {
        on_fire_message: "handle: {stdout}".into(),
        persistent,
        ..watcher_cfg("echo new-event-arrived")
    }
}

async fn wait_last_fire(pool: &db::SqlitePool, id: &str) {
    wait_for("watcher fire recorded", WAIT_DEADLINE, || async {
        integration_row(pool, id).await.last_fire_at
    })
    .await;
}

#[tokio::test]
async fn default_fire_spawns_fork_and_leaves_target_untouched() {
    let pool = test_pool().await;
    let target = create_test_agent(&pool, "ephemeral-target", None).await;
    let watcher_id = make_watcher(&pool, &target.id, &fire_cfg(false), 0).await;
    let history_before = history_len(&pool, &target.id).await;
    let rig = WatcherRig::new();
    let mut interrupt = rig.interrupt_probe(&target.id);
    let mut rx = rig.events.subscribe();

    rig.tick(&pool).await;
    let fork_id = wait_for("watcher fork", WAIT_DEADLINE, || async {
        forks_of(&pool, &target.id).await.into_iter().next()
    })
    .await;
    // Fork setup writes the trigger message last.
    let delivered = wait_inbox(&pool, &fork_id, 1).await;

    let sender: (String, Option<String>) = sqlx::query_as(
        "SELECT c.sender_kind, c.sender_id FROM callbacks c
         JOIN agents a ON a.spawn_callback_id = c.id WHERE a.id = ?",
    )
    .bind(&fork_id)
    .fetch_one(&pool)
    .await
    .expect("fork must have a pinned spawn callback");
    assert_eq!(
        sender,
        ("system".into(), None),
        "system asker, like schedules"
    );
    assert_eq!(delivered.len(), 1);
    let trigger = &delivered[0];
    assert_eq!(trigger.msg_type, MessageType::CallbackRequest);
    assert!(matches!(trigger.sender, MessageSender::System));
    assert!(
        trigger.payload.contains("[trigger:watcher:"),
        "{}",
        trigger.payload
    );
    assert!(
        trigger.payload.contains("handle: new-event-arrived"),
        "{}",
        trigger.payload
    );

    assert!(
        inbox(&pool, &target.id).await.is_empty(),
        "target inbox untouched"
    );
    assert_eq!(history_len(&pool, &target.id).await, history_before);
    let guidance: i64 = scalar(
        &pool,
        "SELECT COUNT(*) FROM agent_history WHERE agent_id = ? AND from_label = 'system'",
        &[&fork_id],
    )
    .await;
    assert!(guidance >= 1, "guidance marker lands in the fork's history");
    assert!(
        !interrupt.has_changed().unwrap(),
        "target is not interrupted"
    );
    assert!(interrupt.borrow_and_update().is_none());

    let events = wait_events(&mut rx, |seen| {
        let forked = seen
            .iter()
            .any(|e| matches!(e, SystemEvent::WatcherFireForked { .. }));
        forked
            && seen
                .iter()
                .any(|e| matches!(e, SystemEvent::TriggerFired { .. }))
    })
    .await;
    for event in events {
        match event {
            SystemEvent::WatcherFireForked {
                watcher_id: wid,
                target_id,
                fork_id: fid,
                callback_id,
                message,
            } => {
                assert_eq!(
                    (wid, target_id, fid),
                    (watcher_id.clone(), target.id.clone(), fork_id.clone())
                );
                assert!(!callback_id.is_empty());
                assert!(
                    message.contains("handle: new-event-arrived"),
                    "unprefixed body: {message}"
                );
            }
            SystemEvent::TriggerFired { agent_id, kind, .. } => {
                assert_eq!(kind, "watcher");
                assert_eq!(
                    agent_id, fork_id,
                    "TriggerFired names the fork, like schedules"
                );
            }
            _ => {}
        }
    }
}

#[tokio::test]
async fn persistent_fire_enqueues_inbox_message_and_spawns_no_fork() {
    let pool = test_pool().await;
    let target = create_test_agent(&pool, "persistent-target", None).await;
    make_watcher(&pool, &target.id, &fire_cfg(true), 0).await;

    WatcherRig::new().tick(&pool).await;
    let delivered = wait_inbox(&pool, &target.id, 1).await;

    assert_eq!(delivered[0].msg_type, MessageType::System);
    assert!(delivered[0].payload.contains("handle: new-event-arrived"));
    assert_eq!(scalar::<i64>(&pool, FORKS, &[]).await, 0, "no fork");
}

/// The fire-time recheck must not fork a live turn for a target terminated
/// while a long poll ran; the timer still advances.
#[tokio::test]
async fn ephemeral_fire_skipped_when_target_terminated_mid_poll() {
    let pool = test_pool().await;
    let target = create_test_agent(&pool, "doomed-target", None).await;
    // The marker proves the poll passed its target lookup before termination.
    let dir = tempfile::tempdir().unwrap();
    let marker = dir.path().join("started");
    let cfg = WatcherConfig {
        poll_command: format!("touch {}; sleep 1; echo late-event", marker.display()),
        ..fire_cfg(false)
    };
    let id = make_watcher(&pool, &target.id, &cfg, 0).await;
    let now = chrono::Utc::now().timestamp();

    WatcherRig::new().tick(&pool).await;
    wait_for("poll started", WAIT_DEADLINE, || async {
        marker.exists().then_some(())
    })
    .await;
    let (idle, terminated) = (db::AgentStatus::Idle, db::AgentStatus::Terminated);
    db::transition_agent_status(&pool, &target.id, idle, terminated)
        .await
        .unwrap();
    wait_last_fire(&pool, &id).await;

    assert_eq!(scalar::<i64>(&pool, FORKS, &[]).await, 0, "no fork");
    let next_fire_at = integration_row(&pool, &id).await.next_fire_at.unwrap();
    assert!(next_fire_at >= now + 29, "timer advances: {next_fire_at}");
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
        let pool = test_pool().await;
        let target = create_test_agent(&pool, "busy-receiver", None).await;
        let cfg = WatcherConfig {
            priority,
            ..fire_cfg(true)
        };
        let id = make_watcher(&pool, &target.id, &cfg, 0).await;
        let ordinary = system_message(&pool, &target.id, "older ordinary message").await;
        let backdate = "UPDATE messages SET created_at = created_at - 60 WHERE id = ?";
        exec(&pool, backdate, &[&ordinary.id]).await;
        let rig = WatcherRig::new();
        let mut interrupt = rig.interrupt_probe(&target.id);
        let mut rx = rig.events.subscribe();

        rig.tick(&pool).await;
        let prefix = format!("[trigger:watcher:{id}]");
        let message = wait_for("watcher fire", WAIT_DEADLINE, || async {
            let delivered = inbox(&pool, &target.id).await;
            delivered
                .into_iter()
                .find(|m| m.payload.starts_with(&prefix))
        })
        .await;

        assert_eq!(message.msg_type, MessageType::System);
        assert_eq!(message.urgency.is_priority(), priority);
        assert_eq!(interrupt.has_changed().unwrap(), priority);
        let cause = priority.then_some(InterruptCause::PriorityMessage);
        assert_eq!(*interrupt.borrow_and_update(), cause);
        let next = db::get_next_message(&pool, &target.id, Some("unrelated-workstream"))
            .await
            .unwrap()
            .unwrap();
        let first = if priority { &message.id } else { &ordinary.id };
        assert_eq!(&next.id, first);
        let sent = crate::common::drain(&mut rx)
            .into_iter()
            .find_map(|e| match e {
                SystemEvent::MessageSent { id, urgency, .. } if id == message.id => Some(urgency),
                _ => None,
            });
        let urgency = if priority { "priority" } else { "normal" };
        assert_eq!(sent.as_deref(), Some(urgency));
        // Completion releases the in-flight slot and advances the timer; a
        // later tick must not duplicate the consumed fire.
        wait_last_fire(&pool, &id).await;
        let respawned = WatcherRig::new().tick(&pool).await;
        assert_eq!(
            respawned, 0,
            "priority={priority}: consumed fire is not due again"
        );
        assert_eq!(
            inbox(&pool, &target.id).await.len(),
            2,
            "priority={priority}"
        );
        assert_eq!(
            scalar::<i64>(&pool, FORKS, &[]).await,
            0,
            "priority={priority}"
        );
    }
}

/// An edit that lands while a poll is held applies to that poll's fire, in
/// both priority directions and both persistent/fork directions.
#[tokio::test]
async fn delivery_updates_during_held_poll_apply_to_its_next_fire() {
    for (persistent, priority, next_persistent, next_priority) in [
        (true, false, true, true),
        (true, true, true, false),
        (false, false, true, true),
        (true, true, false, false),
    ] {
        let pool = test_pool().await;
        let target = create_test_agent(&pool, "held-poll-receiver", None).await;
        let dir = tempfile::tempdir().unwrap();
        let started = dir.path().join("started");
        let release = dir.path().join("release");
        let cfg = WatcherConfig {
            priority,
            poll_command: format!(
                "touch '{}'; while [ ! -f '{}' ]; do sleep 0.01; done; printf held-event",
                started.display(),
                release.display()
            ),
            ..fire_cfg(persistent)
        };
        let id = make_watcher(&pool, &target.id, &cfg, 0).await;
        let rig = WatcherRig::new();
        let mut interrupt = rig.interrupt_probe(&target.id);

        rig.tick(&pool).await;
        wait_for("poll held", WAIT_DEADLINE, || async {
            started.exists().then_some(())
        })
        .await;
        let edit =
            json!({"integration_id": id, "persistent": next_persistent, "priority": next_priority});
        exec_tool(&pool, &target.id, "update_watcher", edit)
            .await
            .ok();
        std::fs::write(&release, "go").unwrap();
        wait_last_fire(&pool, &id).await;

        let delivered = inbox(&pool, &target.id).await;
        let forks = forks_of(&pool, &target.id).await;
        if next_persistent {
            assert_eq!(delivered.len(), 1);
            assert!(forks.is_empty());
            assert_eq!(delivered[0].urgency.is_priority(), next_priority);
            assert!(delivered[0].payload.contains("held-event"));
        } else {
            assert!(delivered.is_empty());
            assert_eq!(forks.len(), 1);
            let fork_inbox = inbox(&pool, &forks[0]).await;
            assert!(fork_inbox.iter().any(|m| m.payload.contains("held-event")));
        }
        assert_eq!(interrupt.has_changed().unwrap(), next_priority);
        let cause = next_priority.then_some(InterruptCause::PriorityMessage);
        assert_eq!(*interrupt.borrow_and_update(), cause);
    }
}
