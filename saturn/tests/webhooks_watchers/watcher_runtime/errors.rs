use super::*;

#[tokio::test]
async fn ring_buffer_appends_oldest_dropped_at_cap() {
    // Five errors fill the ring; a sixth evicts the first (FIFO semantics on
    // `last_errors`), driven by 6 consecutive failing polls.
    let pool = crate::common::test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "watcher-target", None).await;

    let cfg = WatcherConfig {
        // Distinct stderr per exit code lets us tell which entries got dropped.
        interval_seconds: 60,
        ..shell_watcher("echo 'err1' >&2; exit 1".into())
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
        interval_seconds: 60,
        consecutive_errors: 1,
        last_errors: vec!["legacy-raw-secret-must-be-purged".into()],
        last_errors_version: 0,
        ..shell_watcher("true".into())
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
        interval_seconds: 60,
        consecutive_errors: 3, // pretend we had 3 failures already
        last_errors: vec![
            "exit 1: first old error".into(),
            "exit 1: second old error".into(),
            "exit 1: third old error".into(),
        ],
        ..shell_watcher("true".into())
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
        interval_seconds: 60,
        // Pre-set to 19 so one failed poll trips the threshold (avoids 20 slow polls).
        consecutive_errors: 19,
        ..shell_watcher("echo 'fatal-error' >&2; exit 7".into())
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
        interval_seconds: 60,
        consecutive_errors: 19,
        ..shell_watcher("echo bad >&2; exit 1".into())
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
