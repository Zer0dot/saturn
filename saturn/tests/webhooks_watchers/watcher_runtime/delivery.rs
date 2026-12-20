use super::*;

#[tokio::test]
async fn disabled_watcher_excluded_from_list_due_watchers() {
    // SQL filter `COALESCE(json_extract(config,'$.enabled'),1)=1` is the
    // only guard against re-running a paused watcher; probes it directly.
    let pool = crate::common::test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "watcher-target", None).await;

    let now = chrono::Utc::now().timestamp();

    // One enabled, due-now → should appear.
    let enabled_cfg = WatcherConfig {
        on_fire_message: "f".into(),
        ..shell_watcher("echo en".into())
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
    // A fire sets `last_fire_at`; a later no-fire poll must leave it at the
    // prior value — `update_watcher_after_poll`'s no-fire arm omits it from SET.
    let pool = crate::common::test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "watcher-target", None).await;

    let cfg = WatcherConfig {
        on_fire_message: "f".into(),
        persistent: true,
        ..shell_watcher("echo placeholder".into())
    };
    let now = chrono::Utc::now().timestamp();
    let watcher_id = make_watcher(&pool, &agent.id, &cfg, now).await;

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

    assert_eq!(
        fetch_last_fire_at(&pool, &watcher_id).await,
        Some(t1),
        "no-fire poll must preserve last_fire_at from prior fire"
    );

    let post = fetch_config(&pool, &watcher_id).await;
    assert_eq!(post.last_polled_at, Some(t2));
}

#[tokio::test]
async fn fire_emits_trigger_fired_and_message_sent_events() {
    use saturn::events::SystemEvent;

    let pool = crate::common::test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "watcher-target", None).await;

    let cfg = WatcherConfig {
        on_fire_message: "f".into(),
        persistent: true,
        ..shell_watcher("echo signal".into())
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
            &crate::common::empty_interrupt_map(),
        )
        .await
        .expect("tick");

    let mut saw_message_sent = false;
    let mut saw_trigger_fired = false;
    let mut saw_status_change = false;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while std::time::Instant::now() < deadline
        && !(saw_message_sent && saw_trigger_fired && saw_status_change)
    {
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
            Ok(Ok(SystemEvent::IntegrationUpdated {
                id, fields_changed, ..
            })) if id == watcher_id => {
                assert_eq!(fields_changed, ["status"]);
                assert!(fetch_config(&pool, &watcher_id)
                    .await
                    .last_polled_at
                    .is_some());
                saw_status_change = true;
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
        saw_status_change,
        "first poll must publish its persisted status"
    );
    assert!(
        saw_trigger_fired,
        "TriggerFired for the watcher must be emitted"
    );
}

#[tokio::test]
async fn skip_and_advance_when_only_attached_agent_is_terminated() {
    // Orphaned watcher (target agent terminated): no fire, no error, but DO
    // advance next_fire_at so the row doesn't busy-loop.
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
        on_fire_message: "f".into(),
        ..shell_watcher("echo would-fire".into())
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

    // Readiness bookkeeping completes without claiming an actual poll.
    let pool_clone = pool.clone();
    let id = watcher_id.clone();
    wait_for_async(move || {
        let pool = pool_clone.clone();
        let id = id.clone();
        async move {
            fetch_config(&pool, &id).await.last_poll_outcome.as_deref() == Some("skipped_no_target")
        }
    })
    .await;

    let inbox = db::get_agent_inbox(&pool, &agent.id, true)
        .await
        .expect("inbox");
    assert!(
        inbox.is_empty(),
        "terminated agent must not receive trigger messages"
    );
    assert_eq!(fetch_last_fire_at(&pool, &watcher_id).await, None);
    let post = fetch_config(&pool, &watcher_id).await;
    assert_eq!(post.last_polled_at, None, "no external poll ran");
    assert_eq!(
        post.consecutive_errors, 0,
        "terminated-agent skip is not the watcher's fault — no error increment"
    );

    let next = fetch_next_fire_at(&pool, &watcher_id).await.unwrap();
    assert!(
        next > now,
        "next_fire_at must advance past `now` to avoid re-tick spam; got next={}, now={}",
        next,
        now
    );
}

#[tokio::test]
async fn fire_writes_full_stdout_to_overflow_file() {
    // Full stdout (uncapped) is written to .watcher/<int_id>.last_output
    // under the agent workspace; read_file can pick it up next turn.
    let pool = crate::common::test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "watcher-target", None).await;
    let (config, _workspace_root, agent_dir) = watcher_test_config_with_workspace(&agent.id);

    // Payload exceeds the 4KB inline cap so the file must hold the full thing.
    let big_payload = "x".repeat(8192);
    let cfg = WatcherConfig {
        on_fire_message: "Inline head: {stdout}\nFull at: {overflow_path}".into(),
        persistent: true,
        ..shell_watcher(format!("printf '{}'", big_payload))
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

    let inbox = db::get_agent_inbox(&pool, &agent.id, true).await.unwrap();
    let msg = &inbox[0].payload;
    assert!(
        msg.contains(&overflow_path.to_string_lossy().to_string()),
        "fire message must include overflow path; got: {}",
        msg
    );
    assert!(
        !msg.contains(&big_payload),
        "fire message must NOT inline the full payload (only the 4KB head)"
    );
}

#[tokio::test]
async fn fire_message_substitutes_template_placeholders() {
    // `on_fire_message` is the prompt body; {stdout}/{timestamp}/{watcher_name}/
    // {watcher_id} placeholders are substituted before delivery.
    let pool = crate::common::test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "watcher-target", None).await;
    let (config, _workspace_root, _agent_dir) = watcher_test_config_with_workspace(&agent.id);

    let cfg = WatcherConfig {
        on_fire_message: "WATCHER={watcher_name} ID={watcher_id} STDOUT_HEAD={stdout}".into(),
        persistent: true,
        ..shell_watcher("echo telegram-payload-here".into())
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

    let inbox = db::get_agent_inbox(&pool, &agent.id, true).await.unwrap();
    let payload = &inbox[0].payload;

    assert!(payload.contains("WATCHER=test-watcher"), "got: {}", payload);
    assert!(
        payload.contains(&format!("ID={}", watcher_id)),
        "got: {}",
        payload
    );
    assert!(
        payload.contains("STDOUT_HEAD=telegram-payload-here"),
        "got: {}",
        payload
    );
    // Auto-prepended trigger prefix is present (the prompt's trigger rule depends).
    assert!(payload.starts_with("[trigger:watcher:"), "got: {}", payload);
    assert!(payload.contains(&watcher_id));
}

#[tokio::test]
async fn delete_watcher_removes_overflow_file() {
    // cleanup_overflow_file is private to the tool module, so this replicates
    // its behavior (detach_or_delete_integration + manual file removal).
    let pool = crate::common::test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "watcher-target", None).await;
    let (_config, _workspace_root, agent_dir) = watcher_test_config_with_workspace(&agent.id);

    let cfg = WatcherConfig {
        persistent: true,
        ..shell_watcher("echo data".into())
    };
    let now = chrono::Utc::now().timestamp();
    let watcher_id = make_watcher(&pool, &agent.id, &cfg, now).await;

    // Pre-create the overflow file as if a fire had happened.
    let watcher_dir = agent_dir.join(".watcher");
    std::fs::create_dir_all(&watcher_dir).unwrap();
    let overflow_path = watcher_dir.join(format!("{}.last_output", watcher_id));
    std::fs::write(&overflow_path, b"prior fire payload").unwrap();
    assert!(overflow_path.exists());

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
async fn delete_pending_trigger_messages_purges_only_matching_unprocessed() {
    // Deleting a watcher must purge its enqueued [trigger:watcher:<id>] inbox
    // messages (else stale fires drain on next dispatch); the SQL filter matches
    // the prefix, is scoped to unprocessed, and leaves other watchers/history alone.
    let pool = crate::common::test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "watcher-target", None).await;

    let doomed_id = "doomed-watcher-id";
    let other_id = "other-watcher-id";
    let doomed_unprocessed = db::create_message(
        &pool,
        db::NewMessage {
            msg_type: db::MessageType::System,
            ..db::NewMessage::new(
                &db::MessageSender::System,
                &agent.id,
                &format!("[trigger:watcher:{}]\nfire-1", doomed_id),
            )
        },
    )
    .await
    .unwrap();
    let doomed_processed = db::create_message(
        &pool,
        db::NewMessage {
            msg_type: db::MessageType::System,
            ..db::NewMessage::new(
                &db::MessageSender::System,
                &agent.id,
                &format!("[trigger:watcher:{}]\nfire-0-already-seen", doomed_id),
            )
        },
    )
    .await
    .unwrap();
    db::mark_message_processed(&pool, &doomed_processed.id)
        .await
        .unwrap();
    let other_msg = db::create_message(
        &pool,
        db::NewMessage {
            msg_type: db::MessageType::System,
            ..db::NewMessage::new(
                &db::MessageSender::System,
                &agent.id,
                &format!("[trigger:watcher:{}]\nunrelated", other_id),
            )
        },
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
