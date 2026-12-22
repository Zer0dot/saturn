use crate::common::{create_test_agent, test_pool, ToolResultExt, ToolRig, WAIT_DEADLINE};
use crate::support::*;
use saturn::api::integrations::WatcherConfig;
use saturn::db;
use saturn::events::SystemEvent;
use saturn::tools::{execute_tool, ToolContext};
use serde_json::json;

/// `list_due_watchers` filters `enabled` in SQL: the only guard against
/// re-running a paused watcher.
#[tokio::test]
async fn disabled_watcher_excluded_from_list_due_watchers() {
    let pool = test_pool().await;
    let agent = create_test_agent(&pool, "watcher-target", None).await;
    let now = chrono::Utc::now().timestamp();
    let enabled = watcher_cfg("echo en");
    let disabled = WatcherConfig {
        enabled: false,
        ..enabled.clone()
    };
    let enabled_id = make_watcher(&pool, &agent.id, &enabled, now).await;
    let disabled_id = make_watcher(&pool, &agent.id, &disabled, now).await;

    let due = db::list_due_watchers(&pool, now).await.unwrap();
    assert!(due.iter().any(|i| i.id == enabled_id), "enabled is due");
    assert!(
        due.iter().all(|i| i.id != disabled_id),
        "disabled is filtered"
    );
}

/// The no-fire arm of `update_watcher_after_poll` leaves `last_fire_at` alone.
#[tokio::test]
async fn last_fire_at_preserved_across_subsequent_no_fire_poll() {
    let pool = test_pool().await;
    let agent = create_test_agent(&pool, "watcher-target", None).await;
    let t1 = chrono::Utc::now().timestamp();
    let t2 = t1 + 30;
    let id = make_watcher(&pool, &agent.id, &watcher_cfg("echo placeholder"), t1).await;
    for (next_fire_at, fired_at, polled_at) in [(t1 + 30, Some(t1), t1), (t1 + 60, None, t2)] {
        let diag = db::WatcherPollDiag::default();
        db::update_watcher_after_poll(
            &pool,
            &id,
            next_fire_at,
            fired_at,
            polled_at,
            0,
            &json!([]),
            None,
            &diag,
        )
        .await
        .unwrap();
        assert_eq!(integration_row(&pool, &id).await.last_fire_at, Some(t1));
    }
    assert_eq!(fetch_config(&pool, &id).await.last_polled_at, Some(t2));
}

#[tokio::test]
async fn fire_emits_trigger_fired_and_message_sent_events() {
    let pool = test_pool().await;
    let agent = create_test_agent(&pool, "watcher-target", None).await;
    let cfg = WatcherConfig {
        persistent: true,
        ..watcher_cfg("echo signal")
    };
    let id = make_watcher(&pool, &agent.id, &cfg, chrono::Utc::now().timestamp()).await;
    let rig = WatcherRig::new();
    let mut rx = rig.events.subscribe();

    rig.tick(&pool).await;
    let (mut fired, mut sent, mut status) = (false, false, false);
    while !(fired && sent && status) {
        let event = tokio::time::timeout(WAIT_DEADLINE, rx.recv())
            .await
            .unwrap_or_else(|_| panic!("fired={fired} sent={sent} status={status}"))
            .unwrap();
        match event {
            SystemEvent::TriggerFired {
                integration_id,
                kind,
                ..
            } if integration_id == id => {
                assert_eq!(kind, "watcher");
                fired = true;
            }
            SystemEvent::MessageSent { to, .. } if to == agent.id => sent = true,
            SystemEvent::IntegrationUpdated {
                id: updated,
                fields_changed,
                ..
            } if updated == id => {
                assert_eq!(fields_changed, ["status"]);
                let persisted = fetch_config(&pool, &id).await.last_polled_at;
                assert!(persisted.is_some(), "status is published after it persists");
                status = true;
            }
            _ => {}
        }
    }
}

/// A watcher whose only target is terminated neither polls nor counts an
/// error, but its timer still advances so the row does not busy-loop.
#[tokio::test]
async fn skip_and_advance_when_only_attached_agent_is_terminated() {
    let pool = test_pool().await;
    let agent = create_test_agent(&pool, "watcher-target", None).await;
    let (idle, terminated) = (db::AgentStatus::Idle, db::AgentStatus::Terminated);
    db::transition_agent_status(&pool, &agent.id, idle, terminated)
        .await
        .unwrap();
    let now = chrono::Utc::now().timestamp();
    let id = make_watcher(&pool, &agent.id, &watcher_cfg("echo would-fire"), now).await;

    WatcherRig::new().tick(&pool).await;
    let post = wait_watcher(&pool, &id, |c| {
        c.last_poll_outcome.as_deref() == Some("skipped_no_target")
    })
    .await;

    assert!(inbox(&pool, &agent.id).await.is_empty());
    assert_eq!(post.last_polled_at, None, "no external poll ran");
    assert_eq!(post.consecutive_errors, 0);
    let row = integration_row(&pool, &id).await;
    assert_eq!(row.last_fire_at, None);
    assert!(row.next_fire_at.unwrap() > now, "timer advances");
}

/// The full stdout goes to `.watcher/<id>.last_output` in the agent's
/// workspace; the fire message inlines only the 4 KB head plus that path.
#[tokio::test]
async fn fire_writes_full_stdout_to_overflow_file() {
    let pool = test_pool().await;
    let agent = create_test_agent(&pool, "watcher-target", None).await;
    let root = tempfile::tempdir().unwrap();
    let agent_dir = root.path().join("agents").join(&agent.id);
    std::fs::create_dir_all(&agent_dir).unwrap();
    let big_payload = "x".repeat(8192);
    let cfg = WatcherConfig {
        on_fire_message: "Inline head: {stdout}\nFull at: {overflow_path}".into(),
        persistent: true,
        ..watcher_cfg(format!("printf '{big_payload}'"))
    };
    let id = make_watcher(&pool, &agent.id, &cfg, chrono::Utc::now().timestamp()).await;

    WatcherRig::with_workspace(root.path()).tick(&pool).await;
    let inbox = wait_inbox(&pool, &agent.id, 1).await;

    let overflow = agent_dir.join(".watcher").join(format!("{id}.last_output"));
    assert_eq!(std::fs::read_to_string(&overflow).unwrap(), big_payload);
    let message = &inbox[0].payload;
    assert!(message.contains(&*overflow.to_string_lossy()), "{message}");
    assert!(!message.contains(&big_payload), "only the head is inlined");
}

/// `on_fire_message` placeholders are substituted under the auto-prepended
/// `[trigger:watcher:<id>]` prefix the prompt's trigger rule depends on.
#[tokio::test]
async fn fire_message_substitutes_template_placeholders() {
    let pool = test_pool().await;
    let agent = create_test_agent(&pool, "watcher-target", None).await;
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(root.path().join("agents").join(&agent.id)).unwrap();
    let cfg = WatcherConfig {
        on_fire_message: "WATCHER={watcher_name} ID={watcher_id} STDOUT_HEAD={stdout}".into(),
        persistent: true,
        ..watcher_cfg("echo telegram-payload-here")
    };
    let id = make_watcher(&pool, &agent.id, &cfg, chrono::Utc::now().timestamp()).await;

    WatcherRig::with_workspace(root.path()).tick(&pool).await;
    let payload = &wait_inbox(&pool, &agent.id, 1).await[0].payload;

    assert!(
        payload.starts_with(&format!("[trigger:watcher:{id}]")),
        "{payload}"
    );
    for part in [
        "WATCHER=test-watcher",
        &format!("ID={id}"),
        "STDOUT_HEAD=telegram-payload-here",
    ] {
        assert!(payload.contains(part), "{part}: {payload}");
    }
}

#[tokio::test]
async fn delete_watcher_removes_overflow_file() {
    let pool = test_pool().await;
    let agent = create_test_agent(&pool, "watcher-target", None).await;
    let id = make_watcher(&pool, &agent.id, &watcher_cfg("echo data"), 0).await;
    let workspace = tempfile::tempdir().unwrap();
    let overflow = workspace
        .path()
        .join(".watcher")
        .join(format!("{id}.last_output"));
    std::fs::create_dir_all(overflow.parent().unwrap()).unwrap();
    std::fs::write(&overflow, "prior fire payload").unwrap();

    let rig = ToolRig::new(&pool);
    let ctx = ToolContext {
        workspace_dir: Some(workspace.path()),
        ..rig.ctx(&agent.id)
    };
    execute_tool(&ctx, "delete_watcher", &json!({"integration_id": id}))
        .await
        .ok();

    assert!(
        !overflow.exists(),
        "delete_watcher removes the overflow file"
    );
    assert!(db::get_integration(&pool, &id).await.unwrap().is_none());
}

/// Deleting a watcher purges its queued fires (else they drain on the next
/// dispatch) but keeps processed history and other watchers' messages.
#[tokio::test]
async fn delete_pending_trigger_messages_purges_only_matching_unprocessed() {
    let pool = test_pool().await;
    let agent = create_test_agent(&pool, "watcher-target", None).await;
    let pending = "[trigger:watcher:doomed-watcher-id]\nfire-1";
    let seen = "[trigger:watcher:doomed-watcher-id]\nfire-0-already-seen";
    let other = "[trigger:watcher:other-watcher-id]\nunrelated";
    system_message(&pool, &agent.id, pending).await;
    let processed = system_message(&pool, &agent.id, seen).await;
    db::mark_message_processed(&pool, &processed.id)
        .await
        .unwrap();
    system_message(&pool, &agent.id, other).await;

    let purged = db::delete_pending_trigger_messages(&pool, "watcher", "doomed-watcher-id")
        .await
        .unwrap();
    assert_eq!(purged, 1, "only the unprocessed doomed message");

    let left: Vec<String> = inbox(&pool, &agent.id)
        .await
        .into_iter()
        .map(|m| m.payload)
        .collect();
    assert!(
        !left.iter().any(|p| p.contains(pending)),
        "doomed fire purged"
    );
    assert!(
        left.iter().any(|p| p.contains("fire-0-already-seen")),
        "history kept"
    );
    assert!(
        left.iter().any(|p| p.contains(other)),
        "other watcher untouched"
    );
}
