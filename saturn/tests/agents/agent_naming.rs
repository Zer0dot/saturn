//! Tests for name-based agent addressing + global name uniqueness.
//!
//! - `agents.title` is globally unique among active non-fork agents.
//! - Titles can't collide with `users.display_name`.
//! - Terminated agents free their name; forks share the parent's title
//!   without colliding (excluded via `ephemeral_parent_id IS NULL`).
//! - `validate_agent_title` rejects empty, oversize, control-char titles.

use saturn::db::{self, AgentStatus};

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
    db::transition_agent_status(&pool, &first.id, AgentStatus::Idle, AgentStatus::Terminated)
        .await
        .unwrap();
    let second = db::create_agent(&pool, "Helper", None, None, None, None, None, None, false)
        .await
        .expect("name should be reusable after terminate");
    assert_ne!(first.id, second.id);
}

#[tokio::test]
async fn ephemeral_fork_with_parent_title_does_not_collide() {
    // Forks inherit the parent's title byte-identically (prompt-cache invariant)
    // but are excluded from the unique index via `ephemeral_parent_id IS NULL`.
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
    // A fork's title collision is the parent's reservation, not the fork's own.
    let pool = crate::common::test_pool().await;
    let _parent = crate::common::create_test_agent(&pool, "Researcher", None).await;
    db::check_agent_name_available(&pool, "TotallyDifferentName")
        .await
        .expect("unused name should be free");
}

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

#[tokio::test]
async fn display_name_collisions_ignore_ascii_case_but_preserve_spelling_and_ids() {
    let pool = crate::common::test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "Alice", None).await;
    assert!(db::check_agent_name_available(&pool, "alice")
        .await
        .is_err());
    assert!(!db::is_agent_name_available(&pool, "ALICE").await.unwrap());
    assert!(db::check_user_name_available(&pool, "alice").await.is_err());
    assert_eq!(
        db::get_agent(&pool, &agent.id)
            .await
            .unwrap()
            .unwrap()
            .title,
        "Alice"
    );
    let user = db::create_or_get_user_by_name(&pool, "Sally")
        .await
        .unwrap();
    assert!(db::check_agent_name_available(&pool, "sally")
        .await
        .is_err());
    assert_eq!(
        db::get_user(&pool, &user.id)
            .await
            .unwrap()
            .unwrap()
            .display_name,
        "Sally"
    );
    assert!(db::get_agent(&pool, "alice").await.unwrap().is_none());
    assert!(db::get_user(&pool, "sally").await.unwrap().is_none());
}

#[tokio::test]
async fn case_only_agent_rename_keeps_original_identity_and_targeting() {
    use axum::http::{Method, StatusCode};
    use tower::ServiceExt;
    let (app, pool, cookie) = crate::common::test_app_authed().await;
    let agent = crate::common::create_test_agent(&pool, "Alice", None).await;
    let response = app
        .clone()
        .oneshot(crate::common::json_req(
            Method::PUT,
            &format!("/api/v1/agents/{}", agent.id),
            &cookie,
            &serde_json::json!({"title":"alice"}),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let fresh = crate::common::body_json(response).await;
    assert_eq!(fresh["id"], agent.id);
    assert_eq!(fresh["title"], "alice");
    let response = app
        .oneshot(crate::common::get_req("/api/v1/agents/Alice", &cookie))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert!(
        db::get_agent_by_title(&pool, "Alice")
            .await
            .unwrap()
            .is_none(),
        "no new case-folded routing fallback"
    );
}

#[tokio::test]
async fn case_distinct_existing_agent_ids_are_not_merged() {
    let pool = crate::common::test_pool().await;
    let first = crate::common::create_test_agent(&pool, "Alice", None).await;
    // Simulate identities created before case-insensitive comparison was added.
    sqlx::query("INSERT INTO agents (id,title,status,last_activity,created_at) VALUES ('legacy-alice','alice','idle',1,1)")
        .execute(&pool).await.unwrap();
    assert_eq!(
        db::get_agent(&pool, &first.id)
            .await
            .unwrap()
            .unwrap()
            .title,
        "Alice"
    );
    assert_eq!(
        db::get_agent(&pool, "legacy-alice")
            .await
            .unwrap()
            .unwrap()
            .title,
        "alice"
    );
    assert_eq!(
        db::get_agent_by_title(&pool, "Alice")
            .await
            .unwrap()
            .unwrap()
            .id,
        first.id
    );
    assert_eq!(
        db::get_agent_by_title(&pool, "alice")
            .await
            .unwrap()
            .unwrap()
            .id,
        "legacy-alice"
    );
}

#[tokio::test]
async fn concurrent_case_variant_creations_admit_only_one_new_identity() {
    let pool = crate::common::test_pool().await;
    let (first, second) = tokio::join!(
        db::create_agent(&pool, "Alice", None, None, None, None, None, None, false),
        db::create_agent(&pool, "alice", None, None, None, None, None, None, false),
    );
    assert_ne!(first.is_ok(), second.is_ok());
    assert_eq!(db::list_agents(&pool, None, false).await.unwrap().len(), 1);
}

#[tokio::test]
async fn committed_configuration_invalidates_both_subscribers_with_metadata_only() {
    use axum::http::{Method, StatusCode};
    use saturn::events::SystemEvent;
    use tower::ServiceExt;
    let (app, pool, events) = crate::common::test_app_with_events().await;
    let cookie = crate::common::make_test_cookie(&app, "operator")
        .await
        .unwrap();
    let agent = crate::common::create_test_agent(&pool, "Before", None).await;
    let mut first = events.subscribe();
    let mut second = events.subscribe();
    for payload in [
        serde_json::json!({"title":"After"}),
        serde_json::json!({"tool_scout_model":"powerful"}),
        serde_json::json!({"approval_scout_reasoning_effort":"high"}),
        serde_json::json!({"system_prompt":"private prompt", "role":"reviewer", "reasoning_effort":"high", "skill_scout_model":"cheap", "skill_scout_reasoning_effort":"low", "idle_timeout_secs":99}),
        serde_json::json!({"reasoning_effort":null, "skill_scout_model":null, "skill_scout_reasoning_effort":null}),
    ] {
        let response = app
            .clone()
            .oneshot(crate::common::json_req(
                Method::PUT,
                &format!("/api/v1/agents/{}", agent.id),
                &cookie,
                &payload,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let committed = crate::common::body_json(response).await;
        for receiver in [&mut first, &mut second] {
            let event = loop {
                let event = receiver.try_recv().expect("committed config event");
                if matches!(event, SystemEvent::AgentUpdated { .. }) {
                    break event;
                }
            };
            assert_eq!(event.event_name(), "agent.updated");
            assert_eq!(
                serde_json::to_value(event).unwrap(),
                serde_json::json!({"type":"agent_updated", "id":agent.id, "title":"After"})
            );
        }
        let response = app
            .clone()
            .oneshot(crate::common::get_req(
                &format!("/api/v1/agents/{}", agent.id),
                &cookie,
            ))
            .await
            .unwrap();
        let refreshed = crate::common::body_json(response).await;
        assert_eq!(refreshed, committed);
    }
    while first.try_recv().is_ok() {}
    let response = app
        .oneshot(crate::common::json_req(
            Method::PUT,
            &format!("/api/v1/agents/{}", agent.id),
            &cookie,
            &serde_json::json!({"title":"Uncommitted", "reasoning_effort":"not-an-effort"}),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert!(first.try_recv().is_err());
    assert_eq!(
        db::get_agent(&pool, &agent.id)
            .await
            .unwrap()
            .unwrap()
            .title,
        "After"
    );
}

#[tokio::test]
async fn user_name_guards_ignore_case_without_changing_principal_lookup() {
    let pool = crate::common::test_pool().await;
    let first = db::create_user(&pool, "Alice").await.unwrap();
    assert!(db::create_user(&pool, "alice").await.is_err());
    assert!(db::create_or_get_user_by_name(&pool, "alice")
        .await
        .is_err());
    assert!(db::create_user_with_id(&pool, "new-id", "ALICE")
        .await
        .is_err());
    assert!(db::get_user_by_name(&pool, "alice")
        .await
        .unwrap()
        .is_none());
    assert_eq!(
        db::get_user_by_name(&pool, "Alice")
            .await
            .unwrap()
            .unwrap()
            .id,
        first.id
    );
    assert!(db::set_user_display_name(&pool, &first.id, "alice")
        .await
        .unwrap());
    assert_eq!(
        db::get_user(&pool, &first.id)
            .await
            .unwrap()
            .unwrap()
            .display_name,
        "alice"
    );
    // Legacy case-distinct accounts remain separate and exact-addressable.
    sqlx::query("INSERT INTO users (id,display_name,created_at) VALUES ('legacy-user','Alice',1)")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        db::get_user_by_name(&pool, "Alice")
            .await
            .unwrap()
            .unwrap()
            .id,
        "legacy-user"
    );
    assert_eq!(
        db::get_user_by_name(&pool, "alice")
            .await
            .unwrap()
            .unwrap()
            .id,
        first.id
    );
    assert_eq!(
        db::create_user_with_id(&pool, &first.id, "ignored name")
            .await
            .unwrap()
            .id,
        first.id
    );
}

#[tokio::test]
async fn case_variant_user_conflicts_are_http_409_without_identity_aliasing() {
    use axum::http::{Method, StatusCode};
    use tower::ServiceExt;
    let (app, pool) = crate::common::test_app().await;
    let alice_cookie = crate::common::make_test_cookie(&app, "Alice")
        .await
        .unwrap();
    let other_cookie = crate::common::make_test_cookie(&app, "Other")
        .await
        .unwrap();
    let alice_id = db::get_user_by_name(&pool, "Alice")
        .await
        .unwrap()
        .unwrap()
        .id;
    let response = app
        .clone()
        .oneshot(crate::common::json_req(
            Method::PUT,
            "/api/v1/me/display-name",
            &other_cookie,
            &serde_json::json!({"display_name":"alice"}),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CONFLICT);
    let response = app
        .clone()
        .oneshot(crate::common::json_req(
            Method::POST,
            "/api/v1/login",
            "",
            &serde_json::json!({"display_name":"alice", "existing":true}),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CONFLICT);
    assert!(db::get_user_by_name(&pool, "alice")
        .await
        .unwrap()
        .is_none());
    assert_eq!(
        db::get_user_by_name(&pool, "Alice")
            .await
            .unwrap()
            .unwrap()
            .id,
        alice_id
    );
    let response = app
        .oneshot(crate::common::json_req(
            Method::PUT,
            "/api/v1/me/display-name",
            &alice_cookie,
            &serde_json::json!({"display_name":"alice"}),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let user = crate::common::body_json(response).await;
    assert_eq!(user["id"], alice_id);
    assert_eq!(user["display_name"], "alice");
}
