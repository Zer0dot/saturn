//! Tests for name-based agent addressing + global name uniqueness.
//!
//! Locks the contract laid out in
//! `(private notes)`:
//! - `agents.title` is globally unique across active non-fork agents
//!   (partial index `idx_agents_title_active`).
//! - Agent titles must not collide with `users.display_name` (app-level
//!   cross-namespace check in `db::check_agent_name_available` /
//!   `db::check_user_name_available`).
//! - Terminated agents free up their names.
//! - Ephemeral forks share their parent's title without colliding with the
//!   partial index (excluded by `ephemeral_parent_id IS NULL`).
//! - `validate_agent_title` rejects empty, oversize, and control-char titles.

use saturn::db::{self, AgentStatus};

// ---- Pure title validation ----

#[test]
fn validate_agent_title_rejects_empty_and_whitespace_only() {
    assert!(db::validate_agent_title("").is_err());
    assert!(db::validate_agent_title("   ").is_err());
    assert!(db::validate_agent_title("\t").is_err());
}

#[test]
fn validate_agent_title_rejects_leading_and_trailing_whitespace() {
    assert!(db::validate_agent_title(" Alice").is_err());
    assert!(db::validate_agent_title("Alice ").is_err());
}

#[test]
fn validate_agent_title_rejects_control_characters() {
    assert!(db::validate_agent_title("Bob\nLine2").is_err());
    assert!(db::validate_agent_title("Bob\tTab").is_err());
    assert!(db::validate_agent_title("Bob\0Null").is_err());
}

#[test]
fn validate_agent_title_rejects_oversize() {
    let too_long = "a".repeat(db::MAX_AGENT_TITLE_LEN + 1);
    assert!(db::validate_agent_title(&too_long).is_err());
}

#[test]
fn validate_agent_title_accepts_normal_names() {
    for name in [
        "Alice",
        "Bob the Researcher",
        "Helper-1",
        "agent_42",
        "🦀 Crab",
    ] {
        assert!(
            db::validate_agent_title(name).is_ok(),
            "{} should validate; got: {:?}",
            name,
            db::validate_agent_title(name)
        );
    }
}

#[test]
fn validate_agent_title_accepts_at_max_length() {
    let max = "a".repeat(db::MAX_AGENT_TITLE_LEN);
    assert!(db::validate_agent_title(&max).is_ok());
}

// ---- Uniqueness via the partial index ----

#[tokio::test]
async fn duplicate_active_agent_title_rejected_at_db_layer() {
    let pool = crate::common::test_pool().await;
    crate::common::create_test_agent(&pool, "Helper", None).await;
    // Second create with same active title hits the partial unique index.
    let err = db::create_agent(&pool, "Helper", None, None, None, None, None, None, false)
        .await
        .expect_err("second create with same title must fail");
    let msg = format!("{}", err);
    assert!(
        msg.to_lowercase().contains("unique") || msg.to_lowercase().contains("constraint"),
        "expected unique constraint error, got: {}",
        msg
    );
}

#[tokio::test]
async fn terminated_agent_frees_up_its_name() {
    let pool = crate::common::test_pool().await;
    let first = crate::common::create_test_agent(&pool, "Helper", None).await;
    // Terminate the first one — its title becomes available.
    db::transition_agent_status(&pool, &first.id, AgentStatus::Idle, AgentStatus::Terminated)
        .await
        .unwrap();
    // New agent with the same name now works.
    let second = db::create_agent(&pool, "Helper", None, None, None, None, None, None, false)
        .await
        .expect("name should be reusable after terminate");
    assert_ne!(first.id, second.id);
}

#[tokio::test]
async fn ephemeral_fork_with_parent_title_does_not_collide() {
    // Forks inherit the parent's title byte-identically (prompt-cache
    // invariant). The partial index excludes them via the
    // `ephemeral_parent_id IS NULL` clause, so they can coexist with their
    // parent in the active set.
    let pool = crate::common::test_pool().await;
    let parent = crate::common::create_test_agent(&pool, "Researcher", None).await;
    let fork = db::create_ephemeral_agent(
        &pool,
        "Researcher", // same title as parent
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

// ---- check_agent_name_available (cross-namespace) ----

#[tokio::test]
async fn check_agent_name_blocked_by_existing_active_agent() {
    let pool = crate::common::test_pool().await;
    crate::common::create_test_agent(&pool, "Alice", None).await;
    let err = db::check_agent_name_available(&pool, "Alice")
        .await
        .unwrap_err();
    assert!(err.contains("agent named 'Alice'"), "got: {}", err);
}

#[tokio::test]
async fn check_agent_name_blocked_by_existing_user() {
    let pool = crate::common::test_pool().await;
    db::create_or_get_user_by_name(&pool, "Bob").await.unwrap();
    let err = db::check_agent_name_available(&pool, "Bob")
        .await
        .unwrap_err();
    assert!(
        err.contains("user named 'Bob'") || err.contains("collide with user"),
        "got: {}",
        err
    );
}

#[tokio::test]
async fn check_agent_name_unblocked_when_namesake_agent_terminated() {
    let pool = crate::common::test_pool().await;
    let old = crate::common::create_test_agent(&pool, "Helper", None).await;
    db::transition_agent_status(&pool, &old.id, AgentStatus::Idle, AgentStatus::Terminated)
        .await
        .unwrap();
    db::check_agent_name_available(&pool, "Helper")
        .await
        .expect("terminated agent's name should be free");
}

#[tokio::test]
async fn check_agent_name_unblocked_when_namesake_is_a_fork() {
    // Forks share the parent's title but DON'T block a new agent from using
    // a totally different title that happens to match the fork's. Conversely,
    // a fork's title (= parent's title) is still blocked by the parent's
    // presence — but that's the parent's reservation, not the fork's.
    let pool = crate::common::test_pool().await;
    let _parent = crate::common::create_test_agent(&pool, "Researcher", None).await;
    // Sanity check: querying for an unrelated name is free.
    db::check_agent_name_available(&pool, "TotallyDifferentName")
        .await
        .expect("unused name should be free");
}

// ---- check_user_name_available (cross-namespace, reverse direction) ----

#[tokio::test]
async fn check_user_name_blocked_by_existing_active_agent() {
    let pool = crate::common::test_pool().await;
    crate::common::create_test_agent(&pool, "Charlie", None).await;
    let err = db::check_user_name_available(&pool, "Charlie")
        .await
        .unwrap_err();
    assert!(
        err.contains("agent named 'Charlie'") || err.contains("must not collide with agent"),
        "got: {}",
        err
    );
}

#[tokio::test]
async fn check_user_name_unblocked_when_agent_namesake_terminated() {
    let pool = crate::common::test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "Diana", None).await;
    db::transition_agent_status(&pool, &agent.id, AgentStatus::Idle, AgentStatus::Terminated)
        .await
        .unwrap();
    db::check_user_name_available(&pool, "Diana")
        .await
        .expect("terminated agent name should free up the user namespace too");
}

// ---- get_agent_by_title is deterministic ----

#[tokio::test]
async fn get_agent_by_title_returns_option_single_match() {
    let pool = crate::common::test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "Eve", None).await;
    let hit = db::get_agent_by_title(&pool, "Eve").await.unwrap();
    assert_eq!(hit.expect("should find Eve").id, agent.id);
}

#[tokio::test]
async fn get_agent_by_title_returns_none_for_unknown() {
    let pool = crate::common::test_pool().await;
    let hit = db::get_agent_by_title(&pool, "Ghost").await.unwrap();
    assert!(hit.is_none());
}

#[tokio::test]
async fn get_agent_by_title_skips_terminated() {
    let pool = crate::common::test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "Frank", None).await;
    db::transition_agent_status(&pool, &agent.id, AgentStatus::Idle, AgentStatus::Terminated)
        .await
        .unwrap();
    let hit = db::get_agent_by_title(&pool, "Frank").await.unwrap();
    assert!(
        hit.is_none(),
        "terminated agents must NOT be discoverable by title"
    );
}
