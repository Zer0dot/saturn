use crate::common::{create_test_agent, test_pool, wait_until, WAIT_DEADLINE};
use crate::support::*;
use saturn::api::integrations::WatcherConfig;
use saturn::db;

#[tokio::test]
async fn ring_buffer_appends_oldest_dropped_at_cap() {
    let pool = test_pool().await;
    let agent = create_test_agent(&pool, "watcher-target", None).await;
    let cfg = WatcherConfig {
        interval_seconds: 60,
        ..watcher_cfg("echo 'err1' >&2; exit 1")
    };
    let now = chrono::Utc::now().timestamp();
    let id = make_watcher(&pool, &agent.id, &cfg, now).await;
    let rig = WatcherRig::new();

    for i in 1..=6 {
        // Re-arm until the previous poll releases its in-flight slot.
        wait_until("watcher poll spawns", WAIT_DEADLINE, || async {
            db::set_integration_next_fire_at(&pool, &id, now)
                .await
                .unwrap();
            rig.tick(&pool).await == 1
        })
        .await;
        // last_errors saturates at the cap; consecutive_errors counts every poll.
        wait_watcher(&pool, &id, |c| c.consecutive_errors >= i).await;
    }

    let post = fetch_config(&pool, &id).await;
    assert_eq!(post.last_errors.len(), 5, "ring caps at 5");
    for entry in &post.last_errors {
        assert!(
            entry.contains("exit 1"),
            "ring entry names the exit: {entry}"
        );
    }
    assert_eq!(post.consecutive_errors, 6);
}

/// A clean poll resets `consecutive_errors` but keeps the error window,
/// except a pre-scrub (version 0) ring, which cannot be trusted and is purged.
#[tokio::test]
async fn clean_poll_keeps_scrubbed_error_ring_and_purges_legacy_ring() {
    let recent = vec![
        "exit 1: first old error".to_string(),
        "exit 1: second old error".into(),
        "exit 1: third old error".into(),
    ];
    let legacy = vec!["legacy-raw-secret-must-be-purged".to_string()];
    for (why, errors, version, seeded, kept) in [
        ("scrubbed ring", 3, 1, recent.clone(), recent.clone()),
        ("legacy raw ring", 1, 0, legacy, vec![]),
    ] {
        let pool = test_pool().await;
        let agent = create_test_agent(&pool, "watcher-target", None).await;
        let cfg = WatcherConfig {
            interval_seconds: 60,
            consecutive_errors: errors,
            last_errors: seeded,
            last_errors_version: version,
            ..watcher_cfg("true")
        };
        let id = make_watcher(&pool, &agent.id, &cfg, chrono::Utc::now().timestamp()).await;

        WatcherRig::new().tick(&pool).await;
        let post = wait_watcher(&pool, &id, |c| c.last_polled_at.is_some()).await;

        assert_eq!(post.consecutive_errors, 0, "{why}");
        assert_eq!(post.last_errors, kept, "{why}");
        assert_eq!(post.last_errors_version, 1, "{why}");
    }
}

/// The 20th consecutive error disables the watcher, drops it from the due
/// list, and tells the owner under a prefix distinct from `[trigger:watcher:`
/// so the prompt's trigger rule does not fire on it.
#[tokio::test]
async fn auto_disables_at_threshold_and_posts_system_message() {
    let pool = test_pool().await;
    let agent = create_test_agent(&pool, "watcher-target", None).await;
    let cfg = WatcherConfig {
        interval_seconds: 60,
        consecutive_errors: 19,
        ..watcher_cfg("echo 'fatal-error' >&2; exit 7")
    };
    let now = chrono::Utc::now().timestamp();
    let id = make_watcher(&pool, &agent.id, &cfg, now).await;

    WatcherRig::new().tick(&pool).await;
    let post = wait_watcher(&pool, &id, |c| !c.enabled).await;
    assert_eq!(post.consecutive_errors, 20);

    let inbox = wait_inbox(&pool, &agent.id, 1).await;
    let notice = inbox
        .iter()
        .find(|m| m.payload.contains("[watcher-auto-disabled:"))
        .expect("auto-disable notice");
    let text = &notice.payload;
    assert_eq!(notice.msg_type, db::MessageType::System);
    assert!(text.contains(&id), "{text}");
    assert!(
        text.contains("fatal-error") || text.contains("exit 7"),
        "{text}"
    );
    assert!(
        text.contains("update_watcher"),
        "points at re-enable: {text}"
    );
    assert!(!text.starts_with("[trigger:watcher:"), "{text}");

    db::set_integration_next_fire_at(&pool, &id, now)
        .await
        .unwrap();
    let due = db::list_due_watchers(&pool, now + 100).await.unwrap();
    assert!(
        due.iter().all(|i| i.id != id),
        "disabled watcher is never due"
    );
}
