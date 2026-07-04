//! A system-prompt change appends a passive `system` history notice — no
//! inbox message, no triggered turn.
//!
//! Contract: `PUT /settings/system-prompt` (changed value) notices every
//! non-terminated agent; no-op PUT notices nobody. `PUT /agents/{id}` with a
//! changed `system_prompt` notices only that agent; else nothing.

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

/// Sysprompt notice fragment — distinct from the rename notice (also `system`).
const SYSPROMPT_NOTICE_FRAGMENT: &str = "Your instructions were updated";

/// Count only the sysprompt-changed notices (a subset of `system` rows).
async fn sysprompt_notice_count(pool: &sqlx::SqlitePool, agent_id: &str) -> usize {
    db::get_history_entries(pool, agent_id, 1000, 0, HistoryOrder::Asc)
        .await
        .unwrap()
        .into_iter()
        .filter(|e| e.get("from").and_then(|f| f.as_str()) == Some("system"))
        .filter(|e| e.to_string().contains(SYSPROMPT_NOTICE_FRAGMENT))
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

/// Notice must never make the agent dispatch-ready (no inbox row → no turn).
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
    assert_not_dispatch_ready(&pool, &a.id).await;
    assert_not_dispatch_ready(&pool, &b.id).await;
}

#[tokio::test]
async fn unchanged_global_addendum_notifies_nobody() {
    let (app, pool, cookie) = crate::common::test_app_authed().await;
    let a = crate::common::create_test_agent(&pool, "alpha", None).await;

    let resp = put_json(
        app.clone(),
        SYSTEM_PROMPT_URI,
        &cookie,
        serde_json::json!({ "value": "Always be terse." }),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(history_notice_count(&pool, &a.id).await, 1);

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

    // Simulate a turn so the clear isn't deduped against the prior notice.
    let reply = genai::chat::ChatMessage::assistant("Understood.");
    db::append_history_message(&pool, &a.id, &reply, None, Some("self"))
        .await
        .unwrap();

    // Clear back to empty — non-empty → "" still counts as a change.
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
    // Mark as ephemeral fork; fan-out filters on ephemeral_parent_id.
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

    // Notice emits display-only `agent.history_updated`, never `message.sent`
    // (reserved for inbox messages — would look like a pending turn).
    // SSE identity fields mirror the persisted row: `seq` == rowid, `created_at` ==
    // stored timestamp (not a re-stamped emit-time value that could break client dedup).
    let (row_seq, row_created_at): (i64, i64) =
        sqlx::query_as("SELECT rowid, created_at FROM agent_history WHERE agent_id = ?")
            .bind(&agent.id)
            .fetch_one(&pool)
            .await
            .unwrap();

    let mut saw_history = false;
    while let Ok(event) = rx.try_recv() {
        match event {
            SystemEvent::AgentHistoryUpdated { agent_id, entry } if agent_id == agent.id => {
                assert_eq!(entry.get("from").and_then(|f| f.as_str()), Some("system"));
                assert_eq!(
                    entry.get("seq").and_then(|s| s.as_i64()),
                    Some(row_seq),
                    "SSE seq must be the persisted rowid"
                );
                assert_eq!(
                    entry.get("created_at").and_then(|c| c.as_i64()),
                    Some(row_created_at),
                    "SSE created_at must equal the persisted row's timestamp"
                );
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

/// Latest history row's `(rowid, created_at)` for an agent — the identity the
/// SSE emit must mirror.
async fn latest_row_identity(pool: &sqlx::SqlitePool, agent_id: &str) -> (i64, i64) {
    sqlx::query_as(
        "SELECT rowid, created_at FROM agent_history WHERE agent_id = ? ORDER BY rowid DESC LIMIT 1",
    )
    .bind(agent_id)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// Drain the broadcast channel; return the last `agent.history_updated` entry
/// for `agent_id` (panics if none), failing loud on any `message.sent` (a
/// display-only notice must never look like an inbox message).
fn last_history_entry_no_message_sent(
    rx: &mut tokio::sync::broadcast::Receiver<SystemEvent>,
    agent_id: &str,
) -> serde_json::Value {
    let mut last = None;
    while let Ok(event) = rx.try_recv() {
        match event {
            SystemEvent::AgentHistoryUpdated { agent_id: a, entry } if a == agent_id => {
                last = Some(entry);
            }
            SystemEvent::MessageSent { to, .. } if to == agent_id => {
                panic!("notice must not emit message.sent");
            }
            _ => {}
        }
    }
    last.unwrap_or_else(|| panic!("expected an agent.history_updated SSE event for {agent_id}"))
}

/// Assert an SSE entry's identity fields mirror the persisted row verbatim.
fn assert_row_identity(entry: &serde_json::Value, seq: i64, created_at: i64) {
    assert_eq!(
        entry.get("seq").and_then(|s| s.as_i64()),
        Some(seq),
        "SSE seq must be the persisted rowid"
    );
    assert_eq!(
        entry.get("created_at").and_then(|c| c.as_i64()),
        Some(created_at),
        "SSE created_at must equal the persisted row's timestamp"
    );
    assert_eq!(entry.get("from").and_then(|f| f.as_str()), Some("system"));
}

/// Rename notice (crud.rs emit path): the display-only `agent.history_updated`
/// carries the persisted row's `seq`/`created_at`, not re-stamped emit-time values.
#[tokio::test]
async fn rename_notice_emits_history_updated_sse_with_row_identity() {
    let (app, pool, events_tx) = crate::common::test_app_with_events().await;
    let mut rx = events_tx.subscribe();
    let cookie = crate::common::make_test_cookie(&app, "sse-tester")
        .await
        .unwrap();
    let agent = crate::common::create_test_agent(&pool, "alpha", None).await;

    let resp = put_json(
        app.clone(),
        &format!("/api/v1/agents/{}", agent.id),
        &cookie,
        serde_json::json!({ "title": "alpha-renamed" }),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);

    let (seq, created_at) = latest_row_identity(&pool, &agent.id).await;
    let entry = last_history_entry_no_message_sent(&mut rx, &agent.id);
    assert_row_identity(&entry, seq, created_at);
}

/// Per-agent system-prompt notice (settings.rs emit path, triggered by a
/// `PUT /agents/{id}` system_prompt change): identity fields mirror the row.
#[tokio::test]
async fn per_agent_prompt_notice_emits_history_updated_sse_with_row_identity() {
    let (app, pool, events_tx) = crate::common::test_app_with_events().await;
    let mut rx = events_tx.subscribe();
    let cookie = crate::common::make_test_cookie(&app, "sse-tester")
        .await
        .unwrap();
    let agent = crate::common::create_test_agent(&pool, "alpha", None).await;

    let resp = put_json(
        app.clone(),
        &format!("/api/v1/agents/{}", agent.id),
        &cookie,
        serde_json::json!({ "system_prompt": "You speak only in haiku." }),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);

    let (seq, created_at) = latest_row_identity(&pool, &agent.id).await;
    let entry = last_history_entry_no_message_sent(&mut rx, &agent.id);
    assert_row_identity(&entry, seq, created_at);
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

    let resp = put_json(
        app.clone(),
        &format!("/api/v1/agents/{}", target.id),
        &cookie,
        serde_json::json!({ "system_prompt": "Speak in haiku." }),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(history_notice_count(&pool, &target.id).await, 0);

    // Omitting system_prompt (role-only PUT) appends no notice.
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
    // None → "" normalizes to a no-op, so no notice (locks None↔"" boundary).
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
    // Direct PUT on a fork appends no notice — parity with global fan-out.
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

#[tokio::test]
async fn back_to_back_changes_without_turn_dedup_to_one_notice() {
    // Two changes before any turn append exactly ONE notice — the second sees
    // the first as the latest history row and skips.
    let (app, pool, cookie) = crate::common::test_app_authed().await;
    let a = crate::common::create_test_agent(&pool, "alpha", None).await;

    let resp = put_json(
        app.clone(),
        SYSTEM_PROMPT_URI,
        &cookie,
        serde_json::json!({ "value": "First rule." }),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(sysprompt_notice_count(&pool, &a.id).await, 1);

    // A second, genuinely different value — still deduped because no turn ran.
    let resp = put_json(
        app.clone(),
        SYSTEM_PROMPT_URI,
        &cookie,
        serde_json::json!({ "value": "Second rule." }),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        sysprompt_notice_count(&pool, &a.id).await,
        1,
        "back-to-back identical notices must dedup to one"
    );
    assert_not_dispatch_ready(&pool, &a.id).await;
}

#[tokio::test]
async fn change_after_a_turn_appends_a_second_notice() {
    // A turn puts a newer `self` row on top, so the next change appends again.
    let (app, pool, cookie) = crate::common::test_app_authed().await;
    let a = crate::common::create_test_agent(&pool, "alpha", None).await;

    let resp = put_json(
        app.clone(),
        SYSTEM_PROMPT_URI,
        &cookie,
        serde_json::json!({ "value": "First rule." }),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(sysprompt_notice_count(&pool, &a.id).await, 1);

    let reply = genai::chat::ChatMessage::assistant("Understood.");
    db::append_history_message(&pool, &a.id, &reply, None, Some("self"))
        .await
        .unwrap();

    let resp = put_json(
        app.clone(),
        SYSTEM_PROMPT_URI,
        &cookie,
        serde_json::json!({ "value": "Second rule." }),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        sysprompt_notice_count(&pool, &a.id).await,
        2,
        "a change after a turn must append a fresh notice"
    );
}

#[tokio::test]
async fn change_after_intervening_rename_notice_appends_again() {
    // An intervening rename notice isn't a sysprompt notice — no dedup.
    let (app, pool, cookie) = crate::common::test_app_authed().await;
    let a = crate::common::create_test_agent(&pool, "alpha", None).await;

    let resp = put_json(
        app.clone(),
        SYSTEM_PROMPT_URI,
        &cookie,
        serde_json::json!({ "value": "First rule." }),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(sysprompt_notice_count(&pool, &a.id).await, 1);

    // Rename the agent — appends a (different) `system` notice on top.
    let resp = put_json(
        app.clone(),
        &format!("/api/v1/agents/{}", a.id),
        &cookie,
        serde_json::json!({ "title": "alpha-renamed" }),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);

    // Latest row is the rename notice, so a second sysprompt notice appends.
    let resp = put_json(
        app.clone(),
        SYSTEM_PROMPT_URI,
        &cookie,
        serde_json::json!({ "value": "Second rule." }),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        sysprompt_notice_count(&pool, &a.id).await,
        2,
        "dedup must only fire on an immediately-preceding identical notice"
    );
}
