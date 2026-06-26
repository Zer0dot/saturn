//! A system-prompt change appends a passive `system` notice to affected agents'
//! history — it does NOT post an inbox message, so no turn is triggered.
//!
//! Locks the contract:
//! - `PUT /settings/system-prompt` with a *changed* value appends one `system`
//!   history entry to every non-terminated agent (terminated agents skipped).
//! - A no-op PUT (same value) appends nothing.
//! - `PUT /agents/{id}` changing `system_prompt` appends to only that agent;
//!   an unchanged / omitted `system_prompt` appends nothing.
//! - The notice never creates an inbox message and never makes the agent
//!   dispatch-ready (`get_next_message` stays `None`).

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use saturn::db::{self, HistoryOrder, MessageType};
use saturn::events::SystemEvent;
use tower::ServiceExt;

const SYSTEM_PROMPT_URI: &str = "/api/v1/settings/system-prompt";

async fn put_json(
    app: axum::Router,
    uri: &str,
    cookie: &str,
    body: serde_json::Value,
) -> axum::response::Response {
    app.oneshot(
        Request::builder()
            .method(Method::PUT)
            .uri(uri)
            .header("cookie", cookie)
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap(),
    )
    .await
    .unwrap()
}

/// Count passive `from_label='system'` notices in an agent's history.
async fn history_notice_count(pool: &sqlx::SqlitePool, agent_id: &str) -> usize {
    db::get_history_entries(pool, agent_id, 1000, 0, HistoryOrder::Asc)
        .await
        .unwrap()
        .into_iter()
        .filter(|e| e.get("from").and_then(|f| f.as_str()) == Some("system"))
        .count()
}

/// Count unprocessed `System` messages in an agent's inbox.
async fn system_inbox_count(pool: &sqlx::SqlitePool, agent_id: &str) -> usize {
    db::get_agent_inbox(pool, agent_id, false)
        .await
        .unwrap()
        .into_iter()
        .filter(|m| m.msg_type == MessageType::System)
        .count()
}

/// The notice must never make the agent dispatch-ready: with no inbox row,
/// `get_next_message` returns `None`, so the dispatcher never runs a turn.
async fn assert_not_dispatch_ready(pool: &sqlx::SqlitePool, agent_id: &str) {
    assert_eq!(
        system_inbox_count(pool, agent_id).await,
        0,
        "notice must not create an inbox System message"
    );
    assert!(
        db::get_next_message(pool, agent_id, None)
            .await
            .unwrap()
            .is_none(),
        "notice must not make the agent dispatch-ready"
    );
}

#[tokio::test]
async fn changed_global_addendum_notifies_active_agents() {
    let (app, pool, cookie) = crate::common::test_app_authed().await;
    let a = crate::common::create_test_agent(&pool, "alpha", None).await;
    let b = crate::common::create_test_agent(&pool, "beta", None).await;

    let resp = put_json(
        app.clone(),
        SYSTEM_PROMPT_URI,
        &cookie,
        serde_json::json!({ "value": "Always be terse." }),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);

    assert_eq!(history_notice_count(&pool, &a.id).await, 1);
    assert_eq!(history_notice_count(&pool, &b.id).await, 1);
    // No turn triggered: no inbox message, not dispatch-ready.
    assert_not_dispatch_ready(&pool, &a.id).await;
    assert_not_dispatch_ready(&pool, &b.id).await;
}

#[tokio::test]
async fn unchanged_global_addendum_notifies_nobody() {
    let (app, pool, cookie) = crate::common::test_app_authed().await;
    let a = crate::common::create_test_agent(&pool, "alpha", None).await;

    // First write establishes the value (and appends one notice).
    let resp = put_json(
        app.clone(),
        SYSTEM_PROMPT_URI,
        &cookie,
        serde_json::json!({ "value": "Always be terse." }),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(history_notice_count(&pool, &a.id).await, 1);

    // Re-PUT the SAME value — no change, so no second notice.
    let resp = put_json(
        app.clone(),
        SYSTEM_PROMPT_URI,
        &cookie,
        serde_json::json!({ "value": "Always be terse." }),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(history_notice_count(&pool, &a.id).await, 1);
}

#[tokio::test]
async fn cleared_global_addendum_notifies_active_agents() {
    let (app, pool, cookie) = crate::common::test_app_authed().await;
    let a = crate::common::create_test_agent(&pool, "alpha", None).await;

    // Set a non-empty addendum (appends one notice).
    let resp = put_json(
        app.clone(),
        SYSTEM_PROMPT_URI,
        &cookie,
        serde_json::json!({ "value": "Always be terse." }),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(history_notice_count(&pool, &a.id).await, 1);

    // Clear it back to empty — non-empty → "" is still a change, so a second
    // notice fires.
    let resp = put_json(
        app.clone(),
        SYSTEM_PROMPT_URI,
        &cookie,
        serde_json::json!({ "value": "" }),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(history_notice_count(&pool, &a.id).await, 2);
    assert_not_dispatch_ready(&pool, &a.id).await;
}

#[tokio::test]
async fn changed_global_addendum_skips_terminated_agents() {
    let (app, pool, cookie) = crate::common::test_app_authed().await;
    let live = crate::common::create_test_agent(&pool, "live", None).await;
    let dead = crate::common::create_test_agent(&pool, "dead", None).await;
    db::transition_agent_status(
        &pool,
        &dead.id,
        db::AgentStatus::Idle,
        db::AgentStatus::Terminated,
    )
    .await
    .unwrap();

    let resp = put_json(
        app.clone(),
        SYSTEM_PROMPT_URI,
        &cookie,
        serde_json::json!({ "value": "New global rule." }),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);

    assert_eq!(history_notice_count(&pool, &live.id).await, 1);
    assert_eq!(history_notice_count(&pool, &dead.id).await, 0);
}

#[tokio::test]
async fn changed_global_addendum_skips_ephemeral_forks() {
    let (app, pool, cookie) = crate::common::test_app_authed().await;
    let persistent = crate::common::create_test_agent(&pool, "persistent", None).await;
    let fork = crate::common::create_test_agent(&pool, "fork", None).await;
    // Mark `fork` as an ephemeral fork of `persistent` (the fan-out filters on
    // ephemeral_parent_id, so this is enough to exercise the exclusion).
    sqlx::query("UPDATE agents SET ephemeral_parent_id = ? WHERE id = ?")
        .bind(&persistent.id)
        .bind(&fork.id)
        .execute(&pool)
        .await
        .unwrap();

    let resp = put_json(
        app.clone(),
        SYSTEM_PROMPT_URI,
        &cookie,
        serde_json::json!({ "value": "New global rule." }),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);

    assert_eq!(history_notice_count(&pool, &persistent.id).await, 1);
    assert_eq!(
        history_notice_count(&pool, &fork.id).await,
        0,
        "ephemeral forks must not receive the system-prompt-changed notice"
    );
}

#[tokio::test]
async fn changed_global_addendum_emits_history_updated_sse() {
    let (app, pool, events_tx) = crate::common::test_app_with_events().await;
    let mut rx = events_tx.subscribe();
    let cookie = crate::common::make_test_cookie(&app, "sse-tester")
        .await
        .unwrap();
    let agent = crate::common::create_test_agent(&pool, "alpha", None).await;

    let resp = put_json(
        app.clone(),
        SYSTEM_PROMPT_URI,
        &cookie,
        serde_json::json!({ "value": "Always be terse." }),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);

    // The passive notice emits a display-only `agent.history_updated`, never a
    // `message.sent` (which is reserved for inbox messages and would mislead the
    // visualizer into thinking a turn is pending).
    let mut saw_history = false;
    while let Ok(event) = rx.try_recv() {
        match event {
            SystemEvent::AgentHistoryUpdated { agent_id, entry } if agent_id == agent.id => {
                assert_eq!(entry.get("from").and_then(|f| f.as_str()), Some("system"));
                saw_history = true;
            }
            SystemEvent::MessageSent { to, .. } if to == agent.id => {
                panic!("notice must not emit message.sent");
            }
            _ => {}
        }
    }
    assert!(
        saw_history,
        "expected an agent.history_updated SSE event for the notified agent"
    );
}

#[tokio::test]
async fn changed_per_agent_prompt_notifies_only_that_agent() {
    let (app, pool, cookie) = crate::common::test_app_authed().await;
    let target = crate::common::create_test_agent(&pool, "target", None).await;
    let other = crate::common::create_test_agent(&pool, "other", None).await;

    let resp = put_json(
        app.clone(),
        &format!("/api/v1/agents/{}", target.id),
        &cookie,
        serde_json::json!({ "system_prompt": "You speak only in haiku." }),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);

    assert_eq!(history_notice_count(&pool, &target.id).await, 1);
    assert_eq!(history_notice_count(&pool, &other.id).await, 0);
    // No turn triggered for the edited agent.
    assert_not_dispatch_ready(&pool, &target.id).await;
}

#[tokio::test]
async fn unchanged_per_agent_prompt_notifies_nobody() {
    let (app, pool, cookie) = crate::common::test_app_authed().await;
    let target = db::create_agent(
        &pool,
        "target",
        None,
        None,
        None,
        Some("Speak in haiku."),
        None,
        None,
        false,
    )
    .await
    .unwrap();

    // Re-set the SAME system_prompt → no change → no notice.
    let resp = put_json(
        app.clone(),
        &format!("/api/v1/agents/{}", target.id),
        &cookie,
        serde_json::json!({ "system_prompt": "Speak in haiku." }),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(history_notice_count(&pool, &target.id).await, 0);

    // A PUT that omits system_prompt (changes only the role) appends nothing.
    let resp = put_json(
        app.clone(),
        &format!("/api/v1/agents/{}", target.id),
        &cookie,
        serde_json::json!({ "role": "poet" }),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(history_notice_count(&pool, &target.id).await, 0);
}

#[tokio::test]
async fn per_agent_empty_prompt_on_unset_agent_notifies_nobody() {
    // Stored `system_prompt` is None; setting it to "" is a no-op (absent and
    // empty normalize together), so no notice — locks the None↔"" boundary.
    let (app, pool, cookie) = crate::common::test_app_authed().await;
    let target = crate::common::create_test_agent(&pool, "target", None).await;
    assert!(target.system_prompt.is_none());

    let resp = put_json(
        app.clone(),
        &format!("/api/v1/agents/{}", target.id),
        &cookie,
        serde_json::json!({ "system_prompt": "" }),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(history_notice_count(&pool, &target.id).await, 0);
}

#[tokio::test]
async fn per_agent_prompt_change_on_a_fork_notifies_nobody() {
    // Editing a fork's prompt directly via PUT /agents/:id must not append a
    // notice — parity with the global fan-out exclusion (forks are one-shot).
    let (app, pool, cookie) = crate::common::test_app_authed().await;
    let parent = crate::common::create_test_agent(&pool, "parent", None).await;
    let fork = crate::common::create_test_agent(&pool, "fork", None).await;
    sqlx::query("UPDATE agents SET ephemeral_parent_id = ? WHERE id = ?")
        .bind(&parent.id)
        .bind(&fork.id)
        .execute(&pool)
        .await
        .unwrap();

    let resp = put_json(
        app.clone(),
        &format!("/api/v1/agents/{}", fork.id),
        &cookie,
        serde_json::json!({ "system_prompt": "Fork-specific instructions." }),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(history_notice_count(&pool, &fork.id).await, 0);
}
