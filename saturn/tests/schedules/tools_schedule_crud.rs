//! Primitives behind `list_schedules`, `update_schedule` and
//! `delete_schedule`: visibility, auth, detach outcomes and event targets.

use crate::common::{create_test_agent, test_pool};
use crate::support::{integration, seed};
use saturn::db::{self, DetachOutcome, Integration};
use saturn::tools::integration_auth::{
    integration_target_for_event, require_integration_owner_or_attached,
};
use saturn::tools::update_schedule::is_oneshot_schedule;
use serde_json::json;
use sqlx::SqlitePool;

/// Recurring schedule created by `creator` and attached to `target`.
async fn schedule(pool: &SqlitePool, creator: &str, target: &str) -> Integration {
    let config = json!({
        "kind": "schedule",
        "cron": "0 * * * * *",
        "message": "ping",
        "enabled": true,
    });
    let id = seed(pool, "schedule", config, creator, &[target], None).await;
    integration(pool, &id).await.unwrap()
}

async fn attached(pool: &SqlitePool, id: &str) -> Vec<String> {
    let agents = db::get_agents_for_integration(pool, id).await.unwrap();
    agents.into_iter().map(|a| a.id).collect()
}

#[tokio::test]
async fn list_returns_creator_and_target_schedules() {
    let pool = test_pool().await;
    let alice = create_test_agent(&pool, "alice", None).await;
    let bob = create_test_agent(&pool, "bob", None).await;
    let alice_self = schedule(&pool, &alice.id, &alice.id).await.id;
    let bob_for_alice = schedule(&pool, &bob.id, &alice.id).await.id;
    let bob_self = schedule(&pool, &bob.id, &bob.id).await.id;

    let visible = db::list_integrations_of_kind_visible_to_agent(&pool, "schedule", &alice.id)
        .await
        .unwrap();
    let visible: Vec<&str> = visible.iter().map(|s| s.id.as_str()).collect();
    assert!(visible.contains(&alice_self.as_str()));
    assert!(visible.contains(&bob_for_alice.as_str()));
    assert!(
        !visible.contains(&bob_self.as_str()),
        "alice should not see bob's self-targeted schedule"
    );
}

#[tokio::test]
async fn auth_and_event_target_follow_creator_and_attachment() {
    let pool = test_pool().await;
    let alice = create_test_agent(&pool, "alice", None).await;
    let bob = create_test_agent(&pool, "bob", None).await;
    let charlie = create_test_agent(&pool, "charlie", None).await;
    let for_bob = schedule(&pool, &alice.id, &bob.id).await;

    for (agent, role) in [(&alice.id, "creator"), (&bob.id, "attached target")] {
        let auth = require_integration_owner_or_attached(&pool, agent, &for_bob).await;
        assert!(auth.is_ok(), "{role} must be allowed");
    }
    let err = require_integration_owner_or_attached(&pool, &charlie.id, &for_bob)
        .await
        .unwrap_err();
    assert!(
        err.contains("not authorized"),
        "unattached non-creator: {err}"
    );

    let chosen = integration_target_for_event(&pool, &alice.id, &for_bob).await;
    assert_eq!(chosen, bob.id, "caller not attached: first attached agent");
    let own = schedule(&pool, &alice.id, &alice.id).await;
    let chosen = integration_target_for_event(&pool, &alice.id, &own).await;
    assert_eq!(chosen, alice.id, "attached caller is preferred");
}

/// `remaining` is the attachment list after detaching; `None` = row deleted.
#[tokio::test]
async fn detach_or_delete_outcomes() {
    let pool = test_pool().await;
    let alice = create_test_agent(&pool, "alice", None).await.id;
    let bob = create_test_agent(&pool, "bob", None).await.id;
    let cases = [
        (
            "others still attached",
            &alice,
            Some(&bob),
            DetachOutcome::Detached,
            Some(vec![bob.clone()]),
        ),
        (
            "caller was the sole attachment",
            &alice,
            None,
            DetachOutcome::DetachedAndDeleted,
            None,
        ),
        (
            "caller not attached",
            &bob,
            None,
            DetachOutcome::NotAttached,
            Some(vec![bob.clone()]),
        ),
    ];
    for (why, target, also, expected, remaining) in cases {
        let id = schedule(&pool, &alice, target).await.id;
        if let Some(other) = also {
            db::create_agent_integration(&pool, other, &id)
                .await
                .unwrap();
        }
        let outcome = db::detach_or_delete_integration(&pool, &alice, &id)
            .await
            .unwrap();
        assert_eq!(outcome, expected, "{why}");
        let survives = integration(&pool, &id).await.is_some();
        assert_eq!(survives, remaining.is_some(), "{why}: row survives");
        if let Some(remaining) = remaining {
            assert_eq!(attached(&pool, &id).await, remaining, "{why}: attached");
        }
    }
}

#[tokio::test]
async fn is_oneshot_schedule_distinguishes_oneshot_from_recurring() {
    let pool = test_pool().await;
    let alice = create_test_agent(&pool, "alice", None).await;
    assert!(!is_oneshot_schedule(
        &schedule(&pool, &alice.id, &alice.id).await
    ));

    let config = json!({
        "kind": "schedule",
        "oneshot": true,
        "fire_at": 9_999_999_999i64,
        "message": "later",
    });
    let id = seed(&pool, "schedule", config, &alice.id, &[], None).await;
    assert!(is_oneshot_schedule(&integration(&pool, &id).await.unwrap()));
}
