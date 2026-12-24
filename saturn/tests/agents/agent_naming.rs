//! Tests for name-based agent addressing + global name uniqueness.
//!
//! - `agents.title` is globally unique among active non-fork agents.
//! - Titles can't collide with `users.display_name`.
//! - Terminated agents free their name; forks share the parent's title
//!   without colliding (excluded via `ephemeral_parent_id IS NULL`).
//! - `validate_agent_title` rejects empty, oversize, control-char titles.

use axum::http::StatusCode;
use saturn::db::{self, AgentStatus};
use saturn::events::SystemEvent;
use serde_json::json;
use sqlx::SqlitePool;

use crate::common::{
    agent_row, create_test_agent, drain, exec, insert_user, test_app, test_app_with_events,
    test_pool, Api, Tap,
};

async fn title_of(pool: &SqlitePool, id: &str) -> String {
    agent_row(pool, id).await.title
}

async fn agent_titled(pool: &SqlitePool, title: &str) -> Option<String> {
    let agent = db::get_agent_by_title(pool, title).await.unwrap();
    agent.map(|a| a.id)
}

async fn user_named(pool: &SqlitePool, name: &str) -> Option<String> {
    let user = db::get_user_by_name(pool, name).await.unwrap();
    user.map(|u| u.id)
}

#[test]
fn validate_agent_title_rules() {
    let too_long = "a".repeat(db::MAX_AGENT_TITLE_LEN + 1);
    for bad in [
        "",
        "   ",
        "\t",
        " Alice",
        "Alice ",
        "Bob\nLine2",
        "Bob\tTab",
        "Bob\0Null",
        too_long.as_str(),
    ] {
        assert!(db::validate_agent_title(bad).is_err(), "{bad:?} must fail");
    }
    let max = "a".repeat(db::MAX_AGENT_TITLE_LEN);
    for name in [
        "Alice",
        "Bob the Researcher",
        "Helper-1",
        "agent_42",
        "🦀 Crab",
        max.as_str(),
    ] {
        let result = db::validate_agent_title(name);
        assert!(result.is_ok(), "{name} should validate; got: {result:?}");
    }
}

#[tokio::test]
async fn duplicate_active_agent_title_rejected_at_db_layer() {
    let pool = test_pool().await;
    create_test_agent(&pool, "Helper", None).await;
    // Second create with same active title hits the partial unique index.
    let err = db::create_agent(&pool, db::NewAgent::new("Helper"))
        .await
        .expect_err("second create with same title must fail");
    let msg = err.to_string().to_lowercase();
    assert!(
        msg.contains("unique") || msg.contains("constraint"),
        "expected unique constraint error, got: {msg}"
    );
}

#[tokio::test]
async fn terminated_agent_frees_its_name_and_hides_from_lookup() {
    let pool = test_pool().await;
    let first = create_test_agent(&pool, "Helper", None).await;
    db::transition_agent_status(&pool, &first.id, AgentStatus::Idle, AgentStatus::Terminated)
        .await
        .unwrap();

    assert_eq!(
        agent_titled(&pool, "Helper").await,
        None,
        "terminated agents must NOT be discoverable by title"
    );
    db::check_agent_name_available(&pool, "Helper")
        .await
        .expect("terminated agent's name should be free");
    db::check_user_name_available(&pool, "Helper")
        .await
        .expect("terminated agent name should free up the user namespace too");
    let second = db::create_agent(&pool, db::NewAgent::new("Helper"))
        .await
        .expect("name should be reusable after terminate");
    assert_ne!(first.id, second.id);
}

#[tokio::test]
async fn ephemeral_fork_with_parent_title_does_not_collide() {
    // Forks inherit the parent's title byte-identically (prompt-cache invariant)
    // but are excluded from the unique index via `ephemeral_parent_id IS NULL`.
    let pool = test_pool().await;
    let parent = create_test_agent(&pool, "Researcher", None).await;
    let fork = db::create_ephemeral_agent(
        &pool,
        "Researcher",
        None,
        Some(&parent.id),
        None,
        None,
        None,
        None,
        &parent.id,
        Some(0),
    )
    .await
    .expect("fork must not collide with parent's active title");
    assert_eq!(fork.title, "Researcher");
    assert_eq!(
        fork.ephemeral_parent_id.as_deref(),
        Some(parent.id.as_str())
    );
}

#[tokio::test]
async fn name_checks_span_the_agent_and_user_namespaces() {
    let pool = test_pool().await;
    let alice = create_test_agent(&pool, "Alice", None).await;
    db::create_or_get_user_by_name(&pool, "Bob").await.unwrap();

    let err = db::check_agent_name_available(&pool, "Alice")
        .await
        .unwrap_err();
    assert!(err.contains("agent named 'Alice'"), "got: {err}");
    let err = db::check_agent_name_available(&pool, "Bob")
        .await
        .unwrap_err();
    assert!(
        err.contains("user named 'Bob'") || err.contains("collide with user"),
        "got: {err}"
    );
    let err = db::check_user_name_available(&pool, "Alice")
        .await
        .unwrap_err();
    assert!(
        err.contains("agent named 'Alice'") || err.contains("must not collide with agent"),
        "got: {err}"
    );
    db::check_agent_name_available(&pool, "TotallyDifferentName")
        .await
        .expect("unused name should be free");

    assert_eq!(agent_titled(&pool, "Alice").await, Some(alice.id));
    assert_eq!(agent_titled(&pool, "Ghost").await, None);
}

#[tokio::test]
async fn display_name_collisions_ignore_ascii_case_but_preserve_spelling_and_ids() {
    let pool = test_pool().await;
    let agent = create_test_agent(&pool, "Alice", None).await;
    assert!(db::check_agent_name_available(&pool, "alice")
        .await
        .is_err());
    assert!(!db::is_agent_name_available(&pool, "ALICE").await.unwrap());
    assert!(db::check_user_name_available(&pool, "alice").await.is_err());
    assert_eq!(title_of(&pool, &agent.id).await, "Alice");
    let user = db::create_or_get_user_by_name(&pool, "Sally")
        .await
        .unwrap();
    assert!(db::check_agent_name_available(&pool, "sally")
        .await
        .is_err());
    let stored = db::get_user(&pool, &user.id).await.unwrap().unwrap();
    assert_eq!(stored.display_name, "Sally");
    assert!(db::get_agent(&pool, "alice").await.unwrap().is_none());
    assert!(db::get_user(&pool, "sally").await.unwrap().is_none());
}

#[tokio::test]
async fn case_only_agent_rename_keeps_original_identity_and_targeting() {
    let (api, pool) = Api::authed().await;
    let agent = create_test_agent(&pool, "Alice", None).await;
    let uri = format!("/api/v1/agents/{}", agent.id);
    let fresh = api.put(&uri, json!({"title": "alice"})).await.ok();
    assert_eq!(fresh["id"], agent.id);
    assert_eq!(fresh["title"], "alice");
    api.get("/api/v1/agents/Alice")
        .await
        .is(StatusCode::NOT_FOUND);
    assert_eq!(
        agent_titled(&pool, "Alice").await,
        None,
        "no new case-folded routing fallback"
    );
}

#[tokio::test]
async fn case_distinct_existing_agent_ids_are_not_merged() {
    let pool = test_pool().await;
    let first = create_test_agent(&pool, "Alice", None).await;
    // Simulate identities created before case-insensitive comparison was added.
    exec(
        &pool,
        "INSERT INTO agents (id,title,status,last_activity,created_at) \
         VALUES ('legacy-alice','alice','idle',1,1)",
        &[],
    )
    .await;
    assert_eq!(title_of(&pool, &first.id).await, "Alice");
    assert_eq!(title_of(&pool, "legacy-alice").await, "alice");
    assert_eq!(agent_titled(&pool, "Alice").await, Some(first.id));
    assert_eq!(
        agent_titled(&pool, "alice").await.as_deref(),
        Some("legacy-alice")
    );
}

#[tokio::test]
async fn concurrent_case_variant_creations_admit_only_one_new_identity() {
    let pool = test_pool().await;
    let (first, second) = tokio::join!(
        db::create_agent(&pool, db::NewAgent::new("Alice")),
        db::create_agent(&pool, db::NewAgent::new("alice")),
    );
    assert_ne!(first.is_ok(), second.is_ok());
    assert_eq!(db::list_agents(&pool, None, false).await.unwrap().len(), 1);
}

#[tokio::test]
async fn committed_configuration_invalidates_both_subscribers_with_metadata_only() {
    let (app, pool, events) = test_app_with_events().await;
    let api = Api::login(&app, "operator").await;
    let agent = create_test_agent(&pool, "Before", None).await;
    let uri = format!("/api/v1/agents/{}", agent.id);
    let mut first = events.subscribe();
    let mut second = events.subscribe();
    for payload in [
        json!({"title":"After"}),
        json!({"tool_scout_model":"powerful"}),
        json!({"approval_scout_reasoning_effort":"high"}),
        json!({"system_prompt":"private prompt", "role":"reviewer", "reasoning_effort":"high", "skill_scout_model":"cheap", "skill_scout_reasoning_effort":"low", "idle_timeout_secs":99}),
        json!({"reasoning_effort":null, "skill_scout_model":null, "skill_scout_reasoning_effort":null}),
    ] {
        let committed = api.put(&uri, payload).await.ok();
        for receiver in [&mut first, &mut second] {
            let updates: Vec<_> = drain(receiver)
                .into_iter()
                .filter(|e| matches!(e, SystemEvent::AgentUpdated { .. }))
                .map(|e| {
                    assert_eq!(e.event_name(), "agent.updated");
                    serde_json::to_value(e).unwrap()
                })
                .collect();
            assert_eq!(
                updates,
                vec![json!({"type":"agent_updated", "id":agent.id, "title":"After"})],
                "exactly one agent.updated per committed PUT"
            );
        }
        assert_eq!(api.get(&uri).await.ok(), committed);
    }
    let mut tap = Tap::new(&events, &[&agent.id]);
    let rejected = json!({"title":"Uncommitted", "reasoning_effort":"not-an-effort"});
    api.put(&uri, rejected).await.is(StatusCode::BAD_REQUEST);
    assert!(tap.drain().is_empty());
    assert_eq!(title_of(&pool, &agent.id).await, "After");
}

#[tokio::test]
async fn user_name_guards_ignore_case_without_changing_principal_lookup() {
    let pool = test_pool().await;
    let first = db::create_user(&pool, "Alice").await.unwrap();
    assert!(db::create_user(&pool, "alice").await.is_err());
    assert!(db::create_or_get_user_by_name(&pool, "alice")
        .await
        .is_err());
    assert!(db::create_user_with_id(&pool, "new-id", "ALICE")
        .await
        .is_err());
    assert_eq!(user_named(&pool, "alice").await, None);
    assert_eq!(user_named(&pool, "Alice").await, Some(first.id.clone()));
    assert!(db::set_user_display_name(&pool, &first.id, "alice")
        .await
        .unwrap());
    let renamed = db::get_user(&pool, &first.id).await.unwrap().unwrap();
    assert_eq!(renamed.display_name, "alice");
    // Legacy case-distinct accounts remain separate and exact-addressable.
    insert_user(&pool, "legacy-user", "Alice").await;
    assert_eq!(
        user_named(&pool, "Alice").await.as_deref(),
        Some("legacy-user")
    );
    assert_eq!(user_named(&pool, "alice").await, Some(first.id.clone()));
    let same = db::create_user_with_id(&pool, &first.id, "ignored name")
        .await
        .unwrap();
    assert_eq!(same.id, first.id);
}

#[tokio::test]
async fn case_variant_user_conflicts_are_http_409_without_identity_aliasing() {
    let (app, pool) = test_app().await;
    let alice = Api::login(&app, "Alice").await;
    let other = Api::login(&app, "Other").await;
    let alice_id = user_named(&pool, "Alice").await.unwrap();
    let rename = json!({"display_name": "alice"});
    other
        .put("/api/v1/me/display-name", rename.clone())
        .await
        .is(StatusCode::CONFLICT);
    Api::anon(&app)
        .post(
            "/api/v1/login",
            json!({"display_name": "alice", "existing": true}),
        )
        .await
        .is(StatusCode::CONFLICT);
    assert_eq!(user_named(&pool, "alice").await, None);
    assert_eq!(user_named(&pool, "Alice").await, Some(alice_id.clone()));
    let user = alice.put("/api/v1/me/display-name", rename).await.ok();
    assert_eq!(user["id"], alice_id);
    assert_eq!(user["display_name"], "alice");
}
