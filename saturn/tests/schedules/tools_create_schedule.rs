//! Tests for Stream 4b — `create_schedule` agent tool + the persistent
//! scheduler tick that drives it.
//!
//! The tool's `exec()` requires a full `ToolContext`, which is heavy to
//! construct in tests. The interesting behaviour is the scheduler tick path:
//! given a schedule integration with `next_fire_at <= now`, it must
//! enqueue messages, advance the timestamps, and emit `TriggerFired`.
//! Tests seed the row via DB ops the same way the tool would, then exercise
//! `scheduler::tick` directly — same observable behaviour, no LLM needed.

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

/// Guard against future refactors silently weakening the framing guidance.
/// The recipient sees `message` verbatim with no Saturn-side preamble; if the
/// description stops naming that, agents start passing one-word labels.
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

/// Seed a schedule integration with the given `next_fire_at` already
/// elapsed, attach the target agent, and return (integration_id, target_id).
async fn seed_due_schedule(
    pool: &sqlx::SqlitePool,
    cron: &str,
    message: &str,
    enabled: bool,
    target_agent: &saturn::db::Agent,
    next_fire_at: i64,
) -> String {
    // Persistent path: existing tests assert Priority message + interrupt signal.
    // The runtime default flipped to ephemeral with the ephemeral-schedules
    // commit, so this helper pins ephemeral:false to keep exercising the
    // persistent path. Ephemeral-path tests use their own helper in
    // tests/ephemeral_schedules.rs.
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
    // Past timestamp so the schedule is due immediately.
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

    // 1. A message landed in the target's inbox, sender = System.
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

    // 2. TriggerFired event was emitted with the right shape.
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

    // 3. last_fire_at and next_fire_at advanced.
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

    // No message should have landed.
    let inbox = saturn::db::get_agent_inbox(&pool, &target.id, true)
        .await
        .unwrap();
    assert!(
        inbox.iter().all(|m| !m.payload.contains("should not fire")),
        "disabled schedule must not enqueue its message"
    );

    // next_fire_at should have advanced so we don't busy-loop on it next tick.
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

    // No schedules at all.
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

    // next_fire_at unchanged.
    let updated = saturn::db::get_integration(&pool, &int_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(updated.next_fire_at, Some(future));
    assert!(updated.last_fire_at.is_none());
}

#[tokio::test]
async fn tick_skips_orphan_schedule_without_connected_agents() {
    // A schedule that exists but isn't attached to any agent: tick must
    // advance next_fire_at (so it doesn't busy-loop) and not error.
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

    // Terminate the target.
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

    // No message landed.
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

/// Regression guard for the LLM timezone-arithmetic bug observed
/// 2026-05-05: agent calling `get_timezone(user)` saw
/// `utc_offset_minutes: -240` (EDT) but still computed `fire_at` 3
/// hours late by applying a UTC-7 offset. The new
/// `fire_at_local`+`timezone` path eliminates the LLM-arithmetic step:
/// Saturn converts via `chrono-tz`'s bundled IANA tzdata. This test pins
/// the conversion against the actual bug-reproducer scenario.
#[test]
fn parse_fire_spec_local_plus_timezone_resolves_to_correct_utc_epoch() {
    // 2026-05-05 23:05:00 in America/New_York (EDT, UTC-4) is
    // 2026-05-06 03:05:00 UTC = epoch 1778036700. The bug's wrong
    // answer (epoch 1778047500) decodes to UTC-7 instead — locking
    // this test value catches the same arithmetic mistake on Saturn's
    // side.
    let now = 1_000_000_000i64; // far past, doesn't matter — fire is in 2026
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
    // 2026-03-08 02:30 in America/New_York doesn't exist — clocks skip
    // from 02:00 EST straight to 03:00 EDT on the second Sunday in
    // March. `chrono-tz` returns LocalResult::None.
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
    // 2026-11-01 01:30 in America/New_York happens twice — clocks fall
    // back from 02:00 EDT to 01:00 EST on the first Sunday in November.
    // `chrono-tz` returns LocalResult::Ambiguous.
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
    // Local time well in the past — we use 1980 to be safe even on
    // exotic CI clocks. Resolves to a past UTC epoch via chrono-tz, then
    // the same future-required check that protects raw `fire_at` rejects.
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
    // Spot-check a few zones to confirm the conversion isn't
    // hard-coded to America/New_York. We compute the expected epoch
    // dynamically via chrono::DateTime + offset arithmetic instead of
    // hand-coding values — that catches conversion bugs without
    // requiring the test author to do epoch math the LLM was bad at.
    use chrono::{DateTime, NaiveDate, Utc};
    let now = 1_000_000_000i64;
    // 2027-01-15 12:00 UTC as the reference point. January = no DST
    // surprises for any of the zones we test.
    let utc_noon: DateTime<Utc> = NaiveDate::from_ymd_opt(2027, 1, 15)
        .unwrap()
        .and_hms_opt(12, 0, 0)
        .unwrap()
        .and_utc();
    let utc_epoch = utc_noon.timestamp();

    // Cases: (zone, offset-in-seconds-from-UTC for that zone in winter).
    // Local 12:00 in zone Z corresponds to UTC (12:00 - offset). Epoch:
    //   utc_epoch_for_local_noon = utc_epoch_for_real_noon - offset_secs.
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
    let (events_tx, _) = broadcast::channel::<saturn::events::SystemEvent>(64);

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

    // Message landed in target's inbox.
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

/// Schedule fires must (a) create `MessageType::Priority` messages so the
/// next-message query routes them ahead of regular inbox traffic, and (b)
/// signal the recipient's `InterruptMap` watch so a currently-executing turn
/// breaks early at the next interrupt-check point. Together these close the
/// "schedule due at 09:00 lands at 09:00:X where X = remainder of current
/// turn" tail-latency pain.
#[tokio::test]
async fn schedule_fire_creates_priority_message_and_signals_interrupt() {
    let pool = crate::common::test_pool().await;
    let (events_tx, _events_rx) = broadcast::channel::<saturn::events::SystemEvent>(64);

    let target = crate::common::create_test_agent(&pool, "busy_target", None).await;
    let now = chrono::Utc::now().timestamp();
    let _int_id = seed_due_schedule(&pool, "0 * * * * *", "wake up", true, &target, now - 60).await;

    // Simulate the agent being mid-execution: the dispatcher would have
    // inserted a watch::Sender keyed by the agent id. Mirror that here so
    // the scheduler has something to signal.
    let interrupt_map: saturn::InterruptMap =
        std::sync::Arc::new(std::sync::Mutex::new(std::collections::HashMap::new()));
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

    // (a) the trigger message lands with msg_type=Priority — not System.
    let inbox = saturn::db::get_agent_inbox(&pool, &target.id, true)
        .await
        .unwrap();
    let trigger = inbox
        .iter()
        .find(|m| m.payload.contains("wake up"))
        .expect("trigger message should land in inbox");
    assert_eq!(
        trigger.msg_type,
        saturn::db::MessageType::Priority,
        "schedule fires must produce Priority (not System) — the latter wouldn't interrupt an executing target"
    );

    // (b) the interrupt watch fired with PriorityMessage cause. `changed()`
    // resolves when send() flips the value; we registered with initial None and
    // the scheduler sends Some(PriorityMessage).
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

/// Schedules attached to terminated agents should be silently skipped: no
/// message enqueued, no interrupt signal wasted, no panic on the missing
/// `InterruptMap` entry. Locks the pre-existing skip-terminated behavior
/// against the new interrupt-signaling code path.
#[tokio::test]
async fn schedule_fire_skips_terminated_targets_cleanly() {
    let pool = crate::common::test_pool().await;
    let (events_tx, _events_rx) = broadcast::channel::<saturn::events::SystemEvent>(64);

    let target = crate::common::create_test_agent(&pool, "doomed", None).await;
    // Terminate the agent before the schedule fires. `transition_agent_status`
    // returns `Result<bool>` where false = no rows affected (transition didn't
    // apply); assert the bool so a future schema/seed-state change doesn't
    // silently leave the agent in Idle and let the test proceed against the
    // wrong precondition.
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

    // Empty interrupt map — would not have a sender for a terminated agent
    // anyway. The signal helper must silently no-op in that case.
    let interrupt_map = crate::common::empty_interrupt_map();
    let _ = scheduler::tick(
        &pool,
        &events_tx,
        &interrupt_map,
        &saturn::config::WorkspaceConfig::default(),
    )
    .await
    .unwrap();

    // No message landed (the scheduler skipped the terminated target).
    let inbox = saturn::db::get_agent_inbox(&pool, &target.id, true)
        .await
        .unwrap();
    assert!(
        !inbox.iter().any(|m| m.payload.contains("ignored")),
        "terminated targets must not receive schedule fires"
    );
}
