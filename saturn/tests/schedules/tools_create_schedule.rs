//! `create_schedule` primitives: `parse_fire_spec` and the persistent
//! (`ephemeral: false`) fire path of `scheduler::tick`, seeded via DB ops.

use crate::common::{create_test_agent, drain, test_pool};
use crate::support::{
    every_minute, inbox, integration, now, seed, seed_due, terminated, tick, tick_with,
    watch_interrupt,
};
use saturn::db::{self, MessageSender, MessageType, Urgency};
use saturn::events::{IntegrationActor, SystemEvent};
use saturn::interrupt::InterruptCause;
use saturn::tools::create_schedule::{parse_fire_spec, FireSpec};
use serde_json::{json, Value};
use tokio::sync::broadcast;

fn description(tool: &str) -> String {
    let defs = saturn::tools::get_tool_definitions();
    let def = defs
        .iter()
        .find(|t| t.name.as_str() == tool)
        .unwrap_or_else(|| panic!("{tool} must be registered"));
    def.description.clone().unwrap_or_default()
}

/// The recipient sees `message` verbatim with no preamble; if the
/// descriptions stop saying so, agents start passing one-word labels.
#[test]
fn schedule_tool_descriptions() {
    let create = description("create_schedule");
    for needle in ["entire prompt", "preamble"] {
        assert!(
            create.contains(needle),
            "create_schedule lacks {needle:?}: {create}"
        );
    }
    assert!(
        create.contains("`ephemeral: true`") || create.contains("ephemeral: true"),
        "description must name the ephemeral:true default: {create}"
    );
    assert!(
        create.contains("ephemeral: false") || create.contains("`ephemeral: false`"),
        "description must mention the false opt-out: {create}"
    );
    assert!(
        create.contains("permanent history") || create.contains("history is untouched"),
        "description must explain that target's history is untouched: {create}"
    );
    let update = description("update_schedule");
    assert!(
        update.contains("entire prompt"),
        "update_schedule: {update}"
    );
    description("list_schedules");
    description("delete_schedule");
}

fn oneshot(message: &str, fire_at: i64) -> Value {
    json!({
        "kind": "schedule",
        "oneshot": true,
        "fire_at": fire_at,
        "message": message,
        "ephemeral": false,
    })
}

/// A fire from DB state alone (as after a restart): tagged System/Priority
/// message, interrupt, `TriggerFired` + `MessageSent`, advanced next fire.
#[tokio::test]
async fn tick_fires_due_schedule() {
    let pool = test_pool().await;
    let (events_tx, mut events_rx) = broadcast::channel(64);
    let interrupts = Default::default();
    let target = create_test_agent(&pool, "target", None).await;
    let past = now() - 60;
    let id = seed_due(&pool, every_minute("good morning", false), &target.id, past).await;
    let interrupt = watch_interrupt(&interrupts, &target.id);

    assert_eq!(tick_with(&pool, &events_tx, &interrupts).await, 1);

    let target_inbox = inbox(&pool, &target.id).await;
    let trigger = target_inbox
        .iter()
        .find(|m| matches!(m.sender, MessageSender::System))
        .expect("system-sent trigger message should be in inbox");
    assert!(trigger.payload.contains("good morning"));
    assert!(
        trigger
            .payload
            .contains(&format!("[trigger:schedule:{id}]")),
        "payload should be tagged with the trigger source: {}",
        trigger.payload
    );
    assert_eq!(trigger.msg_type, MessageType::System);
    assert_eq!(
        trigger.urgency,
        Urgency::Priority,
        "normal urgency wouldn't interrupt an executing target"
    );
    assert!(
        interrupt.has_changed().unwrap(),
        "tick must signal the executing target"
    );
    assert_eq!(*interrupt.borrow(), Some(InterruptCause::PriorityMessage));

    let events = drain(&mut events_rx);
    assert!(
        events.iter().any(|e| matches!(
            e,
            SystemEvent::TriggerFired { integration_id, agent_id, kind, .. }
                if *integration_id == id && *agent_id == target.id && kind == "schedule"
        )),
        "TriggerFired event should be emitted"
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, SystemEvent::MessageSent { to, .. } if *to == target.id)),
        "MessageSent event for the trigger should be emitted"
    );

    let updated = integration(&pool, &id).await.unwrap();
    assert!(updated.last_fire_at.is_some(), "last_fire_at should be set");
    assert!(
        updated.next_fire_at.unwrap() > past,
        "next_fire_at must advance past the original due time"
    );
}

/// Skipped fires still advance `next_fire_at` so the next tick cannot busy-loop.
#[tokio::test]
async fn tick_skips_but_advances_disabled_orphan_and_terminated() {
    let pool = test_pool().await;
    let past = now() - 60;
    let live = create_test_agent(&pool, "target", None).await;
    let doomed = terminated(&pool, "doomed").await;
    let mut disabled = every_minute("should not fire", false);
    disabled["enabled"] = json!(false);
    let orphan = json!({
        "kind": "schedule",
        "cron": "0 * * * * *",
        "message": "orphan",
        "enabled": true,
    });
    let cases = [
        ("disabled", disabled, &live.id, true),
        ("orphan", orphan, &live.id, false),
        (
            "terminated target",
            every_minute("rip", false),
            &doomed.id,
            true,
        ),
    ];
    for (why, config, target, attached) in cases {
        let message = config["message"].as_str().unwrap().to_string();
        let attach = if attached {
            vec![target.as_str()]
        } else {
            vec![]
        };
        let id = seed(&pool, "schedule", config, target, &attach, Some(past)).await;

        assert_eq!(tick(&pool).await, 0, "{why}: must not count as fired");

        let target_inbox = inbox(&pool, target).await;
        assert!(
            target_inbox.iter().all(|m| !m.payload.contains(&message)),
            "{why}: must not enqueue its message"
        );
        let next = integration(&pool, &id).await.unwrap().next_fire_at;
        assert!(next.unwrap() > past, "{why}: next_fire_at must advance");
    }
}

#[tokio::test]
async fn tick_does_not_fire_future_schedule() {
    let pool = test_pool().await;
    assert_eq!(tick(&pool).await, 0, "nothing seeded, nothing due");

    let target = create_test_agent(&pool, "target", None).await;
    let future = now() + 3600;
    let id = seed_due(&pool, every_minute("later", false), &target.id, future).await;

    assert_eq!(tick(&pool).await, 0, "future schedule must not fire yet");
    let updated = integration(&pool, &id).await.unwrap();
    assert_eq!(updated.next_fire_at, Some(future));
    assert!(updated.last_fire_at.is_none());
}

#[tokio::test]
async fn tick_fires_oneshot_and_deletes_row() {
    let pool = test_pool().await;
    let (events_tx, mut events_rx) = broadcast::channel(64);
    let target = create_test_agent(&pool, "target", None).await;
    let fire_at = now() - 1;
    let id = seed_due(&pool, oneshot("fire-once", fire_at), &target.id, fire_at).await;

    assert_eq!(tick_with(&pool, &events_tx, &Default::default()).await, 1);

    let target_inbox = inbox(&pool, &target.id).await;
    assert!(target_inbox.iter().any(|m| m.payload.contains("fire-once")));
    assert!(
        integration(&pool, &id).await.is_none(),
        "one-shot row must be deleted after firing"
    );
    let still_attached = db::get_agents_for_integration(&pool, &id).await.unwrap();
    assert!(still_attached.is_empty());
    assert!(drain(&mut events_rx).iter().any(|event| matches!(
        event,
        SystemEvent::IntegrationDeleted { id: deleted, agent_id, by: IntegrationActor::System, .. }
            if *deleted == id && *agent_id == target.id
    )));
}

#[tokio::test]
async fn tick_orphan_oneshot_deletes_without_firing() {
    let pool = test_pool().await;
    let target = create_test_agent(&pool, "target", None).await;
    let fire_at = now() - 1;
    let config = oneshot("orphan", fire_at);
    let id = seed(&pool, "schedule", config, &target.id, &[], Some(fire_at)).await;

    assert_eq!(tick(&pool).await, 0);

    let target_inbox = inbox(&pool, &target.id).await;
    assert!(target_inbox.iter().all(|m| !m.payload.contains("orphan")));
    assert!(
        integration(&pool, &id).await.is_none(),
        "orphan one-shot must still be deleted to prevent busy-loop"
    );
}

#[test]
fn parse_fire_spec_rejects() {
    const NY: &str = "America/New_York";
    let cases: [(&str, Value, i64, &[&str]); 11] = [
        (
            "cron and fire_at",
            json!({"cron": "0 * * * * *", "fire_at": 9_999_999_999i64}),
            0,
            &["not multiple"],
        ),
        (
            "no mode",
            json!({}),
            0,
            &["`cron`", "`fire_at`", "`fire_at_local`"],
        ),
        (
            "past fire_at",
            json!({"fire_at": 999_999_999}),
            1_000_000_000,
            &["must be in the future"],
        ),
        (
            "local without timezone",
            json!({"fire_at_local": "2026-05-05 23:05"}),
            0,
            &["`timezone` is required"],
        ),
        (
            "timezone without local",
            json!({"timezone": NY}),
            0,
            &["`fire_at_local` is required"],
        ),
        (
            "local and fire_at",
            json!({"fire_at_local": "2026-05-05 23:05", "timezone": NY, "fire_at": 9_999_999_999i64}),
            0,
            &["not multiple"],
        ),
        (
            "local and cron",
            json!({"fire_at_local": "2026-05-05 23:05", "timezone": NY, "cron": "0 * * * * *"}),
            0,
            &["not multiple"],
        ),
        (
            "natural-language local time",
            json!({"fire_at_local": "tomorrow at 11pm", "timezone": NY}),
            0,
            &["YYYY-MM-DD"],
        ),
        (
            "spring-forward gap",
            json!({"fire_at_local": "2026-03-08 02:30", "timezone": NY}),
            1_000_000_000,
            &["does not exist"],
        ),
        (
            "fall-back ambiguity",
            json!({"fire_at_local": "2026-11-01 01:30", "timezone": NY}),
            1_000_000_000,
            &["ambiguous"],
        ),
        (
            "past local time",
            json!({"fire_at_local": "1980-01-01 12:00", "timezone": NY}),
            now(),
            &["not in the future"],
        ),
    ];
    for (why, args, now, needles) in cases {
        let err = parse_fire_spec(&args, now).unwrap_err();
        for needle in needles {
            assert!(err.contains(needle), "{why}: expected {needle:?} in {err}");
        }
    }

    let abbreviation = json!({"fire_at_local": "2026-05-05 23:05", "timezone": "EDT"});
    let err = parse_fire_spec(&abbreviation, 0).unwrap_err();
    assert!(err.contains("EDT"), "error must name the bad value: {err}");
    assert!(
        err.contains("IANA") || err.contains("Abbreviations"),
        "error must steer toward IANA names: {err}"
    );
}

#[test]
fn parse_fire_spec_accepts() {
    let cron = parse_fire_spec(&json!({"cron": "0 * * * * *"}), 0).unwrap();
    assert!(matches!(cron, FireSpec::Recurring { .. }), "{cron:?}");

    let now = 1_000_000_000i64;
    // Local noon on a January day, clear of DST in every zone below.
    let jan_noon_utc = chrono::NaiveDate::from_ymd_opt(2027, 1, 15)
        .unwrap()
        .and_hms_opt(12, 0, 0)
        .unwrap()
        .and_utc()
        .timestamp();
    let local = |at: &str, tz: &str| Some((at.to_string(), tz.to_string()));
    let cases = [
        (json!({"fire_at": now + 60}), now + 60, None),
        (
            json!({"fire_at_local": "2026-05-05 23:05", "timezone": "America/New_York"}),
            1_778_036_700,
            local("2026-05-05 23:05", "America/New_York"),
        ),
        (
            json!({"fire_at_local": "2026-05-05 23:05:30", "timezone": "America/New_York"}),
            1_778_036_730,
            local("2026-05-05 23:05:30", "America/New_York"),
        ),
        (
            json!({"fire_at_local": "2027-01-15 12:00", "timezone": "UTC"}),
            jan_noon_utc,
            local("2027-01-15 12:00", "UTC"),
        ),
        (
            json!({"fire_at_local": "2027-01-15 12:00", "timezone": "America/Los_Angeles"}),
            jan_noon_utc + 8 * 3600,
            local("2027-01-15 12:00", "America/Los_Angeles"),
        ),
        (
            json!({"fire_at_local": "2027-01-15 12:00", "timezone": "Europe/London"}),
            jan_noon_utc,
            local("2027-01-15 12:00", "Europe/London"),
        ),
        (
            json!({"fire_at_local": "2027-01-15 12:00", "timezone": "Asia/Tokyo"}),
            jan_noon_utc - 9 * 3600,
            local("2027-01-15 12:00", "Asia/Tokyo"),
        ),
    ];
    for (args, fire_at, local) in cases {
        assert_eq!(
            parse_fire_spec(&args, now).unwrap(),
            FireSpec::Oneshot { fire_at, local },
            "{args}"
        );
    }
}
