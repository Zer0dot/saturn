//! `create_schedule` tool + scheduler tick tests. The tool's `exec()` needs a
//! heavy `ToolContext`, so tests seed rows via DB ops (as the tool would) and
//! drive `scheduler::tick` directly — same observable behaviour, no LLM.

use saturn::scheduler;
use saturn::tools::create_schedule::{parse_fire_spec, FireSpec};
use tokio::sync::broadcast;

#[test]
fn tool_is_registered_in_definitions_and_builtin_names() {
    let names = saturn::tools::builtin_tool_names();
    assert!(
        names.contains(&"create_schedule"),
        "create_schedule must appear in builtin_tool_names()"
    );
    let defs = saturn::tools::get_tool_definitions();
    assert!(
        defs.iter().any(|t| t.name.as_str() == "create_schedule"),
        "create_schedule must appear in get_tool_definitions()"
    );
}

/// Recipient sees `message` verbatim with no preamble — if the description
/// stops saying so, agents start passing one-word labels.
#[test]
fn create_schedule_description_warns_message_is_entire_prompt() {
    let defs = saturn::tools::get_tool_definitions();
    let t = defs
        .iter()
        .find(|t| t.name.as_str() == "create_schedule")
        .expect("create_schedule must be registered");
    let desc = t.description.as_deref().unwrap_or("");
    assert!(
        desc.contains("entire prompt"),
        "create_schedule description must name the message as 'entire prompt': {desc}"
    );
    assert!(
        desc.contains("preamble"),
        "create_schedule description must mention 'preamble' (or its absence): {desc}"
    );
}

#[test]
fn update_schedule_description_warns_message_is_entire_prompt() {
    let defs = saturn::tools::get_tool_definitions();
    let t = defs
        .iter()
        .find(|t| t.name.as_str() == "update_schedule")
        .expect("update_schedule must be registered");
    let desc = t.description.as_deref().unwrap_or("");
    assert!(
        desc.contains("entire prompt"),
        "update_schedule description must name the message as 'entire prompt': {desc}"
    );
}

/// Seed a schedule with `next_fire_at` set, attach the target, return the id.
async fn seed_due_schedule(
    pool: &sqlx::SqlitePool,
    cron: &str,
    message: &str,
    enabled: bool,
    target_agent: &saturn::db::Agent,
    next_fire_at: i64,
) -> String {
    // ephemeral:false pins the persistent Priority+interrupt path; the
    // runtime default is ephemeral (fork path, tested elsewhere).
    let config = serde_json::json!({
        "kind": "schedule",
        "oneshot": false,
        "cron": cron,
        "message": message,
        "enabled": enabled,
        "ephemeral": false,
    })
    .to_string();
    let int = saturn::db::create_integration(
        pool,
        "schedule",
        "schedule",
        "test_schedule",
        &config,
        true,
        "self_only",
        "agent",
        &target_agent.id,
    )
    .await
    .unwrap();
    saturn::db::set_integration_next_fire_at(pool, &int.id, next_fire_at)
        .await
        .unwrap();
    saturn::db::create_agent_integration(pool, &target_agent.id, &int.id)
        .await
        .unwrap();
    int.id
}

#[tokio::test]
async fn tick_fires_due_schedule_and_emits_trigger_event() {
    let pool = crate::common::test_pool().await;
    let (events_tx, mut events_rx) = broadcast::channel::<saturn::events::SystemEvent>(64);

    let target = crate::common::create_test_agent(&pool, "target", None).await;
    let now = chrono::Utc::now().timestamp();
    let past = now - 60;
    let int_id = seed_due_schedule(&pool, "0 * * * * *", "good morning", true, &target, past).await;

    let fired = scheduler::tick(
        &pool,
        &events_tx,
        &crate::common::empty_interrupt_map(),
        &saturn::config::WorkspaceConfig::default(),
    )
    .await
    .unwrap();
    assert_eq!(fired, 1, "exactly one schedule should have fired");

    let inbox = saturn::db::get_agent_inbox(&pool, &target.id, true)
        .await
        .unwrap();
    let trigger_msg = inbox
        .iter()
        .find(|m| matches!(m.sender, saturn::db::MessageSender::System))
        .expect("system-sent trigger message should be in inbox");
    assert!(
        trigger_msg.payload.contains("good morning"),
        "payload should carry the configured message body"
    );
    assert!(
        trigger_msg
            .payload
            .contains(&format!("[trigger:schedule:{}]", int_id)),
        "payload should be tagged with the trigger source: {}",
        trigger_msg.payload
    );

    let mut saw_trigger = false;
    let mut saw_message_sent = false;
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(100);
    while std::time::Instant::now() < deadline {
        match tokio::time::timeout(std::time::Duration::from_millis(20), events_rx.recv()).await {
            Ok(Ok(saturn::events::SystemEvent::TriggerFired {
                integration_id,
                agent_id,
                kind,
                ..
            })) => {
                assert_eq!(integration_id, int_id);
                assert_eq!(agent_id, target.id);
                assert_eq!(kind, "schedule");
                saw_trigger = true;
            }
            Ok(Ok(saturn::events::SystemEvent::MessageSent { to, .. })) => {
                if to == target.id {
                    saw_message_sent = true;
                }
            }
            Ok(Ok(_)) => continue,
            _ => break,
        }
    }
    assert!(saw_trigger, "TriggerFired event should be emitted");
    assert!(
        saw_message_sent,
        "MessageSent event for the trigger should be emitted"
    );

    let updated = saturn::db::get_integration(&pool, &int_id)
        .await
        .unwrap()
        .unwrap();
    assert!(
        updated.last_fire_at.is_some(),
        "last_fire_at should be set after the fire"
    );
    let new_next = updated
        .next_fire_at
        .expect("next_fire_at should still be set");
    assert!(
        new_next > past,
        "next_fire_at must advance past the original due time (was {past}, now {new_next})"
    );
}

#[tokio::test]
async fn tick_skips_disabled_schedule_but_still_advances() {
    let pool = crate::common::test_pool().await;
    let (events_tx, _) = broadcast::channel::<saturn::events::SystemEvent>(64);

    let target = crate::common::create_test_agent(&pool, "target", None).await;
    let now = chrono::Utc::now().timestamp();
    let past = now - 60;
    let int_id = seed_due_schedule(
        &pool,
        "0 * * * * *",
        "should not fire",
        false,
        &target,
        past,
    )
    .await;

    let fired = scheduler::tick(
        &pool,
        &events_tx,
        &crate::common::empty_interrupt_map(),
        &saturn::config::WorkspaceConfig::default(),
    )
    .await
    .unwrap();
    assert_eq!(fired, 0, "disabled schedule should not count as fired");

    let inbox = saturn::db::get_agent_inbox(&pool, &target.id, true)
        .await
        .unwrap();
    assert!(
        inbox.iter().all(|m| !m.payload.contains("should not fire")),
        "disabled schedule must not enqueue its message"
    );

    // next_fire_at must advance so we don't busy-loop on it next tick.
    let updated = saturn::db::get_integration(&pool, &int_id)
        .await
        .unwrap()
        .unwrap();
    let new_next = updated
        .next_fire_at
        .expect("next_fire_at should still be set");
    assert!(
        new_next > past,
        "even disabled schedules must advance next_fire_at to leave the due window"
    );
}

#[tokio::test]
async fn tick_returns_zero_when_no_schedules_due() {
    let pool = crate::common::test_pool().await;
    let (events_tx, _) = broadcast::channel::<saturn::events::SystemEvent>(64);

    let fired = scheduler::tick(
        &pool,
        &events_tx,
        &crate::common::empty_interrupt_map(),
        &saturn::config::WorkspaceConfig::default(),
    )
    .await
    .unwrap();
    assert_eq!(fired, 0);
}

#[tokio::test]
async fn tick_does_not_fire_future_schedule() {
    let pool = crate::common::test_pool().await;
    let (events_tx, _) = broadcast::channel::<saturn::events::SystemEvent>(64);

    let target = crate::common::create_test_agent(&pool, "target", None).await;
    let now = chrono::Utc::now().timestamp();
    let future = now + 3600;
    let int_id = seed_due_schedule(&pool, "0 * * * * *", "later", true, &target, future).await;

    let fired = scheduler::tick(
        &pool,
        &events_tx,
        &crate::common::empty_interrupt_map(),
        &saturn::config::WorkspaceConfig::default(),
    )
    .await
    .unwrap();
    assert_eq!(fired, 0, "future schedule must not fire yet");

    let updated = saturn::db::get_integration(&pool, &int_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(updated.next_fire_at, Some(future));
    assert!(updated.last_fire_at.is_none());
}

#[tokio::test]
async fn tick_skips_orphan_schedule_without_connected_agents() {
    // Unattached schedule: must advance next_fire_at (no busy-loop), not error.
    let pool = crate::common::test_pool().await;
    let (events_tx, _) = broadcast::channel::<saturn::events::SystemEvent>(64);

    let now = chrono::Utc::now().timestamp();
    let past = now - 60;
    let config = serde_json::json!({
        "kind": "schedule",
        "cron": "0 * * * * *",
        "message": "orphan",
        "enabled": true,
    })
    .to_string();
    let int = saturn::db::create_integration(
        &pool,
        "schedule",
        "schedule",
        "orphan_sched",
        &config,
        true,
        "self_only",
        "user",
        "fake_user_id",
    )
    .await
    .unwrap();
    saturn::db::set_integration_next_fire_at(&pool, &int.id, past)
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
    assert_eq!(fired, 0);

    let updated = saturn::db::get_integration(&pool, &int.id)
        .await
        .unwrap()
        .unwrap();
    let new_next = updated
        .next_fire_at
        .expect("next_fire_at should still be set");
    assert!(
        new_next > past,
        "orphan schedule's next_fire_at must advance past the due time"
    );
}

#[tokio::test]
async fn tick_does_not_fire_to_terminated_agent() {
    let pool = crate::common::test_pool().await;
    let (events_tx, _) = broadcast::channel::<saturn::events::SystemEvent>(64);

    let target = crate::common::create_test_agent(&pool, "doomed", None).await;
    let now = chrono::Utc::now().timestamp();
    let past = now - 60;
    let int_id = seed_due_schedule(&pool, "0 * * * * *", "rip", true, &target, past).await;

    let _ = saturn::db::transition_agent_status(
        &pool,
        &target.id,
        saturn::db::AgentStatus::Idle,
        saturn::db::AgentStatus::Terminated,
    )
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
    assert_eq!(fired, 0, "terminated target should be skipped");

    let inbox = saturn::db::get_agent_inbox(&pool, &target.id, true)
        .await
        .unwrap();
    assert!(inbox.iter().all(|m| !m.payload.contains("rip")));

    // Still advances so we don't busy-loop.
    let updated = saturn::db::get_integration(&pool, &int_id)
        .await
        .unwrap()
        .unwrap();
    let new_next = updated
        .next_fire_at
        .expect("next_fire_at should still be set");
    assert!(new_next > past);
}

/// Seed a one-shot schedule due in the past, attach the target, return id.
async fn seed_due_oneshot(
    pool: &sqlx::SqlitePool,
    message: &str,
    target_agent: &saturn::db::Agent,
    fire_at: i64,
    attach: bool,
) -> String {
    let config = serde_json::json!({
        "kind": "schedule",
        "oneshot": true,
        "fire_at": fire_at,
        "message": message,
        "ephemeral": false,
    })
    .to_string();
    let int = saturn::db::create_integration(
        pool,
        "schedule",
        "schedule",
        "test_oneshot",
        &config,
        true,
        "self_only",
        "agent",
        &target_agent.id,
    )
    .await
    .unwrap();
    saturn::db::set_integration_next_fire_at(pool, &int.id, fire_at)
        .await
        .unwrap();
    if attach {
        saturn::db::create_agent_integration(pool, &target_agent.id, &int.id)
            .await
            .unwrap();
    }
    int.id
}

#[test]
fn parse_fire_spec_rejects_both_cron_and_fire_at() {
    let args = serde_json::json!({"cron": "0 * * * * *", "fire_at": 9_999_999_999i64});
    let err = parse_fire_spec(&args, 0).unwrap_err();
    assert!(err.contains("not multiple"), "got: {err}");
}

#[test]
fn parse_fire_spec_rejects_neither_cron_nor_fire_at() {
    let args = serde_json::json!({});
    let err = parse_fire_spec(&args, 0).unwrap_err();
    assert!(err.contains("`cron`"), "got: {err}");
    assert!(err.contains("`fire_at`"), "got: {err}");
    assert!(err.contains("`fire_at_local`"), "got: {err}");
}

#[test]
fn parse_fire_spec_rejects_past_fire_at() {
    let now = 1_000_000_000i64;
    let args = serde_json::json!({"fire_at": now - 1});
    let err = parse_fire_spec(&args, now).unwrap_err();
    assert!(err.contains("must be in the future"));
}

#[test]
fn parse_fire_spec_returns_recurring_for_cron() {
    let args = serde_json::json!({"cron": "0 * * * * *"});
    let spec = parse_fire_spec(&args, 0).unwrap();
    matches!(spec, FireSpec::Recurring { .. })
        .then_some(())
        .expect("expected Recurring variant");
}

#[test]
fn parse_fire_spec_returns_oneshot_for_future_fire_at() {
    let now = 1_000_000_000i64;
    let args = serde_json::json!({"fire_at": now + 60});
    match parse_fire_spec(&args, now).unwrap() {
        FireSpec::Oneshot { fire_at, local } => {
            assert_eq!(fire_at, now + 60);
            assert!(
                local.is_none(),
                "raw-fire_at path should not produce a local round-trip"
            );
        }
        _ => panic!("expected Oneshot variant"),
    }
}

/// Locks fire_at_local+timezone→UTC conversion via chrono-tz.
#[test]
fn parse_fire_spec_local_plus_timezone_resolves_to_correct_utc_epoch() {
    // 23:05 EDT = 03:05 UTC = epoch 1778036700.
    let now = 1_000_000_000i64; // far past; fire is in 2026
    let args = serde_json::json!({
        "fire_at_local": "2026-05-05 23:05",
        "timezone": "America/New_York",
    });
    match parse_fire_spec(&args, now).unwrap() {
        FireSpec::Oneshot { fire_at, local } => {
            assert_eq!(
                fire_at,
                1_778_036_700,
                "EDT local 23:05 must resolve to 03:05 UTC; got {} which is {} off",
                fire_at,
                fire_at - 1_778_036_700
            );
            assert_eq!(
                local,
                Some((
                    "2026-05-05 23:05".to_string(),
                    "America/New_York".to_string()
                )),
                "Oneshot.local must round-trip the local form for the response note"
            );
        }
        _ => panic!("expected Oneshot variant"),
    }
}

#[test]
fn parse_fire_spec_local_plus_timezone_accepts_seconds_precision() {
    let now = 1_000_000_000i64;
    let args = serde_json::json!({
        "fire_at_local": "2026-05-05 23:05:30",
        "timezone": "America/New_York",
    });
    match parse_fire_spec(&args, now).unwrap() {
        FireSpec::Oneshot { fire_at, .. } => {
            assert_eq!(fire_at, 1_778_036_730, "23:05:30 EDT = 03:05:30 UTC");
        }
        _ => panic!("expected Oneshot variant"),
    }
}

#[test]
fn parse_fire_spec_rejects_fire_at_local_without_timezone() {
    let args = serde_json::json!({"fire_at_local": "2026-05-05 23:05"});
    let err = parse_fire_spec(&args, 0).unwrap_err();
    assert!(
        err.contains("`timezone` is required"),
        "error must clearly say timezone is required; got: {err}"
    );
}

#[test]
fn parse_fire_spec_rejects_timezone_without_fire_at_local() {
    let args = serde_json::json!({"timezone": "America/New_York"});
    let err = parse_fire_spec(&args, 0).unwrap_err();
    assert!(
        err.contains("`fire_at_local` is required"),
        "error must clearly say fire_at_local is required; got: {err}"
    );
}

#[test]
fn parse_fire_spec_rejects_local_combined_with_fire_at_or_cron() {
    // Three modes — no two can coexist.
    let local_plus_fire_at = serde_json::json!({
        "fire_at_local": "2026-05-05 23:05",
        "timezone": "America/New_York",
        "fire_at": 9_999_999_999i64,
    });
    assert!(
        parse_fire_spec(&local_plus_fire_at, 0)
            .unwrap_err()
            .contains("not multiple"),
        "local + fire_at must reject"
    );
    let local_plus_cron = serde_json::json!({
        "fire_at_local": "2026-05-05 23:05",
        "timezone": "America/New_York",
        "cron": "0 * * * * *",
    });
    assert!(
        parse_fire_spec(&local_plus_cron, 0)
            .unwrap_err()
            .contains("not multiple"),
        "local + cron must reject"
    );
}

#[test]
fn parse_fire_spec_rejects_invalid_iana_zone() {
    let args = serde_json::json!({
        "fire_at_local": "2026-05-05 23:05",
        "timezone": "EDT", // abbreviation, not IANA
    });
    let err = parse_fire_spec(&args, 0).unwrap_err();
    assert!(err.contains("EDT"), "error must name the bad value: {err}");
    assert!(
        err.contains("IANA") || err.contains("Abbreviations"),
        "error must steer toward IANA names: {err}"
    );
}

#[test]
fn parse_fire_spec_rejects_unparseable_local_datetime() {
    let args = serde_json::json!({
        "fire_at_local": "tomorrow at 11pm", // natural-language, not parseable
        "timezone": "America/New_York",
    });
    let err = parse_fire_spec(&args, 0).unwrap_err();
    assert!(
        err.contains("YYYY-MM-DD"),
        "error must name the expected format: {err}"
    );
}

#[test]
fn parse_fire_spec_rejects_dst_spring_forward_gap() {
    // 2026-03-08 02:30 America/New_York doesn't exist (spring-forward gap);
    // chrono-tz returns LocalResult::None.
    let now = 1_000_000_000i64;
    let args = serde_json::json!({
        "fire_at_local": "2026-03-08 02:30",
        "timezone": "America/New_York",
    });
    let err = parse_fire_spec(&args, now).unwrap_err();
    assert!(
        err.contains("does not exist"),
        "DST-gap error must say the time doesn't exist; got: {err}"
    );
}

#[test]
fn parse_fire_spec_rejects_dst_fall_back_ambiguous() {
    // 2026-11-01 01:30 America/New_York happens twice (fall-back ambiguity);
    // chrono-tz returns LocalResult::Ambiguous.
    let now = 1_000_000_000i64;
    let args = serde_json::json!({
        "fire_at_local": "2026-11-01 01:30",
        "timezone": "America/New_York",
    });
    let err = parse_fire_spec(&args, now).unwrap_err();
    assert!(
        err.contains("ambiguous"),
        "DST fall-back error must say the time is ambiguous; got: {err}"
    );
}

#[test]
fn parse_fire_spec_rejects_past_fire_at_local() {
    // 1980 is safely past even on odd CI clocks; resolves to a past UTC epoch
    // via chrono-tz, then the same future-required check rejects it.
    let now = chrono::Utc::now().timestamp();
    let args = serde_json::json!({
        "fire_at_local": "1980-01-01 12:00",
        "timezone": "America/New_York",
    });
    let err = parse_fire_spec(&args, now).unwrap_err();
    assert!(
        err.contains("not in the future"),
        "past local time must reject with 'not in the future'; got: {err}"
    );
}

#[test]
fn parse_fire_spec_local_works_for_multiple_zones() {
    // Spot-checks multiple zones; epoch computed dynamically, not hardcoded.
    use chrono::{DateTime, NaiveDate, Utc};
    let now = 1_000_000_000i64;
    // Jan 2027 reference avoids DST surprises across all tested zones.
    let utc_noon: DateTime<Utc> = NaiveDate::from_ymd_opt(2027, 1, 15)
        .unwrap()
        .and_hms_opt(12, 0, 0)
        .unwrap()
        .and_utc();
    let utc_epoch = utc_noon.timestamp();

    // (zone, winter UTC-offset-seconds) pairs; local noon in zone Z maps to
    // UTC epoch = utc_noon_epoch - offset_secs.
    let cases = [
        ("UTC", 0i64),
        ("America/Los_Angeles", -8 * 3600), // PST in January
        ("Europe/London", 0),               // GMT in January
        ("Asia/Tokyo", 9 * 3600),           // JST year-round
    ];
    for (tz, offset_secs) in cases {
        let args = serde_json::json!({
            "fire_at_local": "2027-01-15 12:00",
            "timezone": tz,
        });
        let expected = utc_epoch - offset_secs;
        match parse_fire_spec(&args, now).unwrap() {
            FireSpec::Oneshot { fire_at, .. } => {
                assert_eq!(
                    fire_at, expected,
                    "{}: 2027-01-15 12:00 local must resolve to epoch {} (offset {}s)",
                    tz, expected, offset_secs
                );
            }
            _ => panic!("expected Oneshot variant for {}", tz),
        }
    }
}

#[tokio::test]
async fn tick_fires_oneshot_and_deletes_row() {
    let pool = crate::common::test_pool().await;
    let (events_tx, mut events_rx) = broadcast::channel::<saturn::events::SystemEvent>(64);

    let target = crate::common::create_test_agent(&pool, "target", None).await;
    let now = chrono::Utc::now().timestamp();
    let int_id = seed_due_oneshot(&pool, "fire-once", &target, now - 1, true).await;

    let fired = scheduler::tick(
        &pool,
        &events_tx,
        &crate::common::empty_interrupt_map(),
        &saturn::config::WorkspaceConfig::default(),
    )
    .await
    .unwrap();
    assert_eq!(fired, 1);

    let inbox = saturn::db::get_agent_inbox(&pool, &target.id, true)
        .await
        .unwrap();
    assert!(inbox.iter().any(|m| m.payload.contains("fire-once")));

    // Integration row is gone (no advance, no second tick risk).
    assert!(
        saturn::db::get_integration(&pool, &int_id)
            .await
            .unwrap()
            .is_none(),
        "one-shot row must be deleted after firing"
    );
    // Cascade: agent_integrations row also gone.
    let still_attached = saturn::db::get_agents_for_integration(&pool, &int_id)
        .await
        .unwrap();
    assert!(still_attached.is_empty());
    assert!(
        std::iter::from_fn(|| events_rx.try_recv().ok()).any(|event| matches!(
            event,
            saturn::events::SystemEvent::IntegrationDeleted {
                id,
                agent_id,
                by: saturn::events::IntegrationActor::System,
                ..
            } if id == int_id && agent_id == target.id
        ))
    );
}

#[tokio::test]
async fn tick_orphan_oneshot_deletes_without_firing() {
    let pool = crate::common::test_pool().await;
    let (events_tx, _) = broadcast::channel::<saturn::events::SystemEvent>(64);

    let target = crate::common::create_test_agent(&pool, "target", None).await;
    let now = chrono::Utc::now().timestamp();
    // attach=false → orphan
    let int_id = seed_due_oneshot(&pool, "orphan", &target, now - 1, false).await;

    let fired = scheduler::tick(
        &pool,
        &events_tx,
        &crate::common::empty_interrupt_map(),
        &saturn::config::WorkspaceConfig::default(),
    )
    .await
    .unwrap();
    assert_eq!(fired, 0);

    let inbox = saturn::db::get_agent_inbox(&pool, &target.id, true)
        .await
        .unwrap();
    assert!(inbox.iter().all(|m| !m.payload.contains("orphan")));
    assert!(
        saturn::db::get_integration(&pool, &int_id)
            .await
            .unwrap()
            .is_none(),
        "orphan one-shot must still be deleted to prevent busy-loop"
    );
}

#[tokio::test]
async fn restart_survival_seeded_schedule_fires_on_first_tick() {
    // Simulates restart: nothing in memory; just a row in the DB. tick()
    // alone is enough to make it fire.
    let pool = crate::common::test_pool().await;
    let (events_tx, _) = broadcast::channel::<saturn::events::SystemEvent>(64);

    let target = crate::common::create_test_agent(&pool, "survivor", None).await;
    let now = chrono::Utc::now().timestamp();
    let past = now - 1;
    let _int_id = seed_due_schedule(&pool, "0 * * * * *", "still here", true, &target, past).await;

    let fired = scheduler::tick(
        &pool,
        &events_tx,
        &crate::common::empty_interrupt_map(),
        &saturn::config::WorkspaceConfig::default(),
    )
    .await
    .unwrap();
    assert_eq!(
        fired, 1,
        "DB-only state should be enough to fire on first tick"
    );

    let inbox = saturn::db::get_agent_inbox(&pool, &target.id, true)
        .await
        .unwrap();
    assert!(inbox.iter().any(|m| m.payload.contains("still here")));
}

/// Schedule fires must (a) create Priority messages (routed ahead of
/// regular inbox traffic) and (b) signal the recipient's InterruptMap so a
/// mid-turn execution breaks early — closing 09:00-due-fires-late tail latency.
#[tokio::test]
async fn schedule_fire_creates_priority_message_and_signals_interrupt() {
    let pool = crate::common::test_pool().await;
    let (events_tx, _events_rx) = broadcast::channel::<saturn::events::SystemEvent>(64);

    let target = crate::common::create_test_agent(&pool, "busy_target", None).await;
    let now = chrono::Utc::now().timestamp();
    let _int_id = seed_due_schedule(&pool, "0 * * * * *", "wake up", true, &target, now - 60).await;

    // Mirrors dispatcher's mid-execution state: a watch::Sender keyed by
    // agent id, so the scheduler has something to signal.
    let interrupt_map: saturn::InterruptMap =
        std::sync::Arc::new(std::sync::Mutex::new(std::collections::HashMap::new()));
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

    // (a) the trigger message lands as an urgent System message.
    let inbox = saturn::db::get_agent_inbox(&pool, &target.id, true)
        .await
        .unwrap();
    let trigger = inbox
        .iter()
        .find(|m| m.payload.contains("wake up"))
        .expect("trigger message should land in inbox");
    assert_eq!(trigger.msg_type, saturn::db::MessageType::System);
    assert_eq!(
        trigger.urgency,
        saturn::db::Urgency::Priority,
        "schedule fires must be urgent — normal urgency wouldn't interrupt an executing target"
    );

    // (b) interrupt watch fired PriorityMessage; changed() resolves once
    // send() flips the value from the registered initial None.
    let changed = tokio::time::timeout(std::time::Duration::from_millis(200), rx.changed()).await;
    assert!(
        changed.is_ok(),
        "scheduler::tick should have signaled the interrupt channel for the executing target"
    );
    assert_eq!(
        *rx.borrow(),
        Some(saturn::interrupt::InterruptCause::PriorityMessage),
        "schedule fires must signal PriorityMessage cause"
    );
}

/// Schedules on terminated agents are skipped silently: no message, no
/// interrupt signal, no panic on the missing InterruptMap entry.
#[tokio::test]
async fn schedule_fire_skips_terminated_targets_cleanly() {
    let pool = crate::common::test_pool().await;
    let (events_tx, _events_rx) = broadcast::channel::<saturn::events::SystemEvent>(64);

    let target = crate::common::create_test_agent(&pool, "doomed", None).await;
    // transition_agent_status returns false if no rows changed; assert it so
    // a future schema/seed change can't silently leave the agent Idle here.
    let transitioned = saturn::db::transition_agent_status(
        &pool,
        &target.id,
        saturn::db::AgentStatus::Idle,
        saturn::db::AgentStatus::Terminated,
    )
    .await
    .unwrap();
    assert!(
        transitioned,
        "Idle → Terminated transition must affect one row"
    );

    let now = chrono::Utc::now().timestamp();
    let _int_id = seed_due_schedule(&pool, "0 * * * * *", "ignored", true, &target, now - 60).await;

    // Empty interrupt map — signal helper must no-op for the terminated agent.
    let interrupt_map = crate::common::empty_interrupt_map();
    let _ = scheduler::tick(
        &pool,
        &events_tx,
        &interrupt_map,
        &saturn::config::WorkspaceConfig::default(),
    )
    .await
    .unwrap();

    let inbox = saturn::db::get_agent_inbox(&pool, &target.id, true)
        .await
        .unwrap();
    assert!(
        !inbox.iter().any(|m| m.payload.contains("ignored")),
        "terminated targets must not receive schedule fires"
    );
}
