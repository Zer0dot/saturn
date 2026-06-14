//! Tests for schedule CRUD agent tools — `list_schedules`, `update_schedule`,
//! `delete_schedule` (Stream 4b CRUD follow-on).
//!
//! As with the Stream 4a/4b tool tests, we exercise the underlying primitives
//! (DB ops + auth helper + scheduler) rather than constructing a full
//! `ToolContext`. The tool exec is a thin wrapper around these.

use saturn::db::{self, DetachOutcome};
use saturn::tools::integration_auth::{
    integration_target_for_event, require_integration_owner_or_attached,
};
use saturn::tools::update_schedule::is_oneshot_schedule;

/// Seed a schedule integration and attach `target` to it. Returns the
/// integration ID. `creator_agent_id` becomes `created_by_id`.
async fn seed_schedule(
    pool: &sqlx::SqlitePool,
    creator_agent_id: &str,
    target_agent: &db::Agent,
    cron: &str,
    message: &str,
) -> String {
    let config = serde_json::json!({
        "kind": "schedule",
        "cron": cron,
        "message": message,
        "enabled": true,
    })
    .to_string();
    let int = db::create_integration(
        pool,
        "schedule",
        "schedule",
        "test_schedule",
        &config,
        true,
        "self_only",
        "agent",
        creator_agent_id,
    )
    .await
    .unwrap();
    db::create_agent_integration(pool, &target_agent.id, &int.id)
        .await
        .unwrap();
    int.id
}

#[test]
fn crud_tools_are_registered() {
    let names = saturn::tools::builtin_tool_names();
    for n in ["list_schedules", "update_schedule", "delete_schedule"] {
        assert!(
            names.contains(&n),
            "{} must appear in builtin_tool_names()",
            n
        );
    }
    let defs = saturn::tools::get_tool_definitions();
    for n in ["list_schedules", "update_schedule", "delete_schedule"] {
        assert!(
            defs.iter().any(|t| t.name.as_str() == n),
            "{} must appear in get_tool_definitions()",
            n
        );
    }
}

#[tokio::test]
async fn list_returns_creator_and_target_schedules() {
    let pool = crate::common::test_pool().await;
    let alice = crate::common::create_test_agent(&pool, "alice", None).await;
    let bob = crate::common::create_test_agent(&pool, "bob", None).await;

    // alice creates a schedule targeting herself
    let alice_self = seed_schedule(&pool, &alice.id, &alice, "0 0 9 * * *", "morning").await;
    // bob creates a schedule targeting alice
    let bob_for_alice = seed_schedule(&pool, &bob.id, &alice, "0 0 17 * * *", "evening").await;
    // bob creates a schedule targeting bob (alice should NOT see this)
    let bob_self = seed_schedule(&pool, &bob.id, &bob, "0 0 12 * * *", "lunch").await;

    let visible = db::list_integrations_of_kind_visible_to_agent(&pool, "schedule", &alice.id)
        .await
        .unwrap();
    let visible_ids: Vec<&str> = visible.iter().map(|s| s.id.as_str()).collect();
    assert!(visible_ids.contains(&alice_self.as_str()));
    assert!(visible_ids.contains(&bob_for_alice.as_str()));
    assert!(
        !visible_ids.contains(&bob_self.as_str()),
        "alice should not see bob's self-targeted schedule"
    );
}

#[tokio::test]
async fn auth_allows_creator_and_attached_rejects_others() {
    let pool = crate::common::test_pool().await;
    let alice = crate::common::create_test_agent(&pool, "alice", None).await;
    let bob = crate::common::create_test_agent(&pool, "bob", None).await;
    let charlie = crate::common::create_test_agent(&pool, "charlie", None).await;

    // alice creates the schedule, bob is the target. charlie is uninvolved.
    let int_id = seed_schedule(&pool, &alice.id, &bob, "0 * * * * *", "ping").await;
    let int = db::get_integration(&pool, &int_id).await.unwrap().unwrap();

    // Creator: allowed
    assert!(
        require_integration_owner_or_attached(&pool, &alice.id, &int)
            .await
            .is_ok()
    );
    // Attached target: allowed
    assert!(require_integration_owner_or_attached(&pool, &bob.id, &int)
        .await
        .is_ok());
    // Uninvolved: denied
    let err = require_integration_owner_or_attached(&pool, &charlie.id, &int)
        .await
        .unwrap_err();
    assert!(err.contains("not authorized"));
}

#[tokio::test]
async fn detach_or_delete_detaches_when_others_attached() {
    let pool = crate::common::test_pool().await;
    let alice = crate::common::create_test_agent(&pool, "alice", None).await;
    let bob = crate::common::create_test_agent(&pool, "bob", None).await;
    let int_id = seed_schedule(&pool, &alice.id, &alice, "0 * * * * *", "shared").await;
    // Also attach bob.
    db::create_agent_integration(&pool, &bob.id, &int_id)
        .await
        .unwrap();

    // alice detaches; bob still attached → outcome=Detached, row survives.
    let outcome = db::detach_or_delete_integration(&pool, &alice.id, &int_id)
        .await
        .unwrap();
    assert_eq!(outcome, DetachOutcome::Detached);
    assert!(db::get_integration(&pool, &int_id).await.unwrap().is_some());

    // bob is still attached.
    let attached = db::get_agents_for_integration(&pool, &int_id)
        .await
        .unwrap();
    assert_eq!(attached.len(), 1);
    assert_eq!(attached[0].id, bob.id);
}

#[tokio::test]
async fn detach_or_delete_deletes_when_caller_was_sole_attached() {
    let pool = crate::common::test_pool().await;
    let alice = crate::common::create_test_agent(&pool, "alice", None).await;
    let int_id = seed_schedule(&pool, &alice.id, &alice, "0 * * * * *", "solo").await;

    let outcome = db::detach_or_delete_integration(&pool, &alice.id, &int_id)
        .await
        .unwrap();
    assert_eq!(outcome, DetachOutcome::DetachedAndDeleted);
    assert!(
        db::get_integration(&pool, &int_id).await.unwrap().is_none(),
        "integration row must be removed when no agents remain attached"
    );
}

#[tokio::test]
async fn detach_or_delete_reports_not_attached_when_caller_isnt_attached() {
    let pool = crate::common::test_pool().await;
    let alice = crate::common::create_test_agent(&pool, "alice", None).await;
    let bob = crate::common::create_test_agent(&pool, "bob", None).await;
    // alice creates a schedule for bob; alice herself is NOT attached.
    let int_id = seed_schedule(&pool, &alice.id, &bob, "0 * * * * *", "for_bob").await;

    let outcome = db::detach_or_delete_integration(&pool, &alice.id, &int_id)
        .await
        .unwrap();
    assert_eq!(outcome, DetachOutcome::NotAttached);
    // Row still exists.
    assert!(db::get_integration(&pool, &int_id).await.unwrap().is_some());
    // bob still attached.
    let attached = db::get_agents_for_integration(&pool, &int_id)
        .await
        .unwrap();
    assert_eq!(attached.len(), 1);
}

#[tokio::test]
async fn target_for_event_prefers_caller_when_attached() {
    let pool = crate::common::test_pool().await;
    let alice = crate::common::create_test_agent(&pool, "alice", None).await;
    let int_id = seed_schedule(&pool, &alice.id, &alice, "0 * * * * *", "x").await;
    let int = db::get_integration(&pool, &int_id).await.unwrap().unwrap();

    let chosen = integration_target_for_event(&pool, &alice.id, &int).await;
    assert_eq!(chosen, alice.id);
}

#[tokio::test]
async fn target_for_event_falls_back_to_first_attached_when_caller_not_attached() {
    let pool = crate::common::test_pool().await;
    let alice = crate::common::create_test_agent(&pool, "alice", None).await;
    let bob = crate::common::create_test_agent(&pool, "bob", None).await;
    let int_id = seed_schedule(&pool, &alice.id, &bob, "0 * * * * *", "y").await;
    let int = db::get_integration(&pool, &int_id).await.unwrap().unwrap();

    let chosen = integration_target_for_event(&pool, &alice.id, &int).await;
    // alice (caller) is creator but not attached. bob is attached; should pick bob.
    assert_eq!(chosen, bob.id);
}

#[tokio::test]
async fn is_oneshot_schedule_distinguishes_oneshot_from_recurring() {
    let pool = crate::common::test_pool().await;
    let alice = crate::common::create_test_agent(&pool, "alice", None).await;

    // Recurring schedule
    let recurring_id = seed_schedule(&pool, &alice.id, &alice, "0 * * * * *", "every minute").await;
    let recurring = db::get_integration(&pool, &recurring_id)
        .await
        .unwrap()
        .unwrap();
    assert!(!is_oneshot_schedule(&recurring));

    // One-shot schedule (constructed inline since seed_schedule writes cron).
    let oneshot_config = serde_json::json!({
        "kind": "schedule",
        "oneshot": true,
        "fire_at": 9_999_999_999i64,
        "message": "later",
    })
    .to_string();
    let oneshot = db::create_integration(
        &pool,
        "schedule",
        "schedule",
        "oneshot",
        &oneshot_config,
        true,
        "self_only",
        "agent",
        &alice.id,
    )
    .await
    .unwrap();
    assert!(is_oneshot_schedule(&oneshot));
}

#[tokio::test]
async fn cron_change_via_db_round_trip_advances_next_fire() {
    // Mimics what update_schedule does after validating the new cron:
    // call set_integration_next_fire_at with the recomputed next_fire_at.
    let pool = crate::common::test_pool().await;
    let alice = crate::common::create_test_agent(&pool, "alice", None).await;
    let int_id = seed_schedule(&pool, &alice.id, &alice, "0 * * * * *", "every minute").await;

    let now = chrono::Utc::now().timestamp();
    let original = saturn::scheduler::compute_next_fire_at("0 * * * * *", now).unwrap();
    db::set_integration_next_fire_at(&pool, &int_id, original)
        .await
        .unwrap();

    // Switch to "every hour at minute 0, second 0".
    let new_next = saturn::scheduler::compute_next_fire_at("0 0 * * * *", now).unwrap();
    db::set_integration_next_fire_at(&pool, &int_id, new_next)
        .await
        .unwrap();

    let updated = db::get_integration(&pool, &int_id).await.unwrap().unwrap();
    assert_eq!(updated.next_fire_at, Some(new_next));
    assert!(
        new_next >= original,
        "new next_fire should be no earlier than the original"
    );
}
