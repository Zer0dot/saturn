//! Tests for ephemeral-question forks.
//!
//! Coverage groups:
//!   - Schema + db model: `create_ephemeral_agent` round-trips
//!     `ephemeral_parent_id` and `ephemeral_history_snapshot_rowid`; the
//!     forced-flag shape (auto_terminate_after_callback=true,
//!     idle_timeout_secs=Some(0)) survives the trip.
//!   - Revival guard: `is_revivable` returns false for ephemeral forks, true
//!     for persistent agents, false for unknown ids.
//!   - Lifecycle cascade: `maybe_auto_terminate_after_callback` fires on
//!     FAILED as well as FULFILLED. When an ephemeral agent terminates,
//!     `fail_outgoing_asks` fails its outbound asks and the cascade walks
//!     down the chain via the auto-terminate hook on each callback's
//!     `to_agent`. Persistent agents skip the cascade.
//!   - Virtual history seeding: forks see parent rows up to the snapshot
//!     rowid (trimmed of trailing non-self/non-system) + own rows.
//!   - `ask_agent` tool: registered, schema-validated, description
//!     distinguishes it from `send_message`, fork inherits target identity
//!     for prompt-cache stability, target's permanent history is untouched.
//!   - Discoverability filters: forks are excluded from `get_agent_by_title`
//!     and `search_agents` so other agents can't accidentally route to them.
//!   - Cleanup: a fork can be terminated cleanly at any partial-setup state.

use saturn::config::WorkspaceConfig;
use saturn::db::{self, AgentStatus};
use saturn::events::SystemEvent;
use saturn::lifecycle;
use tokio::sync::broadcast;

use crate::common::test_pool;

fn workspace_disabled() -> WorkspaceConfig {
    WorkspaceConfig {
        enabled: false,
        root: "/tmp/saturn-test-workspace".into(),
    }
}

/// Build an ephemeral fork whose spawn callback is pinned. Used in cascade tests.
async fn build_pinned_fork(
    pool: &sqlx::SqlitePool,
    title: &str,
    asker_id: &str,
    target_id: &str,
) -> (db::Agent, db::Callback) {
    let fork = db::create_ephemeral_agent(
        pool,
        title,
        None,
        Some(asker_id),
        None,
        None,
        None,
        None,
        target_id,
        None,
    )
    .await
    .unwrap();
    let cb = db::create_callback(
        pool,
        &db::MessageSender::Agent(asker_id.to_string()),
        Some(&fork.id),
        30,
        None,
        None,
        None,
        None,
        None,
        None,
    )
    .await
    .unwrap();
    db::set_agent_spawn_callback_id(pool, &fork.id, &cb.id)
        .await
        .unwrap();
    (fork, cb)
}

#[tokio::test]
async fn create_ephemeral_agent_round_trips_fields() {
    let pool = test_pool().await;

    let parent = db::create_agent(&pool, "target", None, None, None, None, None, None, false)
        .await
        .unwrap();

    let fork = db::create_ephemeral_agent(
        &pool,
        "target (ephemeral)",
        None,
        Some(&parent.id),
        None,
        None,
        None,
        None,
        &parent.id,
        Some(42_i64),
    )
    .await
    .unwrap();

    // In-memory values are correct.
    assert_eq!(
        fork.ephemeral_parent_id.as_deref(),
        Some(parent.id.as_str())
    );
    assert_eq!(fork.ephemeral_history_snapshot_rowid, Some(42_i64));
    assert!(fork.auto_terminate_after_callback);
    assert_eq!(fork.idle_timeout_secs, Some(0));

    // Re-fetched from DB matches.
    let reread = db::get_agent(&pool, &fork.id).await.unwrap().unwrap();
    assert_eq!(
        reread.ephemeral_parent_id.as_deref(),
        Some(parent.id.as_str())
    );
    assert_eq!(reread.ephemeral_history_snapshot_rowid, Some(42_i64));
    assert!(reread.auto_terminate_after_callback);
    assert_eq!(reread.idle_timeout_secs, Some(0));
}

#[tokio::test]
async fn create_ephemeral_agent_allows_null_snapshot() {
    // Fork of a target with no history yet — snapshot id is None.
    let pool = test_pool().await;
    let parent = db::create_agent(
        &pool,
        "fresh-target",
        None,
        None,
        None,
        None,
        None,
        None,
        false,
    )
    .await
    .unwrap();

    let fork = db::create_ephemeral_agent(
        &pool,
        "fork",
        None,
        Some(&parent.id),
        None,
        None,
        None,
        None,
        &parent.id,
        None,
    )
    .await
    .unwrap();

    assert!(fork.ephemeral_history_snapshot_rowid.is_none());
    let reread = db::get_agent(&pool, &fork.id).await.unwrap().unwrap();
    assert!(reread.ephemeral_history_snapshot_rowid.is_none());
}

#[tokio::test]
async fn create_agent_leaves_ephemeral_fields_null() {
    // Normal agent creation must not accidentally set the ephemeral fields.
    let pool = test_pool().await;
    let a = db::create_agent(
        &pool,
        "persistent",
        None,
        None,
        None,
        None,
        None,
        None,
        false,
    )
    .await
    .unwrap();
    assert!(a.ephemeral_parent_id.is_none());
    assert!(a.ephemeral_history_snapshot_rowid.is_none());

    let reread = db::get_agent(&pool, &a.id).await.unwrap().unwrap();
    assert!(reread.ephemeral_parent_id.is_none());
    assert!(reread.ephemeral_history_snapshot_rowid.is_none());
}

#[tokio::test]
async fn is_revivable_rejects_ephemeral_forks() {
    let pool = test_pool().await;
    let parent = db::create_agent(&pool, "parent", None, None, None, None, None, None, false)
        .await
        .unwrap();
    let fork = db::create_ephemeral_agent(
        &pool,
        "fork",
        None,
        Some(&parent.id),
        None,
        None,
        None,
        None,
        &parent.id,
        None,
    )
    .await
    .unwrap();

    assert!(
        db::is_revivable(&pool, &parent.id).await.unwrap(),
        "persistent agents must be revivable"
    );
    assert!(
        !db::is_revivable(&pool, &fork.id).await.unwrap(),
        "ephemeral forks must NOT be revivable — locks the contract for the future revive feature"
    );
}

#[tokio::test]
async fn is_revivable_returns_false_for_unknown_agent() {
    let pool = test_pool().await;
    assert!(!db::is_revivable(&pool, "no-such-agent").await.unwrap());
}

// ============================================================================
// Lifecycle: auto-terminate on FAILED + ephemeral asker-cascade
// ============================================================================

#[tokio::test]
async fn maybe_auto_terminate_fires_on_failed_callback() {
    // Out-of-band: an ephemeral fork's spawn callback gets failed (via direct db
    // call, simulating any path that fails a callback without going through
    // lifecycle::terminate — e.g. the message-deletion-rejects-callback path).
    // The fork must auto-terminate on its next hook fire, the same way it would
    // on fulfillment.
    let pool = test_pool().await;
    let (tx, _rx) = broadcast::channel(16);
    let ws = workspace_disabled();

    let asker = db::create_agent(&pool, "asker", None, None, None, None, None, None, false)
        .await
        .unwrap();
    let (fork, cb) = build_pinned_fork(&pool, "fork", &asker.id, &asker.id).await;

    // Fail the callback out-of-band, then fire the hook (this is what the
    // api/messages.rs change does after fail_callback).
    db::fail_callback(&pool, &cb.id, "message_deleted")
        .await
        .unwrap();
    let fired = lifecycle::maybe_auto_terminate_after_callback(
        &pool,
        &tx,
        &ws,
        &crate::common::empty_interrupt_map(),
        &fork.id,
        &cb.id,
    )
    .await
    .unwrap();

    assert!(
        fired,
        "auto-terminate hook must fire when spawn callback fails"
    );
    let reread = db::get_agent(&pool, &fork.id).await.unwrap().unwrap();
    assert_eq!(reread.status, AgentStatus::Terminated);
}

#[tokio::test]
async fn cascade_unwinds_under_ephemeral_terminate() {
    // A (ephemeral) has a pending ask to F (ephemeral). Terminate A. F should
    // auto-terminate via the cascade: fail_outgoing_asks(A) fails A→F callback,
    // F's auto-terminate hook fires because that callback is F's spawn callback.
    let pool = test_pool().await;
    let (tx, _rx) = broadcast::channel(16);
    let ws = workspace_disabled();

    // Pretend A is itself an ephemeral fork (we don't need a real grandparent —
    // ephemeral_parent_id just needs to point to *some* agent for the gate).
    let stub_target = db::create_agent(&pool, "stub", None, None, None, None, None, None, false)
        .await
        .unwrap();
    let a = db::create_ephemeral_agent(
        &pool,
        "A",
        None,
        None,
        None,
        None,
        None,
        None,
        &stub_target.id,
        None,
    )
    .await
    .unwrap();

    let (f, _) = build_pinned_fork(&pool, "F", &a.id, &stub_target.id).await;

    let outcome = lifecycle::terminate(
        &pool,
        &tx,
        &ws,
        &crate::common::empty_interrupt_map(),
        &a.id,
        "test",
    )
    .await
    .unwrap();
    assert!(outcome.transitioned);
    assert_eq!(
        outcome.outgoing_asks_failed, 1,
        "A had one outgoing ask to F; cascade must have failed it"
    );

    let f_after = db::get_agent(&pool, &f.id).await.unwrap().unwrap();
    assert_eq!(
        f_after.status,
        AgentStatus::Terminated,
        "F must cascade-terminate when its asker A (ephemeral) terminates"
    );
}

#[tokio::test]
async fn cascade_skips_when_dying_agent_is_persistent() {
    // A (PERSISTENT) has a pending ask to F (ephemeral). Terminate A. F must
    // NOT auto-terminate — fail_outgoing_asks is gated on the dying agent being
    // ephemeral, so F's spawn callback stays pending and F lives on. This
    // preserves existing behavior for non-ephemeral agents.
    let pool = test_pool().await;
    let (tx, _rx) = broadcast::channel(16);
    let ws = workspace_disabled();

    let stub_target = db::create_agent(&pool, "stub", None, None, None, None, None, None, false)
        .await
        .unwrap();
    let a = db::create_agent(&pool, "A", None, None, None, None, None, None, false)
        .await
        .unwrap();

    let (f, _) = build_pinned_fork(&pool, "F", &a.id, &stub_target.id).await;

    let outcome = lifecycle::terminate(
        &pool,
        &tx,
        &ws,
        &crate::common::empty_interrupt_map(),
        &a.id,
        "test",
    )
    .await
    .unwrap();
    assert!(outcome.transitioned);
    assert_eq!(
        outcome.outgoing_asks_failed, 0,
        "persistent A must not trigger the outgoing-asks cascade"
    );

    let f_after = db::get_agent(&pool, &f.id).await.unwrap().unwrap();
    assert_eq!(
        f_after.status,
        AgentStatus::Idle,
        "F must remain Idle when its persistent asker terminates"
    );
}

#[tokio::test]
async fn fail_outgoing_asks_emits_callback_failed_events() {
    // The cascade must surface CallbackFailed SSE events with reason
    // 'asker_terminated' so the visualizer can render the unwinding chain.
    let pool = test_pool().await;
    let (tx, mut rx) = broadcast::channel(64);
    let ws = workspace_disabled();

    let stub_target = db::create_agent(&pool, "stub", None, None, None, None, None, None, false)
        .await
        .unwrap();
    let a = db::create_ephemeral_agent(
        &pool,
        "A",
        None,
        None,
        None,
        None,
        None,
        None,
        &stub_target.id,
        None,
    )
    .await
    .unwrap();
    let (_f, cb) = build_pinned_fork(&pool, "F", &a.id, &stub_target.id).await;

    lifecycle::terminate(
        &pool,
        &tx,
        &ws,
        &crate::common::empty_interrupt_map(),
        &a.id,
        "test",
    )
    .await
    .unwrap();

    let mut saw_asker_terminated = false;
    while let Ok(ev) = rx.try_recv() {
        if let SystemEvent::CallbackFailed { id, reason } = ev {
            if id == cb.id && reason == "asker_terminated" {
                saw_asker_terminated = true;
            }
        }
    }
    assert!(
        saw_asker_terminated,
        "CallbackFailed with reason 'asker_terminated' must be emitted for the cascaded callback"
    );
}

#[tokio::test]
async fn fail_outgoing_asks_writes_callback_failed_message_to_responder_inbox() {
    // `fail_outgoing_asks` inserts a `callback_failed` row into the responder's
    // inbox so the responder sees the cascade in-band (not just via SSE). The
    // existing event-only assertion would still pass if a future SQL typo
    // dropped the INSERT; this test locks the message-side behavior.
    let pool = test_pool().await;
    let (tx, _rx) = broadcast::channel(64);
    let ws = workspace_disabled();

    let responder = db::create_agent(
        &pool,
        "responder",
        None,
        None,
        None,
        None,
        None,
        None,
        false,
    )
    .await
    .unwrap();
    let asker = db::create_ephemeral_agent(
        &pool,
        "asker",
        None,
        None,
        None,
        None,
        None,
        None,
        &responder.id,
        None,
    )
    .await
    .unwrap();
    let cb = db::create_callback(
        &pool,
        &db::MessageSender::Agent(asker.id.clone()),
        Some(&responder.id),
        30,
        None,
        Some("Q?"),
        None,
        None,
        None,
        None,
    )
    .await
    .unwrap();
    db::set_agent_spawn_callback_id(&pool, &asker.id, &cb.id)
        .await
        .unwrap();

    lifecycle::terminate(
        &pool,
        &tx,
        &ws,
        &crate::common::empty_interrupt_map(),
        &asker.id,
        "test",
    )
    .await
    .unwrap();

    // Lock both presence AND sender attribution. Without binding
    // sender_kind/sender_id the row would fall to DEFAULT 'user' + NULL and
    // misrender in the responder's history as "From: unknown user".
    let row: (String, Option<String>) = sqlx::query_as(
        "SELECT sender_kind, sender_id FROM messages
         WHERE to_agent = ? AND callback_id = ? AND msg_type = 'callback_failed'",
    )
    .bind(&responder.id)
    .bind(&cb.id)
    .fetch_one(&pool)
    .await
    .expect("fail_outgoing_asks must insert a callback_failed message into the responder's inbox");
    assert_eq!(
        row.0, "agent",
        "cascade message sender_kind must be 'agent'"
    );
    assert_eq!(
        row.1.as_deref(),
        Some(asker.id.as_str()),
        "cascade message sender_id must be the dying asker, not NULL"
    );
}

#[tokio::test]
async fn list_agents_for_termination_excludes_agent_with_pending_outbound_ask() {
    // Locks the SQL clause `sender_kind = 'agent' AND sender_id = a.id` in
    // list_agents_for_termination's NOT EXISTS guard. The clause changed shape
    // in the callbacks-table refactor; a typo like `sender_kind = 'user'` would
    // silently let agents with pending outbound asks be auto-terminated,
    // violating the sacred invariant.
    let pool = test_pool().await;
    // Agent with no pending callbacks — should be eligible after the idle window.
    let bare = db::create_agent(&pool, "bare", None, None, None, None, None, None, false)
        .await
        .unwrap();
    let responder = db::create_agent(
        &pool,
        "responder",
        None,
        None,
        None,
        None,
        None,
        None,
        false,
    )
    .await
    .unwrap();
    let asker = db::create_agent(&pool, "asker", None, None, None, None, None, None, false)
        .await
        .unwrap();
    // Pending outbound ask: asker → responder.
    db::create_callback(
        &pool,
        &db::MessageSender::Agent(asker.id.clone()),
        Some(&responder.id),
        30,
        None,
        None,
        None,
        None,
        None,
        None,
    )
    .await
    .unwrap();

    // Force all three agents into a stale idle state so they'd otherwise qualify.
    sqlx::query("UPDATE agents SET status = 'idle', last_activity = 0, idle_timeout_secs = 1")
        .execute(&pool)
        .await
        .unwrap();

    let due = db::list_agents_for_termination(&pool, 1).await.unwrap();
    let due_ids: std::collections::HashSet<_> = due.iter().map(|a| a.id.clone()).collect();

    assert!(
        due_ids.contains(&bare.id),
        "bare agent with no callbacks must be terminable"
    );
    assert!(
        !due_ids.contains(&asker.id),
        "asker with a pending outbound callback must NOT be terminable (sacred invariant)"
    );
    assert!(
        !due_ids.contains(&responder.id),
        "responder with a pending inbound obligation must NOT be terminable"
    );
}

#[tokio::test]
async fn cascade_three_deep_unwinds() {
    // Chain: A (eph) -> F1 (eph) -> F2 (eph). Terminate A; assert F1 and F2
    // both terminate via recursive cascade. F1's terminate must itself fire
    // fail_outgoing_asks (since F1 is ephemeral), cascading to F2.
    let pool = test_pool().await;
    let (tx, _rx) = broadcast::channel(64);
    let ws = workspace_disabled();

    let stub_target = db::create_agent(&pool, "stub", None, None, None, None, None, None, false)
        .await
        .unwrap();
    let a = db::create_ephemeral_agent(
        &pool,
        "A",
        None,
        None,
        None,
        None,
        None,
        None,
        &stub_target.id,
        None,
    )
    .await
    .unwrap();
    let (f1, _) = build_pinned_fork(&pool, "F1", &a.id, &stub_target.id).await;
    let (f2, _) = build_pinned_fork(&pool, "F2", &f1.id, &stub_target.id).await;

    lifecycle::terminate(
        &pool,
        &tx,
        &ws,
        &crate::common::empty_interrupt_map(),
        &a.id,
        "test",
    )
    .await
    .unwrap();

    let f1_after = db::get_agent(&pool, &f1.id).await.unwrap().unwrap();
    let f2_after = db::get_agent(&pool, &f2.id).await.unwrap().unwrap();
    assert_eq!(f1_after.status, AgentStatus::Terminated, "F1 must cascade");
    assert_eq!(
        f2_after.status,
        AgentStatus::Terminated,
        "F2 must cascade through F1"
    );
}

// ============================================================================
// Executor: virtual history seeding + trailing-prompt trim
// ============================================================================
//
// These tests drive `get_history_messages` directly. They exercise the union
// shape (parent rows up to snapshot + own rows), the trailing-non-self trim,
// the empty-parent edge case, and the compaction-doesn't-touch-parent contract.
// The seeding mechanism is what makes `ask_agent` cheap: forks inherit context
// without copying, and the parent's history is untouched by the fork's
// activity.

use genai::chat::{ChatMessage, ChatRole, MessageContent};

/// Build a minimal ChatMessage with the given role and text. The role is
/// what we'll assert on — the executor uses `ChatRole::User` for incoming
/// messages, `ChatRole::Assistant` for the LLM's own output, etc.
fn msg(role: ChatRole, text: &str) -> ChatMessage {
    ChatMessage {
        role,
        content: MessageContent::from_text(text),
        options: None,
    }
}

#[tokio::test]
async fn get_latest_history_rowid_returns_none_for_empty() {
    let pool = test_pool().await;
    let a = db::create_agent(&pool, "empty", None, None, None, None, None, None, false)
        .await
        .unwrap();
    assert!(db::get_latest_history_rowid(&pool, &a.id)
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn get_latest_history_rowid_returns_max_after_appends() {
    let pool = test_pool().await;
    let a = db::create_agent(&pool, "writer", None, None, None, None, None, None, false)
        .await
        .unwrap();
    db::append_history_message(&pool, &a.id, &msg(ChatRole::User, "1"), None, Some("user"))
        .await
        .unwrap();
    db::append_history_message(
        &pool,
        &a.id,
        &msg(ChatRole::Assistant, "2"),
        None,
        Some("self"),
    )
    .await
    .unwrap();
    db::append_history_message(&pool, &a.id, &msg(ChatRole::User, "3"), None, Some("user"))
        .await
        .unwrap();
    let rowid = db::get_latest_history_rowid(&pool, &a.id).await.unwrap();
    assert!(
        rowid.is_some_and(|r| r > 0),
        "MAX(rowid) over non-empty history must return a positive id"
    );
}

#[tokio::test]
async fn fork_inherits_parent_history_clean_tail() {
    // Parent has rows ending in 'self' (turn just completed). Fork sees all
    // parent rows + any own rows it has accumulated.
    let pool = test_pool().await;
    let parent = db::create_agent(&pool, "P", None, None, None, None, None, None, false)
        .await
        .unwrap();
    db::append_history_message(
        &pool,
        &parent.id,
        &msg(ChatRole::User, "q1"),
        None,
        Some("user"),
    )
    .await
    .unwrap();
    db::append_history_message(
        &pool,
        &parent.id,
        &msg(ChatRole::Assistant, "a1"),
        None,
        Some("self"),
    )
    .await
    .unwrap();

    let snap = db::get_latest_history_rowid(&pool, &parent.id)
        .await
        .unwrap();
    let fork = db::create_ephemeral_agent(
        &pool, "F", None, None, None, None, None, None, &parent.id, snap,
    )
    .await
    .unwrap();

    let history = db::get_history_messages(&pool, &fork.id).await.unwrap();
    assert_eq!(
        history.len(),
        2,
        "fork must see both parent rows ('q1', 'a1')"
    );
    assert_eq!(history[0].role, ChatRole::User);
    assert_eq!(history[1].role, ChatRole::Assistant);
}

#[tokio::test]
async fn fork_history_bounded_by_snapshot() {
    // Rows inserted into parent AFTER fork creation are invisible to the fork
    // — this is the mid-turn snapshot semantic (executor writes happen at turn
    // boundaries, fork snapshots at creation-time max rowid).
    let pool = test_pool().await;
    let parent = db::create_agent(&pool, "P", None, None, None, None, None, None, false)
        .await
        .unwrap();
    db::append_history_message(
        &pool,
        &parent.id,
        &msg(ChatRole::Assistant, "pre"),
        None,
        Some("self"),
    )
    .await
    .unwrap();

    let snap = db::get_latest_history_rowid(&pool, &parent.id)
        .await
        .unwrap();
    let fork = db::create_ephemeral_agent(
        &pool, "F", None, None, None, None, None, None, &parent.id, snap,
    )
    .await
    .unwrap();

    // Parent keeps going after fork
    db::append_history_message(
        &pool,
        &parent.id,
        &msg(ChatRole::Assistant, "post"),
        None,
        Some("self"),
    )
    .await
    .unwrap();

    let history = db::get_history_messages(&pool, &fork.id).await.unwrap();
    assert_eq!(
        history.len(),
        1,
        "fork must NOT see post-snapshot parent rows"
    );
}

#[tokio::test]
async fn fork_history_trims_single_trailing_user() {
    // Parent ends in an unanswered 'user' row (target was mid-turn or had a
    // queued message). Fork's view strips it — otherwise the LLM would see
    // two consecutive user-role messages (dangling prompt + fork's question).
    let pool = test_pool().await;
    let parent = db::create_agent(&pool, "P", None, None, None, None, None, None, false)
        .await
        .unwrap();
    db::append_history_message(
        &pool,
        &parent.id,
        &msg(ChatRole::User, "q1"),
        None,
        Some("user"),
    )
    .await
    .unwrap();
    db::append_history_message(
        &pool,
        &parent.id,
        &msg(ChatRole::Assistant, "a1"),
        None,
        Some("self"),
    )
    .await
    .unwrap();
    db::append_history_message(
        &pool,
        &parent.id,
        &msg(ChatRole::User, "dangling-q2"),
        None,
        Some("user"),
    )
    .await
    .unwrap();

    let snap = db::get_latest_history_rowid(&pool, &parent.id)
        .await
        .unwrap();
    let fork = db::create_ephemeral_agent(
        &pool, "F", None, None, None, None, None, None, &parent.id, snap,
    )
    .await
    .unwrap();

    let history = db::get_history_messages(&pool, &fork.id).await.unwrap();
    assert_eq!(
        history.len(),
        2,
        "trailing 'user' row must be stripped; fork sees q1+a1 only"
    );
    assert_eq!(history.last().unwrap().role, ChatRole::Assistant);
}

#[tokio::test]
async fn fork_history_trims_consecutive_trailing_non_self() {
    // Multiple queued/dangling prompts at the end — all stripped, walking back
    // to the most recent 'self' row.
    let pool = test_pool().await;
    let parent = db::create_agent(&pool, "P", None, None, None, None, None, None, false)
        .await
        .unwrap();
    db::append_history_message(
        &pool,
        &parent.id,
        &msg(ChatRole::Assistant, "a1"),
        None,
        Some("self"),
    )
    .await
    .unwrap();
    for i in 0..3 {
        db::append_history_message(
            &pool,
            &parent.id,
            &msg(ChatRole::User, &format!("q{}", i)),
            None,
            Some("user"),
        )
        .await
        .unwrap();
    }
    let snap = db::get_latest_history_rowid(&pool, &parent.id)
        .await
        .unwrap();
    let fork = db::create_ephemeral_agent(
        &pool, "F", None, None, None, None, None, None, &parent.id, snap,
    )
    .await
    .unwrap();

    let history = db::get_history_messages(&pool, &fork.id).await.unwrap();
    assert_eq!(
        history.len(),
        1,
        "all 3 trailing users stripped; only the 'self' a1 survives"
    );
    assert_eq!(history[0].role, ChatRole::Assistant);
}

#[tokio::test]
async fn fork_history_keeps_trailing_system() {
    // System-labeled rows are preserved at the tail (load-bearing for credential
    // redaction markers, etc.). Trim only drops non-self non-system.
    let pool = test_pool().await;
    let parent = db::create_agent(&pool, "P", None, None, None, None, None, None, false)
        .await
        .unwrap();
    db::append_history_message(
        &pool,
        &parent.id,
        &msg(ChatRole::Assistant, "a1"),
        None,
        Some("self"),
    )
    .await
    .unwrap();
    db::append_history_message(
        &pool,
        &parent.id,
        &msg(ChatRole::System, "sys-marker"),
        None,
        Some("system"),
    )
    .await
    .unwrap();
    let snap = db::get_latest_history_rowid(&pool, &parent.id)
        .await
        .unwrap();
    let fork = db::create_ephemeral_agent(
        &pool, "F", None, None, None, None, None, None, &parent.id, snap,
    )
    .await
    .unwrap();

    let history = db::get_history_messages(&pool, &fork.id).await.unwrap();
    assert_eq!(history.len(), 2, "trailing 'system' row preserved");
}

#[tokio::test]
async fn fork_with_no_parent_history_seeds_empty() {
    // Target with zero history → fork's seeded history is empty. Fork's own
    // rows (none here) follow. End state: empty Vec.
    let pool = test_pool().await;
    let parent = db::create_agent(&pool, "P", None, None, None, None, None, None, false)
        .await
        .unwrap();
    let snap = db::get_latest_history_rowid(&pool, &parent.id)
        .await
        .unwrap();
    assert!(snap.is_none());
    let fork = db::create_ephemeral_agent(
        &pool, "F", None, None, None, None, None, None, &parent.id, snap,
    )
    .await
    .unwrap();

    let history = db::get_history_messages(&pool, &fork.id).await.unwrap();
    assert!(
        history.is_empty(),
        "no parent rows + no fork rows = empty history"
    );
}

#[tokio::test]
async fn fork_own_rows_appear_after_inherited() {
    // Fork accumulates its own rows during its (one) turn. Those appear AFTER
    // the inherited (trimmed) parent rows in the LLM's view.
    let pool = test_pool().await;
    let parent = db::create_agent(&pool, "P", None, None, None, None, None, None, false)
        .await
        .unwrap();
    db::append_history_message(
        &pool,
        &parent.id,
        &msg(ChatRole::Assistant, "parent-self"),
        None,
        Some("self"),
    )
    .await
    .unwrap();
    let snap = db::get_latest_history_rowid(&pool, &parent.id)
        .await
        .unwrap();
    let fork = db::create_ephemeral_agent(
        &pool, "F", None, None, None, None, None, None, &parent.id, snap,
    )
    .await
    .unwrap();
    // Simulate the fork's turn: incoming question + assistant response
    db::append_history_message(
        &pool,
        &fork.id,
        &msg(ChatRole::User, "fork-q"),
        None,
        Some("user"),
    )
    .await
    .unwrap();
    db::append_history_message(
        &pool,
        &fork.id,
        &msg(ChatRole::Assistant, "fork-a"),
        None,
        Some("self"),
    )
    .await
    .unwrap();

    let history = db::get_history_messages(&pool, &fork.id).await.unwrap();
    assert_eq!(history.len(), 3);
    assert_eq!(history[0].role, ChatRole::Assistant); // parent-self
    assert_eq!(history[1].role, ChatRole::User); // fork-q
    assert_eq!(history[2].role, ChatRole::Assistant); // fork-a
}

#[tokio::test]
async fn compaction_on_fork_does_not_touch_parent_history() {
    // Compaction replaces an agent's own rows with a summary. For a fork,
    // this MUST leave parent's rows untouched — the inherited view is read-only
    // from the fork's perspective. This is what makes virtual seeding cheap
    // and safe.
    let pool = test_pool().await;
    let parent = db::create_agent(&pool, "P", None, None, None, None, None, None, false)
        .await
        .unwrap();
    db::append_history_message(
        &pool,
        &parent.id,
        &msg(ChatRole::Assistant, "p1"),
        None,
        Some("self"),
    )
    .await
    .unwrap();
    db::append_history_message(
        &pool,
        &parent.id,
        &msg(ChatRole::Assistant, "p2"),
        None,
        Some("self"),
    )
    .await
    .unwrap();
    let parent_count_before: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM agent_history WHERE agent_id = ?")
            .bind(&parent.id)
            .fetch_one(&pool)
            .await
            .unwrap();

    let snap = db::get_latest_history_rowid(&pool, &parent.id)
        .await
        .unwrap();
    let fork = db::create_ephemeral_agent(
        &pool, "F", None, None, None, None, None, None, &parent.id, snap,
    )
    .await
    .unwrap();
    db::append_history_message(
        &pool,
        &fork.id,
        &msg(ChatRole::Assistant, "fork-work"),
        None,
        Some("self"),
    )
    .await
    .unwrap();

    // Compact the fork (deletes the fork's own rows, inserts a summary).
    let summary = msg(ChatRole::System, "compacted");
    db::replace_history_with_summary(&pool, &fork.id, &summary)
        .await
        .unwrap();

    let parent_count_after: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM agent_history WHERE agent_id = ?")
            .bind(&parent.id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        parent_count_before, parent_count_after,
        "compacting a fork must NOT delete the parent's rows"
    );

    // Fork still sees parent's rows + its new summary row.
    let history = db::get_history_messages(&pool, &fork.id).await.unwrap();
    assert_eq!(
        history.len(),
        3,
        "post-compaction fork view: 2 inherited parent rows + 1 summary"
    );
}

#[tokio::test]
async fn persistent_agent_history_load_is_unchanged() {
    // Regression: persistent agents (ephemeral_parent_id IS NULL) go through
    // the same code path but the ephemeral branch is skipped. Make sure the
    // own-rows-only behavior is preserved.
    let pool = test_pool().await;
    let a = db::create_agent(
        &pool,
        "persistent",
        None,
        None,
        None,
        None,
        None,
        None,
        false,
    )
    .await
    .unwrap();
    db::append_history_message(&pool, &a.id, &msg(ChatRole::User, "q"), None, Some("user"))
        .await
        .unwrap();
    db::append_history_message(
        &pool,
        &a.id,
        &msg(ChatRole::Assistant, "a"),
        None,
        Some("self"),
    )
    .await
    .unwrap();

    let history = db::get_history_messages(&pool, &a.id).await.unwrap();
    assert_eq!(history.len(), 2);
    assert_eq!(history[0].role, ChatRole::User);
    assert_eq!(history[1].role, ChatRole::Assistant);
}

// ============================================================================
// `ask_agent` tool: registration + behavioral contract
// ============================================================================
//
// Constructing a full `ToolContext` in tests is heavy (cribbed approach from
// tests/tools_create_schedule.rs and siblings). What we lock here:
//   1. The tool is registered in both builtin_tool_names() and
//      get_tool_definitions() — without this, the dispatcher can't route to
//      it AND `validate_tool_name` would let collisions through.
//   2. The description carries the load-bearing distinction (read-only query
//      vs state-changing send_message) — agents skim tool descriptions, so if
//      this phrasing weakens, the routing-level choice drifts.
//   3. The schema requires target_agent_id + question — without this the LLM
//      can call ask_agent with just one and the failure is at exec time.
//   4. The fork-creation semantics (target identity inheritance, system marker
//      row, snapshot rowid) match what the tool produces. Exercised by calling
//      the same db ops the tool calls.

#[test]
fn ask_agent_tool_is_registered() {
    let names = saturn::tools::builtin_tool_names();
    assert!(
        names.contains(&"ask_agent"),
        "ask_agent must appear in builtin_tool_names() — otherwise validate_tool_name lets external tools collide on the name"
    );
    let defs = saturn::tools::get_tool_definitions();
    assert!(
        defs.iter().any(|t| t.name.as_str() == "ask_agent"),
        "ask_agent must appear in get_tool_definitions() — otherwise the LLM never sees it"
    );
}

#[test]
fn ask_agent_description_distinguishes_from_send_message() {
    let defs = saturn::tools::get_tool_definitions();
    let t = defs
        .iter()
        .find(|t| t.name.as_str() == "ask_agent")
        .expect("ask_agent must be registered");
    let desc = t.description.as_deref().unwrap_or("");

    // Without these terms the routing-level choice (ask_agent vs send_message)
    // drifts on every description rewrite. Lock the load-bearing phrasing.
    assert!(
        desc.contains("send_message"),
        "ask_agent description must name send_message as the alternative for state-changing communication"
    );
    assert!(
        desc.contains("terminates") || desc.contains("ephemeral") || desc.contains("one turn"),
        "ask_agent description must signal the fork is short-lived: {desc}"
    );
    assert!(
        desc.to_lowercase().contains("retain") || desc.to_lowercase().contains("history"),
        "ask_agent description must signal target's history isn't affected: {desc}"
    );
}

#[test]
fn ask_agent_schema_requires_target_and_question() {
    let defs = saturn::tools::get_tool_definitions();
    let t = defs
        .iter()
        .find(|t| t.name.as_str() == "ask_agent")
        .expect("ask_agent must be registered");
    let schema = serde_json::to_value(&t.schema).expect("schema serializable");
    let required = schema
        .get("required")
        .and_then(|v| v.as_array())
        .expect("required array");
    let required_names: Vec<&str> = required.iter().filter_map(|v| v.as_str()).collect();
    assert!(required_names.contains(&"target_agent"));
    assert!(required_names.contains(&"question"));
}

#[tokio::test]
async fn fork_inherits_target_identity_for_prompt_cache_stability() {
    // Critical for prompt caching: forks must produce byte-identical system
    // prompts to their target (modulo agent-id, which build_system_prompt
    // doesn't bake into the prompt body). The fields that DO appear in the
    // prompt — title, role, workstream, system_prompt, model, parent_id
    // is_none() status — must all match.
    let pool = test_pool().await;
    let target = db::create_agent(
        &pool,
        "specialist",
        Some("researcher"),
        None,
        Some(0),
        Some("system addendum text"),
        Some("powerful"),
        None,
        false,
    )
    .await
    .unwrap();

    let snap = db::get_latest_history_rowid(&pool, &target.id)
        .await
        .unwrap();
    let fork = db::create_ephemeral_agent(
        &pool,
        &target.title,
        target.role.as_deref(),
        target.parent_id.as_deref(),
        target.system_prompt.as_deref(),
        target.model.as_deref(),
        None,
        target.workstream.as_deref(),
        &target.id,
        snap,
    )
    .await
    .unwrap();

    // Identity fields that feed build_system_prompt — must match byte-for-byte.
    assert_eq!(fork.title, target.title);
    assert_eq!(fork.role, target.role);
    assert_eq!(fork.workstream, target.workstream);
    assert_eq!(fork.system_prompt, target.system_prompt);
    assert_eq!(fork.model, target.model);
    assert_eq!(
        fork.parent_id.is_none(),
        target.parent_id.is_none(),
        "fork's parent_id.is_none() must match target's — drives top_level vs spawned directives branch"
    );
    // Ephemeral-specific fields differ as expected.
    assert!(fork.ephemeral_parent_id.is_some());
    assert!(fork.auto_terminate_after_callback);
}

#[tokio::test]
async fn target_history_unchanged_after_fork_creation_flow() {
    // Permanent-history-untouched invariant: the entire ask_agent flow (fork
    // creation, system marker row, callback, queued question message) must
    // leave the target's agent_history row count unchanged. This locks the
    // "the target's permanent history is untouched" property at the schema
    // level — any future write to parent's history during fork setup is a
    // bug, even if it produces "useful" context (use the fork's history
    // instead).
    let pool = test_pool().await;
    let target = db::create_agent(&pool, "target", None, None, None, None, None, None, false)
        .await
        .unwrap();
    db::append_history_message(
        &pool,
        &target.id,
        &msg(ChatRole::Assistant, "preexisting"),
        None,
        Some("self"),
    )
    .await
    .unwrap();
    let before: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM agent_history WHERE agent_id = ?")
        .bind(&target.id)
        .fetch_one(&pool)
        .await
        .unwrap();

    // Simulate the tool's effect path (without the ToolContext-dependent
    // arg parsing + event emission): fork + marker + callback + pin + message.
    let asker = db::create_agent(&pool, "asker", None, None, None, None, None, None, false)
        .await
        .unwrap();
    let snap = db::get_latest_history_rowid(&pool, &target.id)
        .await
        .unwrap();
    let fork = db::create_ephemeral_agent(
        &pool,
        &target.title,
        target.role.as_deref(),
        target.parent_id.as_deref(),
        target.system_prompt.as_deref(),
        target.model.as_deref(),
        None,
        target.workstream.as_deref(),
        &target.id,
        snap,
    )
    .await
    .unwrap();
    let marker = msg(ChatRole::System, "ephemeral marker");
    db::append_history_message(&pool, &fork.id, &marker, None, Some("system"))
        .await
        .unwrap();
    let cb = db::create_callback(
        &pool,
        &db::MessageSender::Agent(asker.id.clone()),
        Some(&fork.id),
        30,
        None,
        Some("Q"),
        None,
        None,
        None,
        None,
    )
    .await
    .unwrap();
    db::set_agent_spawn_callback_id(&pool, &fork.id, &cb.id)
        .await
        .unwrap();
    db::create_message(
        &pool,
        &db::MessageSender::Agent(asker.id.clone()),
        &fork.id,
        db::MessageType::CallbackRequest,
        target.workstream.as_deref(),
        "Q",
        Some(&cb.id),
        None,
    )
    .await
    .unwrap();

    let after: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM agent_history WHERE agent_id = ?")
        .bind(&target.id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(
        before, after,
        "target's permanent history row count must be unchanged"
    );

    // Fork has its expected setup: 1 system marker row + spawn callback pinned.
    let fork_history: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM agent_history WHERE agent_id = ?")
            .bind(&fork.id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        fork_history, 1,
        "fork must have exactly 1 own row (the system marker)"
    );
    let reread_fork = db::get_agent(&pool, &fork.id).await.unwrap().unwrap();
    assert_eq!(
        reread_fork.spawn_callback_id.as_deref(),
        Some(cb.id.as_str())
    );
}

#[tokio::test]
async fn fork_sees_inherited_history_plus_marker_via_get_history() {
    // End-to-end Phase-2-meets-Phase-3 check: fork's get_history_messages
    // returns inherited parent rows (trimmed) + the fork's own system marker.
    // The order matters — inherited rows first, marker after, then any
    // executor-written rows.
    let pool = test_pool().await;
    let target = db::create_agent(&pool, "T", None, None, None, None, None, None, false)
        .await
        .unwrap();
    db::append_history_message(
        &pool,
        &target.id,
        &msg(ChatRole::Assistant, "parent-self"),
        None,
        Some("self"),
    )
    .await
    .unwrap();
    let snap = db::get_latest_history_rowid(&pool, &target.id)
        .await
        .unwrap();
    let fork = db::create_ephemeral_agent(
        &pool,
        &target.title,
        None,
        None,
        None,
        None,
        None,
        None,
        &target.id,
        snap,
    )
    .await
    .unwrap();
    let marker = msg(ChatRole::System, "ephemeral marker");
    db::append_history_message(&pool, &fork.id, &marker, None, Some("system"))
        .await
        .unwrap();

    let history = db::get_history_messages(&pool, &fork.id).await.unwrap();
    assert_eq!(
        history.len(),
        2,
        "inherited parent row + fork's system marker"
    );
    assert_eq!(history[0].role, ChatRole::Assistant); // inherited
    assert_eq!(history[1].role, ChatRole::System); // fork's marker
}

// ============================================================================
// Discoverability filters + partial-failure cleanup
// ============================================================================

#[tokio::test]
async fn get_agent_by_title_excludes_ephemeral_forks() {
    // Forks inherit the target's title byte-identically (for prompt-cache).
    // Without this filter, `get_agent_by_title("Researcher")` returns BOTH
    // target and fork; send_message's title-fallback then errors with
    // "Multiple agents named X" intermittently — depending on whether a fork
    // happens to be alive. Lock the contract: title routing only resolves
    // persistent agents.
    let pool = test_pool().await;
    let target = db::create_agent(
        &pool,
        "Researcher",
        None,
        None,
        None,
        None,
        None,
        None,
        false,
    )
    .await
    .unwrap();
    let _fork = db::create_ephemeral_agent(
        &pool,
        "Researcher", // SAME title as target
        None,
        None,
        None,
        None,
        None,
        None,
        &target.id,
        None,
    )
    .await
    .unwrap();

    let hit = db::get_agent_by_title(&pool, "Researcher").await.unwrap();
    let hit = hit.expect("get_agent_by_title must return the persistent target");
    assert_eq!(
        hit.id, target.id,
        "get_agent_by_title must return the persistent target, not the fork"
    );
}

#[tokio::test]
async fn search_agents_excludes_ephemeral_forks() {
    // Forks shouldn't appear in search_agents — they're answer-only and
    // short-lived. If they showed up, another agent could pick the fork's id
    // and send_message to it; the message would be lost when the fork
    // auto-terminates.
    let pool = test_pool().await;
    let target = db::create_agent(
        &pool,
        "specialist",
        Some("researcher"),
        None,
        None,
        None,
        None,
        None,
        false,
    )
    .await
    .unwrap();
    let _fork = db::create_ephemeral_agent(
        &pool,
        "specialist",
        Some("researcher"),
        None,
        None,
        None,
        None,
        None,
        &target.id,
        None,
    )
    .await
    .unwrap();

    // Search by title
    let by_title = db::search_agents(&pool, Some("specialist"), None, None, 100)
        .await
        .unwrap();
    assert_eq!(by_title.len(), 1, "search by title must exclude forks");
    assert_eq!(by_title[0].id, target.id);

    // Search by role
    let by_role = db::search_agents(&pool, None, Some("researcher"), None, 100)
        .await
        .unwrap();
    assert_eq!(by_role.len(), 1, "search by role must exclude forks");
    assert_eq!(by_role[0].id, target.id);

    // Unfiltered (returns all matching the limit) — also excludes forks
    let all = db::search_agents(&pool, None, None, None, 100)
        .await
        .unwrap();
    assert_eq!(all.len(), 1, "unfiltered search must exclude forks");
}

#[tokio::test]
async fn fork_can_be_cleanly_terminated_with_no_callback_yet() {
    // Recovery path for ask_agent's setup-failure cleanup: if any step after
    // create_ephemeral_agent fails (system marker insert, callback create,
    // pin, message queue), the tool calls lifecycle::terminate to roll back
    // the orphan fork. This must work cleanly even when the fork has NO
    // pinned spawn_callback_id and NO inbox message — the earliest-possible
    // failure state.
    let pool = test_pool().await;
    let (tx, _rx) = broadcast::channel(16);
    let ws = workspace_disabled();

    let target = db::create_agent(&pool, "T", None, None, None, None, None, None, false)
        .await
        .unwrap();
    let fork = db::create_ephemeral_agent(
        &pool, "T", None, None, None, None, None, None, &target.id, None,
    )
    .await
    .unwrap();
    // Fork is created but no callback/no spawn_callback_id/no inbox message.

    let outcome = lifecycle::terminate(
        &pool,
        &tx,
        &ws,
        &crate::common::empty_interrupt_map(),
        &fork.id,
        "ephemeral_setup_failed",
    )
    .await
    .unwrap();
    assert!(outcome.transitioned, "fresh fork must terminate cleanly");
    assert_eq!(outcome.obligations_failed, 0, "no obligations to fail");
    assert_eq!(outcome.outgoing_asks_failed, 0, "no outgoing asks");

    let reread = db::get_agent(&pool, &fork.id).await.unwrap().unwrap();
    assert_eq!(reread.status, AgentStatus::Terminated);
}

#[tokio::test]
async fn fork_with_partial_setup_terminates_and_fails_callback() {
    // Mid-setup failure state: fork was created, callback was created (so
    // there's a pending obligation `from=asker, to=fork`), but the message
    // queue insert failed. Cleanup must terminate the fork AND fail the
    // pending callback so the asker isn't left holding a forever-pending ask.
    let pool = test_pool().await;
    let (tx, _rx) = broadcast::channel(16);
    let ws = workspace_disabled();

    let asker = db::create_agent(&pool, "asker", None, None, None, None, None, None, false)
        .await
        .unwrap();
    let target = db::create_agent(&pool, "T", None, None, None, None, None, None, false)
        .await
        .unwrap();
    let fork = db::create_ephemeral_agent(
        &pool, "T", None, None, None, None, None, None, &target.id, None,
    )
    .await
    .unwrap();
    let cb = db::create_callback(
        &pool,
        &db::MessageSender::Agent(asker.id.clone()),
        Some(&fork.id),
        30,
        None,
        Some("Q"),
        None,
        None,
        None,
        None,
    )
    .await
    .unwrap();
    db::set_agent_spawn_callback_id(&pool, &fork.id, &cb.id)
        .await
        .unwrap();
    // Simulate: the message-queue insert step failed. We never queued anything.

    let outcome = lifecycle::terminate(
        &pool,
        &tx,
        &ws,
        &crate::common::empty_interrupt_map(),
        &fork.id,
        "ephemeral_setup_failed",
    )
    .await
    .unwrap();
    assert!(outcome.transitioned);
    assert_eq!(
        outcome.obligations_failed, 1,
        "the fork's pending obligation to the asker must fail during cleanup"
    );
    let reread_cb = db::get_callback(&pool, &cb.id).await.unwrap().unwrap();
    assert_eq!(reread_cb.status, db::CallbackStatus::Failed);
}

// ============================================================================
// Graph endpoint: ephemeral_parent_id on nodes + "asked" edges
// ============================================================================
//
// The visualizer renders forks as orbital satellites of their target rather
// than as standalone canvas citizens. To support that the graph endpoint
// exposes:
//   1. `ephemeral_parent_id` on each `GraphNode` so the visualizer can anchor
//      the fork to its target.
//   2. A new `kind = "asked"` edge type from asker → target (NOT asker → fork)
//      for each in-flight ephemeral ask. Aggregated per (asker, target) pair.
//      Visualizer draws these dotted to distinguish from the existing solid
//      `kind = "message"` edges.

#[tokio::test]
async fn graph_nodes_include_ephemeral_parent_id() {
    let pool = test_pool().await;
    let target = db::create_agent(&pool, "target", None, None, None, None, None, None, false)
        .await
        .unwrap();
    let fork = db::create_ephemeral_agent(
        &pool, "target", None, None, None, None, None, None, &target.id, None,
    )
    .await
    .unwrap();

    let (nodes, _edges) = db::get_graph_data(&pool).await.unwrap();
    let fork_node = nodes.iter().find(|n| n.id == fork.id).expect("fork node");
    let target_node = nodes
        .iter()
        .find(|n| n.id == target.id)
        .expect("target node");

    assert_eq!(
        fork_node.ephemeral_parent_id.as_deref(),
        Some(target.id.as_str()),
        "fork's GraphNode must carry ephemeral_parent_id pointing at its target"
    );
    assert!(
        target_node.ephemeral_parent_id.is_none(),
        "persistent agent's GraphNode must have ephemeral_parent_id = None"
    );
}

#[tokio::test]
async fn graph_emits_asked_edge_from_asker_to_target_not_fork() {
    // The "asked" edge points asker → target (the persistent agent whose
    // history was inherited), NOT asker → fork. This is the load-bearing
    // semantic: readers trace cascade chains by following these edges across
    // the canvas, and the fork itself is the orbital — it's not the
    // edge terminus.
    let pool = test_pool().await;
    let asker = db::create_agent(&pool, "asker", None, None, None, None, None, None, false)
        .await
        .unwrap();
    let target = db::create_agent(&pool, "target", None, None, None, None, None, None, false)
        .await
        .unwrap();
    let (fork, _cb) = build_pinned_fork(&pool, "target", &asker.id, &target.id).await;

    let (_nodes, edges) = db::get_graph_data(&pool).await.unwrap();

    let asked: Vec<&db::GraphEdge> = edges.iter().filter(|e| e.kind == "asked").collect();
    assert_eq!(
        asked.len(),
        1,
        "exactly one asked edge for one in-flight ask"
    );
    assert_eq!(asked[0].from, asker.id);
    assert_eq!(
        asked[0].to, target.id,
        "asked edge must point at target, NOT at fork (fork={})",
        fork.id
    );
    assert_eq!(asked[0].pending_callback_count, 1);
}

#[tokio::test]
async fn graph_aggregates_parallel_asks_to_same_target() {
    // N parallel asks to the same target produce ONE asked edge with
    // pending_callback_count = N. Without aggregation, the visualizer would
    // see N stacked edges and have to dedup client-side.
    let pool = test_pool().await;
    let asker = db::create_agent(&pool, "asker", None, None, None, None, None, None, false)
        .await
        .unwrap();
    let target = db::create_agent(&pool, "target", None, None, None, None, None, None, false)
        .await
        .unwrap();
    let _ = build_pinned_fork(&pool, "target", &asker.id, &target.id).await;
    let _ = build_pinned_fork(&pool, "target", &asker.id, &target.id).await;
    let _ = build_pinned_fork(&pool, "target", &asker.id, &target.id).await;

    let (_nodes, edges) = db::get_graph_data(&pool).await.unwrap();
    let asked: Vec<&db::GraphEdge> = edges.iter().filter(|e| e.kind == "asked").collect();
    assert_eq!(asked.len(), 1, "all parallel asks aggregate into one edge");
    assert_eq!(asked[0].pending_callback_count, 3);
}

#[tokio::test]
async fn graph_drops_asked_edge_after_callback_fulfilled() {
    let pool = test_pool().await;
    let asker = db::create_agent(&pool, "asker", None, None, None, None, None, None, false)
        .await
        .unwrap();
    let target = db::create_agent(&pool, "target", None, None, None, None, None, None, false)
        .await
        .unwrap();
    let (_fork, cb) = build_pinned_fork(&pool, "target", &asker.id, &target.id).await;

    let (_, before) = db::get_graph_data(&pool).await.unwrap();
    assert_eq!(
        before.iter().filter(|e| e.kind == "asked").count(),
        1,
        "pending ask must produce an asked edge"
    );

    db::fulfill_callback(&pool, &cb.id).await.unwrap();

    let (_, after) = db::get_graph_data(&pool).await.unwrap();
    assert_eq!(
        after.iter().filter(|e| e.kind == "asked").count(),
        0,
        "fulfilled callback must drop its asked edge — visualizer transient"
    );
}

#[tokio::test]
async fn agent_spawned_event_carries_ephemeral_parent_id_for_forks() {
    // The visualizer reads `AgentSpawned` from the SSE stream and decides
    // rendering (orbital satellite vs canvas citizen) inline — without
    // round-tripping `/graph`. So the event must carry `ephemeral_parent_id`,
    // AND its `parent_id` must match the DB row (which inherits target's
    // parent_id for prompt-cache identity, NOT the asker's id).
    //
    // We can't drive `ask_agent::exec` from a test without constructing a
    // full ToolContext (heavy), so we assert the EVENT shape by serializing
    // a constructed SystemEvent::AgentSpawned and confirming both fields are
    // present and serializable. The end-to-end shape from a real ask_agent
    // run is covered by code review of `ask_agent.rs::emit_and_return`.
    let ev = SystemEvent::AgentSpawned {
        id: "fork-id".into(),
        parent_id: Some("inherited-from-target".into()),
        title: "target".into(),
        role: None,
        ephemeral_parent_id: Some("target-id".into()),
    };
    let json = serde_json::to_value(&ev).unwrap();
    assert_eq!(json["type"], "agent_spawned");
    assert_eq!(json["ephemeral_parent_id"], "target-id");
    assert_eq!(json["parent_id"], "inherited-from-target");

    // Regression guard: persistent spawns set ephemeral_parent_id = None and
    // it serializes to JSON null — visualizer must be able to distinguish
    // "this is a fork" from "this is a persistent agent" by checking this
    // single field.
    let persistent = SystemEvent::AgentSpawned {
        id: "persistent-id".into(),
        parent_id: Some("user-or-agent".into()),
        title: "regular".into(),
        role: None,
        ephemeral_parent_id: None,
    };
    let json = serde_json::to_value(&persistent).unwrap();
    assert!(json["ephemeral_parent_id"].is_null());
}

#[tokio::test]
async fn graph_message_edges_have_kind_message() {
    // Regression guard: existing message-flow edges must carry kind="message"
    // (default). Without this the visualizer can't distinguish them from
    // asked edges and renders the wrong line style.
    let pool = test_pool().await;
    let a = db::create_agent(&pool, "a", None, None, None, None, None, None, false)
        .await
        .unwrap();
    let b = db::create_agent(&pool, "b", None, None, None, None, None, None, false)
        .await
        .unwrap();
    db::create_message(
        &pool,
        &db::MessageSender::Agent(a.id.clone()),
        &b.id,
        db::MessageType::Standard,
        None,
        "hi",
        None,
        None,
    )
    .await
    .unwrap();

    let (_, edges) = db::get_graph_data(&pool).await.unwrap();
    let msg_edge = edges
        .iter()
        .find(|e| e.from == a.id && e.to == b.id)
        .expect("message edge a→b");
    assert_eq!(msg_edge.kind, "message");
}

// ============================================================================
// User-asks-agent surface: POST /agents/:id/ask + user-asker callbacks
// ============================================================================
//
// Callbacks carry `asker: MessageSender`. The DB enforces:
//   (sender_kind = 'system' AND sender_id IS NULL)
//   OR (sender_kind IN ('agent','user') AND sender_id IS NOT NULL).
// Response delivery for user-asker uses SSE + persisted response_payload
// (users have no inbox).

#[tokio::test]
async fn user_asker_callback_round_trips_shape() {
    let pool = test_pool().await;
    // Insert a user row directly (no API needed for db-level test)
    sqlx::query("INSERT INTO users (id, display_name, created_at) VALUES ('u1', 'alice', 0)")
        .execute(&pool)
        .await
        .unwrap();
    let target = db::create_agent(&pool, "T", None, None, None, None, None, None, false)
        .await
        .unwrap();

    let cb = db::create_callback(
        &pool,
        &db::MessageSender::User("u1".into()),
        Some(&target.id),
        30,
        None,
        Some("what is X?"),
        None,
        None,
        None,
        None,
    )
    .await
    .unwrap();

    assert_eq!(cb.asker, db::MessageSender::User("u1".into()));
    assert_eq!(cb.to_agent.as_deref(), Some(target.id.as_str()));
    assert_eq!(cb.question.as_deref(), Some("what is X?"));
    assert!(cb.response_payload.is_none());

    // Re-fetch from DB confirms persistence
    let reread = db::get_callback(&pool, &cb.id).await.unwrap().unwrap();
    assert_eq!(reread.asker, db::MessageSender::User("u1".into()));
}

#[tokio::test]
async fn callbacks_check_constraint_rejects_agent_kind_without_sender_id() {
    // The new CHECK enforces: (sender_kind = 'system' AND sender_id IS NULL)
    // OR (sender_kind IN ('agent','user') AND sender_id IS NOT NULL).
    let pool = test_pool().await;
    let a = db::create_agent(&pool, "A", None, None, None, None, None, None, false)
        .await
        .unwrap();
    let result = sqlx::query(
        "INSERT INTO callbacks (id, sender_kind, sender_id, to_agent, status, created_at, expected_wait_secs)
         VALUES ('cb1', 'agent', NULL, ?, 'pending', 0, 30)",
    )
    .bind(&a.id)
    .execute(&pool)
    .await;
    assert!(
        result.is_err(),
        "DB must reject agent-kind callback with NULL sender_id"
    );
}

#[tokio::test]
async fn callbacks_check_constraint_rejects_system_kind_with_sender_id() {
    let pool = test_pool().await;
    let a = db::create_agent(&pool, "A", None, None, None, None, None, None, false)
        .await
        .unwrap();
    let result = sqlx::query(
        "INSERT INTO callbacks (id, sender_kind, sender_id, to_agent, status, created_at, expected_wait_secs)
         VALUES ('cb1', 'system', 'stray-id', ?, 'pending', 0, 30)",
    )
    .bind(&a.id)
    .execute(&pool)
    .await;
    assert!(
        result.is_err(),
        "DB must reject system-kind callback with non-NULL sender_id"
    );
}

#[tokio::test]
async fn callbacks_accept_system_asker_round_trip() {
    // Locks the new System-asker capability: a callback with sender_kind='system'
    // and sender_id=NULL is accepted and round-trips through Callback.asker.
    // Used by ephemeral-schedule fork spawn callbacks (see ephemeral-schedules spec).
    let pool = test_pool().await;
    let a = db::create_agent(&pool, "A", None, None, None, None, None, None, false)
        .await
        .unwrap();
    let cb = db::create_callback(
        &pool,
        &db::MessageSender::System,
        Some(&a.id),
        30,
        None,
        Some("trigger payload"),
        None,
        None,
        None,
        None,
    )
    .await
    .unwrap();
    assert_eq!(cb.asker, db::MessageSender::System);
    let reread = db::get_callback(&pool, &cb.id).await.unwrap().unwrap();
    assert_eq!(reread.asker, db::MessageSender::System);
    assert_eq!(reread.to_agent.as_deref(), Some(a.id.as_str()));
    assert_eq!(reread.question.as_deref(), Some("trigger payload"));
}

#[tokio::test]
async fn store_user_callback_response_persists_payload() {
    let pool = test_pool().await;
    sqlx::query("INSERT INTO users (id, display_name, created_at) VALUES ('u1', 'alice', 0)")
        .execute(&pool)
        .await
        .unwrap();
    let target = db::create_agent(&pool, "T", None, None, None, None, None, None, false)
        .await
        .unwrap();
    let cb = db::create_callback(
        &pool,
        &db::MessageSender::User("u1".into()),
        Some(&target.id),
        30,
        None,
        Some("q"),
        None,
        None,
        None,
        None,
    )
    .await
    .unwrap();

    db::set_callback_response_payload(&pool, &cb.id, "the answer is X")
        .await
        .unwrap();

    let reread = db::get_callback(&pool, &cb.id).await.unwrap().unwrap();
    assert_eq!(reread.response_payload.as_deref(), Some("the answer is X"));
}

#[tokio::test]
async fn get_user_asked_callbacks_isolates_users() {
    // Multiplayer isolation: user B must NOT see user A's outbound asks.
    let pool = test_pool().await;
    sqlx::query("INSERT INTO users (id, display_name, created_at) VALUES ('alice', 'Alice', 0)")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO users (id, display_name, created_at) VALUES ('bob', 'Bob', 0)")
        .execute(&pool)
        .await
        .unwrap();
    let target = db::create_agent(&pool, "T", None, None, None, None, None, None, false)
        .await
        .unwrap();

    let alice_cb = db::create_callback(
        &pool,
        &db::MessageSender::User("alice".into()),
        Some(&target.id),
        30,
        None,
        Some("alice's question"),
        None,
        None,
        None,
        None,
    )
    .await
    .unwrap();
    let _bob_cb = db::create_callback(
        &pool,
        &db::MessageSender::User("bob".into()),
        Some(&target.id),
        30,
        None,
        Some("bob's question"),
        None,
        None,
        None,
        None,
    )
    .await
    .unwrap();

    let alice_view = db::get_user_asked_callbacks(&pool, "alice").await.unwrap();
    let bob_view = db::get_user_asked_callbacks(&pool, "bob").await.unwrap();

    assert_eq!(alice_view.len(), 1);
    assert_eq!(alice_view[0].id, alice_cb.id);
    assert_eq!(bob_view.len(), 1);
    assert_ne!(
        bob_view[0].id, alice_cb.id,
        "bob must not see alice's callback"
    );
}

#[tokio::test]
async fn fail_pending_obligations_writes_callback_failed_message_with_typed_sender() {
    // Mirror of fail_outgoing_asks_writes_callback_failed_message_to_responder_inbox,
    // but on the inverse-direction cascade path. When a responder terminates with
    // pending obligations, `fail_pending_obligations` inserts a `callback_failed`
    // row into the asker's inbox. Lock both presence AND sender attribution
    // (sender_kind='agent', sender_id=<dead_responder_id>) — without binding
    // these the row would fall to DEFAULT 'user' + NULL and misrender as
    // "From: unknown user" in the asker's history.
    let pool = test_pool().await;
    let asker = db::create_agent(&pool, "asker", None, None, None, None, None, None, false)
        .await
        .unwrap();
    let responder = db::create_agent(
        &pool,
        "responder",
        None,
        None,
        None,
        None,
        None,
        None,
        false,
    )
    .await
    .unwrap();
    let cb = db::create_callback(
        &pool,
        &db::MessageSender::Agent(asker.id.clone()),
        Some(&responder.id),
        30,
        None,
        Some("Q?"),
        None,
        None,
        None,
        None,
    )
    .await
    .unwrap();

    let failed =
        db::fail_pending_obligations(&pool, &responder.id, db::ObligationFailReason::Terminated)
            .await
            .unwrap();
    assert_eq!(
        failed.len(),
        1,
        "exactly one obligation should have been failed"
    );

    let row: (String, Option<String>) = sqlx::query_as(
        "SELECT sender_kind, sender_id FROM messages
         WHERE to_agent = ? AND callback_id = ? AND msg_type = 'callback_failed'",
    )
    .bind(&asker.id)
    .bind(&cb.id)
    .fetch_one(&pool)
    .await
    .expect(
        "fail_pending_obligations must insert a callback_failed message into the asker's inbox",
    );
    assert_eq!(
        row.0, "agent",
        "cascade message sender_kind must be 'agent'"
    );
    assert_eq!(
        row.1.as_deref(),
        Some(responder.id.as_str()),
        "cascade message sender_id must be the dying responder, not NULL"
    );
}

#[tokio::test]
async fn fail_pending_obligations_skips_message_insert_for_user_asker() {
    // When the fork terminates, fail_pending_obligations marks the user
    // callback failed but MUST NOT try to write a message to from_agent
    // (it's NULL for user-from). The lifecycle layer separately emits
    // UserCallbackFailed SSE for these.
    let pool = test_pool().await;
    sqlx::query("INSERT INTO users (id, display_name, created_at) VALUES ('alice', 'Alice', 0)")
        .execute(&pool)
        .await
        .unwrap();
    let target = db::create_agent(&pool, "T", None, None, None, None, None, None, false)
        .await
        .unwrap();
    let fork = db::create_ephemeral_agent(
        &pool, "T", None, None, None, None, None, None, &target.id, None,
    )
    .await
    .unwrap();
    let cb = db::create_callback(
        &pool,
        &db::MessageSender::User("alice".into()),
        Some(&fork.id),
        30,
        None,
        Some("q"),
        None,
        None,
        None,
        None,
    )
    .await
    .unwrap();

    // Simulate fork termination's obligation-fail step.
    let failed =
        db::fail_pending_obligations(&pool, &fork.id, db::ObligationFailReason::Terminated)
            .await
            .unwrap();
    assert_eq!(failed.len(), 1, "the user's pending ask is failed");
    assert_eq!(failed[0].id, cb.id);

    // No callback_failed message was written (would have NULL to_agent, NOT NULL violation).
    let msg_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM messages WHERE callback_id = ?")
        .bind(&cb.id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(
        msg_count, 0,
        "no callback_failed message must be written for user-asker callbacks"
    );
}

#[tokio::test]
async fn lifecycle_terminate_emits_user_callback_failed_for_user_asker() {
    let pool = test_pool().await;
    let (tx, mut rx) = broadcast::channel(64);
    let ws = workspace_disabled();

    sqlx::query("INSERT INTO users (id, display_name, created_at) VALUES ('alice', 'Alice', 0)")
        .execute(&pool)
        .await
        .unwrap();
    let target = db::create_agent(&pool, "T", None, None, None, None, None, None, false)
        .await
        .unwrap();
    let fork = db::create_ephemeral_agent(
        &pool, "T", None, None, None, None, None, None, &target.id, None,
    )
    .await
    .unwrap();
    let cb = db::create_callback(
        &pool,
        &db::MessageSender::User("alice".into()),
        Some(&fork.id),
        30,
        None,
        Some("q"),
        None,
        None,
        None,
        None,
    )
    .await
    .unwrap();
    db::set_agent_spawn_callback_id(&pool, &fork.id, &cb.id)
        .await
        .unwrap();

    lifecycle::terminate(
        &pool,
        &tx,
        &ws,
        &crate::common::empty_interrupt_map(),
        &fork.id,
        "test",
    )
    .await
    .unwrap();

    let mut saw_user_failed = false;
    while let Ok(ev) = rx.try_recv() {
        if let SystemEvent::UserCallbackFailed {
            callback_id,
            user_id,
            ..
        } = ev
        {
            if callback_id == cb.id && user_id == "alice" {
                saw_user_failed = true;
            }
        }
    }
    assert!(
        saw_user_failed,
        "UserCallbackFailed SSE must fire when fork terminates while a user's ask is pending"
    );
}

#[tokio::test]
async fn graph_asked_edge_for_user_asker_uses_user_prefix() {
    // The asked-edge query is unified across agent and user askers — user
    // askers produce `from = "user:<id>"` (matching the message-flow edge
    // convention).
    let pool = test_pool().await;
    sqlx::query("INSERT INTO users (id, display_name, created_at) VALUES ('alice', 'Alice', 0)")
        .execute(&pool)
        .await
        .unwrap();
    let target = db::create_agent(&pool, "T", None, None, None, None, None, None, false)
        .await
        .unwrap();
    let fork = db::create_ephemeral_agent(
        &pool, "T", None, None, None, None, None, None, &target.id, None,
    )
    .await
    .unwrap();
    let _cb = db::create_callback(
        &pool,
        &db::MessageSender::User("alice".into()),
        Some(&fork.id),
        30,
        None,
        Some("q"),
        None,
        None,
        None,
        None,
    )
    .await
    .unwrap();

    let (_nodes, edges) = db::get_graph_data(&pool).await.unwrap();
    let asked: Vec<&db::GraphEdge> = edges.iter().filter(|e| e.kind == "asked").collect();
    assert_eq!(asked.len(), 1);
    assert_eq!(asked[0].from, "user:alice");
    assert_eq!(asked[0].to, target.id);
}

#[tokio::test]
async fn get_graph_data_survives_pending_user_callback_with_agent_message_edges() {
    // Regression for a real-failure-mode the type system *should* have
    // caught: `PendingCallbackCountRow.from_agent: String` is non-Option,
    // and the pending-callbacks SELECT joins user-asker callbacks (where
    // from_agent IS NULL) unless filtered. If a NULL slipped through, sqlx
    // FromRow would fail decode and `/graph` would 500 the moment any user
    // had a pending ask. The fix adds `AND from_agent IS NOT NULL` to the
    // SELECT. This test exercises the full code path: one pending user-ask
    // + one agent-to-agent message edge that goes through the
    // pending_map.get((sender_id, to_agent)) lookup.
    let pool = test_pool().await;
    sqlx::query("INSERT INTO users (id, display_name, created_at) VALUES ('alice', 'Alice', 0)")
        .execute(&pool)
        .await
        .unwrap();
    let target = db::create_agent(&pool, "T", None, None, None, None, None, None, false)
        .await
        .unwrap();
    let fork = db::create_ephemeral_agent(
        &pool, "T", None, None, None, None, None, None, &target.id, None,
    )
    .await
    .unwrap();
    // User-asker callback — the from_agent NULL row that would have broken
    // the pending-callbacks SELECT before the fix.
    let _user_cb = db::create_callback(
        &pool,
        &db::MessageSender::User("alice".into()),
        Some(&fork.id),
        30,
        None,
        Some("q"),
        None,
        None,
        None,
        None,
    )
    .await
    .unwrap();

    // Agent-to-agent message edge with an agent-asker pending callback.
    // The edge-builder will look up pending_map[(a.id, b.id)] for the
    // (a → b) edge; we want that lookup to still work after filtering out
    // user-from rows.
    let a = db::create_agent(&pool, "asker", None, None, None, None, None, None, false)
        .await
        .unwrap();
    let b = db::create_agent(
        &pool,
        "responder",
        None,
        None,
        None,
        None,
        None,
        None,
        false,
    )
    .await
    .unwrap();
    db::create_message(
        &pool,
        &db::MessageSender::Agent(a.id.clone()),
        &b.id,
        db::MessageType::Standard,
        None,
        "hi",
        None,
        None,
    )
    .await
    .unwrap();
    let _agent_cb = db::create_callback(
        &pool,
        &db::MessageSender::Agent(a.id.clone()),
        Some(&b.id),
        30,
        None,
        None,
        None,
        None,
        None,
        None,
    )
    .await
    .unwrap();

    // Must NOT 500 — and the agent-to-agent edge must still surface its
    // pending_callback_count.
    let (_nodes, edges) = db::get_graph_data(&pool).await.unwrap();
    let a_to_b = edges
        .iter()
        .find(|e| e.from == a.id && e.to == b.id && e.kind == "message")
        .expect("a→b message edge");
    assert_eq!(
        a_to_b.pending_callback_count, 1,
        "agent-to-agent pending callback count must survive the user-asker filter"
    );
}

// ============================================================================
// POST /agents/:id/ask — HTTP-level coverage of the user-asks-agent endpoint
// ============================================================================

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use http_body_util::BodyExt;
use tower::ServiceExt;

async fn body_to_json(body: Body) -> serde_json::Value {
    let bytes = body.collect().await.unwrap().to_bytes();
    serde_json::from_slice(&bytes).unwrap()
}

#[tokio::test]
async fn post_agents_id_ask_unauthenticated_returns_401() {
    let (app, pool) = crate::common::test_app().await;
    let target = db::create_agent(&pool, "T", None, None, None, None, None, None, false)
        .await
        .unwrap();

    let resp = app
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(format!("/api/v1/agents/{}/ask", target.id))
                .header("content-type", "application/json")
                .body(Body::from(r#"{"question":"what?"}"#))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn post_agents_id_ask_creates_user_callback_and_fork() {
    let (app, pool, cookie) = crate::common::test_app_authed().await;
    let target = db::create_agent(
        &pool,
        "specialist",
        Some("researcher"),
        None,
        None,
        None,
        None,
        None,
        false,
    )
    .await
    .unwrap();

    let resp = app
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(format!("/api/v1/agents/{}/ask", target.id))
                .header("content-type", "application/json")
                .header("Cookie", &cookie)
                .body(Body::from(r#"{"question":"what's the weather?"}"#))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::ACCEPTED);
    assert!(
        resp.headers()
            .get("location")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|l| l.starts_with("/api/v1/callbacks/")),
        "ask returns a Location header pointing at the callback"
    );
    let body = body_to_json(resp.into_body()).await;
    let fork_id = body["fork_id"].as_str().unwrap();
    let callback_id = body["callback_id"].as_str().unwrap();

    // Fork created with target as ephemeral_parent_id
    let fork = db::get_agent(&pool, fork_id).await.unwrap().unwrap();
    assert_eq!(
        fork.ephemeral_parent_id.as_deref(),
        Some(target.id.as_str())
    );
    assert!(fork.auto_terminate_after_callback);

    // Callback is user-from
    let cb = db::get_callback(&pool, callback_id).await.unwrap().unwrap();
    assert!(
        matches!(cb.asker, db::MessageSender::User(_)),
        "expected user asker, got {:?}",
        cb.asker
    );
    assert_eq!(cb.to_agent.as_deref(), Some(fork_id));

    // Queued message is a CallbackRequest from the user
    let msg_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM messages WHERE to_agent = ? AND sender_kind = 'user' AND msg_type = 'callback_request'",
    )
    .bind(fork_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(msg_count, 1);
}

#[tokio::test]
async fn post_agents_id_ask_rejects_ephemeral_target() {
    let (app, pool, cookie) = crate::common::test_app_authed().await;
    let target = db::create_agent(&pool, "T", None, None, None, None, None, None, false)
        .await
        .unwrap();
    let fork = db::create_ephemeral_agent(
        &pool, "T", None, None, None, None, None, None, &target.id, None,
    )
    .await
    .unwrap();

    let resp = app
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(format!("/api/v1/agents/{}/ask", fork.id))
                .header("content-type", "application/json")
                .header("Cookie", &cookie)
                .body(Body::from(r#"{"question":"q"}"#))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn post_agents_id_ask_leaves_target_history_unchanged() {
    let (app, pool, cookie) = crate::common::test_app_authed().await;
    let target = db::create_agent(&pool, "T", None, None, None, None, None, None, false)
        .await
        .unwrap();
    db::append_history_message(
        &pool,
        &target.id,
        &msg(ChatRole::Assistant, "preexisting"),
        None,
        Some("self"),
    )
    .await
    .unwrap();
    let before: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM agent_history WHERE agent_id = ?")
        .bind(&target.id)
        .fetch_one(&pool)
        .await
        .unwrap();

    let _ = app
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(format!("/api/v1/agents/{}/ask", target.id))
                .header("content-type", "application/json")
                .header("Cookie", &cookie)
                .body(Body::from(r#"{"question":"q"}"#))
                .unwrap(),
        )
        .await
        .unwrap();

    let after: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM agent_history WHERE agent_id = ?")
        .bind(&target.id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(
        before, after,
        "target history must not be touched by user ask"
    );
}

#[tokio::test]
async fn get_callbacks_asked_returns_only_current_users_callbacks() {
    // End-to-end multiplayer isolation through the HTTP layer.
    let (app, pool) = crate::common::test_app().await;
    let alice_cookie = crate::common::make_test_cookie(&app, "alice")
        .await
        .unwrap();
    let bob_cookie = crate::common::make_test_cookie(&app, "bob").await.unwrap();

    let target = db::create_agent(&pool, "T", None, None, None, None, None, None, false)
        .await
        .unwrap();

    // Alice asks
    let _ = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(format!("/api/v1/agents/{}/ask", target.id))
                .header("content-type", "application/json")
                .header("Cookie", &alice_cookie)
                .body(Body::from(r#"{"question":"alice's q"}"#))
                .unwrap(),
        )
        .await
        .unwrap();

    // Bob asks
    let _ = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(format!("/api/v1/agents/{}/ask", target.id))
                .header("content-type", "application/json")
                .header("Cookie", &bob_cookie)
                .body(Body::from(r#"{"question":"bob's q"}"#))
                .unwrap(),
        )
        .await
        .unwrap();

    // Alice fetches her asked-list — must see only her callback
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/v1/callbacks/asked")
                .header("Cookie", &alice_cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let alice_list = body_to_json(resp.into_body()).await;
    let alice_arr = alice_list.as_array().unwrap();
    assert_eq!(alice_arr.len(), 1, "alice sees exactly her own callback");
    assert_eq!(alice_arr[0]["question"], "alice's q");

    // Bob fetches his — sees only his
    let resp = app
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/v1/callbacks/asked")
                .header("Cookie", &bob_cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let bob_list = body_to_json(resp.into_body()).await;
    let bob_arr = bob_list.as_array().unwrap();
    assert_eq!(bob_arr.len(), 1);
    assert_eq!(bob_arr[0]["question"], "bob's q");
}

// ============================================================================
// Pre-in-flight snapshot: fork from the target's last settled turn
// ============================================================================
//
// `get_pre_inflight_snapshot_rowid` excludes the turn the target is currently
// processing. The executor appends the inbound message's user-row at turn START
// (message still `processed = 0`) and partial assistant/tool rows as the turn
// runs; a fork created mid-turn must NOT inherit that half-finished turn. These
// drive the op directly + through `get_history_messages` on a fork built with
// the returned snapshot.

#[tokio::test]
async fn pre_inflight_snapshot_excludes_in_flight_turn() {
    let pool = test_pool().await;
    let parent = db::create_agent(&pool, "P", None, None, None, None, None, None, false)
        .await
        .unwrap();

    // Last settled turn: a completed assistant response. This is the rowid the
    // fork should snapshot at.
    db::append_history_message(
        &pool,
        &parent.id,
        &msg(ChatRole::Assistant, "settled-answer"),
        None,
        Some("self"),
    )
    .await
    .unwrap();
    let settled_rowid = db::get_latest_history_rowid(&pool, &parent.id)
        .await
        .unwrap()
        .unwrap();

    // In-flight turn: the inbound message (still processed=0) has its user-row
    // appended, and the target has already streamed a partial assistant row.
    let inflight_msg = db::create_message(
        &pool,
        &db::MessageSender::System,
        &parent.id,
        db::MessageType::Standard,
        None,
        "what is the status?",
        None,
        None,
    )
    .await
    .unwrap();
    db::append_history_message(
        &pool,
        &parent.id,
        &msg(ChatRole::User, "what is the status?"),
        Some(&inflight_msg.id),
        Some("user"),
    )
    .await
    .unwrap();
    db::append_history_message(
        &pool,
        &parent.id,
        &msg(ChatRole::Assistant, "partial-reply"),
        None,
        Some("self"),
    )
    .await
    .unwrap();

    // Snapshot lands just before the in-flight turn's anchor row, i.e. on the
    // last settled row.
    let snap = db::get_pre_inflight_snapshot_rowid(&pool, &parent.id)
        .await
        .unwrap();
    assert_eq!(
        snap,
        Some(settled_rowid),
        "snapshot must exclude the in-flight turn and land on the last settled row"
    );

    // A fork built from that snapshot inherits only the settled answer — not the
    // in-flight message nor the partial reply.
    let fork = db::create_ephemeral_agent(
        &pool, "F", None, None, None, None, None, None, &parent.id, snap,
    )
    .await
    .unwrap();
    let history = db::get_history_messages(&pool, &fork.id).await.unwrap();
    assert_eq!(
        history.len(),
        1,
        "fork must inherit only the settled turn, not the in-flight message + partial reply"
    );
    assert_eq!(history[0].role, ChatRole::Assistant);
}

#[tokio::test]
async fn pre_inflight_snapshot_falls_back_when_idle() {
    let pool = test_pool().await;
    let parent = db::create_agent(&pool, "P", None, None, None, None, None, None, false)
        .await
        .unwrap();

    // A fully-settled turn: the inbound message is marked processed, so its
    // user-row no longer anchors an in-flight turn.
    let done_msg = db::create_message(
        &pool,
        &db::MessageSender::System,
        &parent.id,
        db::MessageType::Standard,
        None,
        "done question",
        None,
        None,
    )
    .await
    .unwrap();
    db::append_history_message(
        &pool,
        &parent.id,
        &msg(ChatRole::User, "done question"),
        Some(&done_msg.id),
        Some("user"),
    )
    .await
    .unwrap();
    db::append_history_message(
        &pool,
        &parent.id,
        &msg(ChatRole::Assistant, "done answer"),
        None,
        Some("self"),
    )
    .await
    .unwrap();
    db::mark_message_processed(&pool, &done_msg.id)
        .await
        .unwrap();

    let snap = db::get_pre_inflight_snapshot_rowid(&pool, &parent.id)
        .await
        .unwrap();
    let latest = db::get_latest_history_rowid(&pool, &parent.id)
        .await
        .unwrap();
    assert_eq!(
        snap, latest,
        "with no in-flight turn the snapshot falls back to the latest rowid"
    );
}

#[tokio::test]
async fn pre_inflight_snapshot_first_turn_in_flight() {
    // Target's very first turn is in flight (no prior settled history). The fork
    // inherits nothing.
    let pool = test_pool().await;
    let parent = db::create_agent(&pool, "P", None, None, None, None, None, None, false)
        .await
        .unwrap();
    let inflight_msg = db::create_message(
        &pool,
        &db::MessageSender::System,
        &parent.id,
        db::MessageType::Standard,
        None,
        "first question",
        None,
        None,
    )
    .await
    .unwrap();
    db::append_history_message(
        &pool,
        &parent.id,
        &msg(ChatRole::User, "first question"),
        Some(&inflight_msg.id),
        Some("user"),
    )
    .await
    .unwrap();
    db::append_history_message(
        &pool,
        &parent.id,
        &msg(ChatRole::Assistant, "partial-first-reply"),
        None,
        Some("self"),
    )
    .await
    .unwrap();

    let snap = db::get_pre_inflight_snapshot_rowid(&pool, &parent.id)
        .await
        .unwrap();
    let fork = db::create_ephemeral_agent(
        &pool, "F", None, None, None, None, None, None, &parent.id, snap,
    )
    .await
    .unwrap();
    let history = db::get_history_messages(&pool, &fork.id).await.unwrap();
    assert!(
        history.is_empty(),
        "no settled history before the in-flight turn → fork inherits nothing"
    );
}
