use super::*;

#[tokio::test]
async fn empty_stdout_does_not_fire() {
    let pool = crate::common::test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "watcher-target", None).await;

    // `true` exits 0 with empty stdout — should be no-fire.
    let cfg = shell_watcher("true".into());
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
        on_fire_message: "fired: {stdout}".into(),
        persistent: true,
        ..shell_watcher("echo telegram-says-hi".into())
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

    let cfg = shell_watcher("echo failure-output >&2; exit 7".into());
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
        interval_seconds: 0, // continuous mode
        persistent: true,
        ..shell_watcher("echo hi".into())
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
        interval_seconds: 60,
        timeout_seconds: 1,
        ..shell_watcher("sleep 30".into())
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
async fn overlapping_run_skipped_via_in_flight_set() {
    let pool = crate::common::test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "watcher-target", None).await;

    // Sleep 500ms to keep the first poll in-flight while we tick again.
    let cfg = WatcherConfig {
        interval_seconds: 0,
        ..shell_watcher("sleep 0.5".into())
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
        timeout_seconds: 120,
        ..shell_watcher(format!("sleep 30 & echo $! > {}; wait", pidfile.display()))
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
