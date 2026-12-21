//! Ephemeral-question fork tests: schema round-trips, the not-revivable guard,
//! the FAILED/terminate cascade, virtual history seeding (snapshot + trim),
//! `ask_agent` registration/contract, discoverability filters, and cleanup.

use crate::common::{
    agent_row, ask_callback, callback_row, create_test_agent, create_test_callback,
    create_test_message, drain, exec, fork, history_len, insert_user, say, scalar, terminate,
    test_app, test_pool, Api,
};
use axum::http::StatusCode;
use genai::chat::{ChatMessage, ChatRole};
use saturn::db::{self, AgentStatus, MessageSender};
use saturn::events::SystemEvent;
use saturn::lifecycle;
use serde_json::json;
use sqlx::SqlitePool;
use tokio::sync::broadcast;

#[path = "../common/selftest.rs"]
mod kit_selftest;

/// Fork of `target_id` asked by agent `asker_id` (also its parent) whose spawn
/// callback is pinned, so resolving or failing that callback ends the fork.
async fn pinned_fork(
    pool: &SqlitePool,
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
    let cb = create_test_callback(pool, asker_id, Some(&fork.id), 30).await;
    db::set_agent_spawn_callback_id(pool, &fork.id, &cb.id)
        .await
        .unwrap();
    (fork, cb)
}

/// Fork copying `target`'s identity, reasoning effort unset, at its latest
/// history row.
async fn identity_fork(pool: &SqlitePool, target: &db::Agent) -> db::Agent {
    let snapshot = db::get_latest_history_rowid(pool, &target.id)
        .await
        .unwrap();
    db::create_ephemeral_agent(
        pool,
        &target.title,
        target.role.as_deref(),
        target.parent_id.as_deref(),
        target.system_prompt.as_deref(),
        target.model.as_deref(),
        None,
        target.workstream.as_deref(),
        &target.id,
        snapshot,
    )
    .await
    .unwrap()
}

/// User `alice`'s pending question to a fork of persistent agent `T`.
async fn alice_asks_a_fork(pool: &SqlitePool) -> (db::Agent, db::Agent, db::Callback) {
    insert_user(pool, "alice", "Alice").await;
    let target = create_test_agent(pool, "T", None).await;
    let fork = fork(pool, "T", &target, None).await;
    let alice = MessageSender::User("alice".into());
    let cb = ask_callback(pool, &alice, Some(&fork.id), 30, "q").await;
    (target, fork, cb)
}

/// Sender of the `callback_failed` row for `callback_id` in `to`'s inbox. An
/// unbound sender falls to DEFAULT 'user'+NULL and misrenders.
async fn failed_sender(pool: &SqlitePool, to: &str, callback_id: &str) -> (String, Option<String>) {
    sqlx::query_as(
        "SELECT sender_kind, sender_id FROM messages
         WHERE to_agent = ? AND callback_id = ? AND msg_type = 'callback_failed'",
    )
    .bind(to)
    .bind(callback_id)
    .fetch_one(pool)
    .await
    .expect("a callback_failed message in the inbox")
}

/// One turn of `agent_id`: an inbound message, its user row, then `reply`;
/// the message stays unprocessed, so the turn is still in flight.
async fn start_turn(pool: &SqlitePool, agent_id: &str, question: &str, reply: &str) -> db::Message {
    let message = create_test_message(pool, agent_id, question).await;
    let user_row = ChatMessage::user(question);
    db::append_history_message(pool, agent_id, &user_row, Some(&message.id), Some("user"))
        .await
        .unwrap();
    say(pool, agent_id, ChatRole::Assistant, reply).await;
    message
}

#[tokio::test]
async fn create_ephemeral_agent_round_trips_fields() {
    let pool = test_pool().await;
    let parent = create_test_agent(&pool, "target", None).await;
    for snapshot in [Some(42), None] {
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
            snapshot,
        )
        .await
        .unwrap();
        let reread = agent_row(&pool, &fork.id).await;
        for agent in [&fork, &reread] {
            assert_eq!(
                agent.ephemeral_parent_id.as_deref(),
                Some(parent.id.as_str())
            );
            assert_eq!(agent.ephemeral_history_snapshot_rowid, snapshot);
            assert!(agent.auto_terminate_after_callback);
            assert_eq!(agent.idle_timeout_secs, Some(0));
        }
    }
}

#[tokio::test]
async fn create_agent_leaves_ephemeral_fields_null() {
    let pool = test_pool().await;
    let created = create_test_agent(&pool, "persistent", None).await;
    let reread = agent_row(&pool, &created.id).await;
    for agent in [&created, &reread] {
        assert!(agent.ephemeral_parent_id.is_none());
        assert!(agent.ephemeral_history_snapshot_rowid.is_none());
    }
}

#[tokio::test]
async fn is_revivable_only_for_persistent_agents() {
    let pool = test_pool().await;
    let parent = create_test_agent(&pool, "parent", None).await;
    let fork = fork(&pool, "fork", &parent, None).await;
    for (id, revivable, why) in [
        (parent.id.as_str(), true, "persistent agents are revivable"),
        (
            fork.id.as_str(),
            false,
            "ephemeral forks are never revivable",
        ),
        ("no-such-agent", false, "unknown agents are not revivable"),
    ] {
        assert_eq!(
            db::is_revivable(&pool, id).await.unwrap(),
            revivable,
            "{why}"
        );
    }
}

/// A spawn callback failed out-of-band (e.g. message deletion) ends the fork
/// on the next hook fire, as fulfillment does.
#[tokio::test]
async fn maybe_auto_terminate_fires_on_failed_callback() {
    let pool = test_pool().await;
    let (tx, _rx) = broadcast::channel(16);
    let asker = create_test_agent(&pool, "asker", None).await;
    let (fork, cb) = pinned_fork(&pool, "fork", &asker.id, &asker.id).await;

    db::fail_callback(&pool, &cb.id, "message_deleted")
        .await
        .unwrap();
    let fired = lifecycle::maybe_auto_terminate_after_callback(
        &pool,
        &tx,
        &Default::default(),
        &Default::default(),
        &fork.id,
        &cb.id,
    )
    .await
    .unwrap();

    assert!(
        fired,
        "auto-terminate hook must fire when spawn callback fails"
    );
    assert_eq!(
        agent_row(&pool, &fork.id).await.status,
        AgentStatus::Terminated
    );
}

/// Terminating an asker, ephemeral or persistent, fails its outgoing asks (the
/// answer has no consumer) with a `CallbackFailed` event; each failed spawn
/// callback ends its fork, recursively.
#[tokio::test]
async fn terminating_an_asker_cascades_through_pinned_forks() {
    for ephemeral in [true, false] {
        let pool = test_pool().await;
        let (tx, mut rx) = broadcast::channel(64);
        // A fork's ephemeral_parent_id only needs to name some agent.
        let stub = create_test_agent(&pool, "stub", None).await;
        let a = if ephemeral {
            fork(&pool, "A", &stub, None).await
        } else {
            create_test_agent(&pool, "A", None).await
        };
        let (f1, cb) = pinned_fork(&pool, "F1", &a.id, &stub.id).await;
        let (f2, _) = pinned_fork(&pool, "F2", &f1.id, &stub.id).await;

        let outcome = terminate(&pool, &tx, &a.id, "test").await;
        assert!(outcome.transitioned);
        assert_eq!(
            outcome.outgoing_asks_failed, 1,
            "ephemeral asker: {ephemeral}"
        );
        let failed = callback_row(&pool, &cb.id).await;
        assert_eq!(failed.fail_reason.as_deref(), Some("asker_terminated"));
        assert!(
            drain(&mut rx).iter().any(|e| matches!(e,
                SystemEvent::CallbackFailed { id, reason }
                    if *id == cb.id && reason == "asker_terminated")),
            "CallbackFailed(asker_terminated) for the cascaded callback"
        );
        for fork in [&f1, &f2] {
            assert_eq!(
                agent_row(&pool, &fork.id).await.status,
                AgentStatus::Terminated,
                "{} must cascade (ephemeral asker: {ephemeral})",
                fork.title
            );
        }
    }
}

/// Locks the in-band callback_failed INSERT into the responder's inbox; the
/// event alone would still fire if the INSERT were dropped.
#[tokio::test]
async fn fail_outgoing_asks_writes_callback_failed_message_to_responder_inbox() {
    let pool = test_pool().await;
    let (tx, _rx) = broadcast::channel(64);
    let responder = create_test_agent(&pool, "responder", None).await;
    let asker = fork(&pool, "asker", &responder, None).await;
    let sender = MessageSender::Agent(asker.id.clone());
    let cb = ask_callback(&pool, &sender, Some(&responder.id), 30, "Q?").await;
    db::set_agent_spawn_callback_id(&pool, &asker.id, &cb.id)
        .await
        .unwrap();

    terminate(&pool, &tx, &asker.id, "test").await;

    assert_eq!(
        failed_sender(&pool, &responder.id, &cb.id).await,
        ("agent".to_string(), Some(asker.id)),
        "the responder's callback_failed row names the dying asker"
    );
}

/// Locks the `sender_kind = 'agent' AND sender_id = a.id` NOT EXISTS guard; a
/// typo would auto-terminate agents with pending outbound asks.
#[tokio::test]
async fn list_agents_for_termination_excludes_agent_with_pending_outbound_ask() {
    let pool = test_pool().await;
    let bare = create_test_agent(&pool, "bare", None).await;
    let responder = create_test_agent(&pool, "responder", None).await;
    let asker = create_test_agent(&pool, "asker", None).await;
    create_test_callback(&pool, &asker.id, Some(&responder.id), 30).await;
    let stale = "UPDATE agents SET status = 'idle', last_activity = 0, idle_timeout_secs = 1";
    exec(&pool, stale, &[]).await;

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
async fn get_latest_history_rowid_returns_none_for_empty() {
    let pool = test_pool().await;
    let a = create_test_agent(&pool, "empty", None).await;
    let rowid = db::get_latest_history_rowid(&pool, &a.id).await.unwrap();
    assert!(rowid.is_none());
}

#[tokio::test]
async fn get_latest_history_rowid_returns_max_after_appends() {
    let pool = test_pool().await;
    let a = create_test_agent(&pool, "writer", None).await;
    for (role, text) in [
        (ChatRole::User, "1"),
        (ChatRole::Assistant, "2"),
        (ChatRole::User, "3"),
    ] {
        say(&pool, &a.id, role, text).await;
    }
    let rowid = db::get_latest_history_rowid(&pool, &a.id).await.unwrap();
    assert!(
        rowid.is_some_and(|r| r > 0),
        "MAX(rowid) over non-empty history must return a positive id"
    );
}

/// A fork sees the parent's rows up to its creation-time snapshot, minus
/// trailing rows that are neither `self` nor `system` (else the LLM sees two
/// consecutive user prompts; system rows carry credential-redaction markers),
/// then its own rows.
#[tokio::test]
async fn fork_history_is_trimmed_snapshot_then_own_rows() {
    use ChatRole::{Assistant, System, User};
    type Rows = &'static [(ChatRole, &'static str)];
    // (case, parent rows, parent rows after the fork, fork rows, fork's view)
    let cases: [(&str, Rows, Rows, Rows, Rows); 8] = [
        (
            "clean tail is inherited whole",
            &[(User, "q1"), (Assistant, "a1")],
            &[],
            &[],
            &[(User, "q1"), (Assistant, "a1")],
        ),
        (
            "rows after the snapshot stay invisible",
            &[(Assistant, "pre")],
            &[(Assistant, "post")],
            &[],
            &[(Assistant, "pre")],
        ),
        (
            "a trailing user row is trimmed",
            &[(User, "q1"), (Assistant, "a1"), (User, "dangling-q2")],
            &[],
            &[],
            &[(User, "q1"), (Assistant, "a1")],
        ),
        (
            "consecutive trailing user rows are trimmed",
            &[(Assistant, "a1"), (User, "q0"), (User, "q1"), (User, "q2")],
            &[],
            &[],
            &[(Assistant, "a1")],
        ),
        (
            "a trailing system row is kept",
            &[(Assistant, "a1"), (System, "sys-marker")],
            &[],
            &[],
            &[(Assistant, "a1"), (System, "sys-marker")],
        ),
        ("no parent history seeds nothing", &[], &[], &[], &[]),
        (
            "own rows follow inherited ones",
            &[(Assistant, "parent-self")],
            &[],
            &[(User, "fork-q"), (Assistant, "fork-a")],
            &[
                (Assistant, "parent-self"),
                (User, "fork-q"),
                (Assistant, "fork-a"),
            ],
        ),
        (
            "own marker follows inherited rows",
            &[(Assistant, "parent-self")],
            &[],
            &[(System, "ephemeral marker")],
            &[(Assistant, "parent-self"), (System, "ephemeral marker")],
        ),
    ];
    for (case, parent_rows, late_rows, fork_rows, want) in cases {
        let pool = test_pool().await;
        let parent = create_test_agent(&pool, "P", None).await;
        for (role, text) in parent_rows {
            say(&pool, &parent.id, role.clone(), text).await;
        }
        let snapshot = db::get_latest_history_rowid(&pool, &parent.id)
            .await
            .unwrap();
        assert_eq!(snapshot.is_none(), parent_rows.is_empty(), "{case}");
        let fork = fork(&pool, "F", &parent, snapshot).await;
        for (role, text) in late_rows {
            say(&pool, &parent.id, role.clone(), text).await;
        }
        for (role, text) in fork_rows {
            say(&pool, &fork.id, role.clone(), text).await;
        }

        let view: Vec<_> = db::get_history_messages(&pool, &fork.id)
            .await
            .unwrap()
            .into_iter()
            .map(|m| (m.role, m.content.joined_texts().unwrap_or_default()))
            .collect();
        let want: Vec<_> = want
            .iter()
            .map(|(r, t)| (r.clone(), t.to_string()))
            .collect();
        assert_eq!(view, want, "{case}");
    }
}

/// Compaction leaves parent rows untouched (the inherited view is read-only,
/// which keeps virtual seeding cheap and safe).
#[tokio::test]
async fn compaction_on_fork_does_not_touch_parent_history() {
    let pool = test_pool().await;
    let parent = create_test_agent(&pool, "P", None).await;
    say(&pool, &parent.id, ChatRole::Assistant, "p1").await;
    say(&pool, &parent.id, ChatRole::Assistant, "p2").await;
    let parent_rows = history_len(&pool, &parent.id).await;
    let snapshot = db::get_latest_history_rowid(&pool, &parent.id)
        .await
        .unwrap();
    let fork = fork(&pool, "F", &parent, snapshot).await;
    say(&pool, &fork.id, ChatRole::Assistant, "fork-work").await;

    let summary = ChatMessage::system("compacted");
    db::replace_history_with_summary(&pool, &fork.id, &summary)
        .await
        .unwrap();

    assert_eq!(
        history_len(&pool, &parent.id).await,
        parent_rows,
        "compacting a fork must NOT delete the parent's rows"
    );
    // The summary was built from the inherited rows too, so the fork drops its
    // snapshot bound and sees only the summary. Re-inheriting them would both
    // duplicate that content and stop the fork's prompt from ever shrinking.
    let history = db::get_history_messages(&pool, &fork.id).await.unwrap();
    assert_eq!(history.len(), 1, "post-compaction fork view: summary only");
}

/// Regression: persistent agents skip the ephemeral branch of the same loader.
#[tokio::test]
async fn persistent_agent_history_load_is_unchanged() {
    let pool = test_pool().await;
    let a = create_test_agent(&pool, "persistent", None).await;
    say(&pool, &a.id, ChatRole::User, "q").await;
    say(&pool, &a.id, ChatRole::Assistant, "a").await;

    let history = db::get_history_messages(&pool, &a.id).await.unwrap();
    assert_eq!(history.len(), 2);
    assert_eq!(history[0].role, ChatRole::User);
    assert_eq!(history[1].role, ChatRole::Assistant);
}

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

    // Locks phrasing so ask_agent vs send_message routing choice doesn't drift.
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

/// Forks must render byte-identical system prompts to their target (prompt
/// cache hits); the agent id is not baked into the prompt.
#[tokio::test]
async fn fork_inherits_target_identity_for_prompt_cache_stability() {
    let pool = test_pool().await;
    let target = db::create_agent(
        &pool,
        db::NewAgent {
            role: Some("researcher"),
            idle_timeout_secs: Some(0),
            system_prompt: Some("system addendum text"),
            model: Some("powerful"),
            ..db::NewAgent::new("specialist")
        },
    )
    .await
    .unwrap();

    let fork = identity_fork(&pool, &target).await;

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
    assert!(fork.ephemeral_parent_id.is_some());
    assert!(fork.auto_terminate_after_callback);
}

/// The whole ask_agent setup (fork, system marker, callback, queued message)
/// never writes the target's agent_history; use the fork's history instead.
#[tokio::test]
async fn target_history_unchanged_after_fork_creation_flow() {
    let pool = test_pool().await;
    let target = create_test_agent(&pool, "target", None).await;
    say(&pool, &target.id, ChatRole::Assistant, "preexisting").await;
    let before = history_len(&pool, &target.id).await;

    let asker = create_test_agent(&pool, "asker", None).await;
    let fork = identity_fork(&pool, &target).await;
    say(&pool, &fork.id, ChatRole::System, "ephemeral marker").await;
    let asker = MessageSender::Agent(asker.id.clone());
    let cb = ask_callback(&pool, &asker, Some(&fork.id), 30, "Q").await;
    db::set_agent_spawn_callback_id(&pool, &fork.id, &cb.id)
        .await
        .unwrap();
    let request = db::NewMessage {
        msg_type: db::MessageType::CallbackRequest,
        workstream: target.workstream.as_deref(),
        callback_id: Some(&cb.id),
        ..db::NewMessage::new(&asker, &fork.id, "Q")
    };
    db::create_message(&pool, request).await.unwrap();

    assert_eq!(
        history_len(&pool, &target.id).await,
        before,
        "target's permanent history row count must be unchanged"
    );
    assert_eq!(
        history_len(&pool, &fork.id).await,
        1,
        "fork must have exactly 1 own row (the system marker)"
    );
    let fork = agent_row(&pool, &fork.id).await;
    assert_eq!(fork.spawn_callback_id.as_deref(), Some(cb.id.as_str()));
}

/// Forks share their target's title (prompt cache); without this filter
/// send_message's title fallback would hit "Multiple agents named X".
#[tokio::test]
async fn get_agent_by_title_excludes_ephemeral_forks() {
    let pool = test_pool().await;
    let target = create_test_agent(&pool, "Researcher", None).await;
    fork(&pool, "Researcher", &target, None).await;

    let hit = db::get_agent_by_title(&pool, "Researcher").await.unwrap();
    let hit = hit.expect("get_agent_by_title must return the persistent target");
    assert_eq!(
        hit.id, target.id,
        "get_agent_by_title must return the persistent target, not the fork"
    );
}

/// Forks are answer-only and short-lived: an id found by search would go
/// stale (message lost) once they auto-terminate.
#[tokio::test]
async fn search_agents_excludes_ephemeral_forks() {
    let pool = test_pool().await;
    let target = create_test_agent(&pool, "specialist", Some("researcher")).await;
    db::create_ephemeral_agent(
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

    for (title, role) in [
        (Some("specialist"), None),
        (None, Some("researcher")),
        (None, None),
    ] {
        let found = db::search_agents(&pool, title, role, None, 100)
            .await
            .unwrap();
        let ids: Vec<_> = found.iter().map(|a| a.id.as_str()).collect();
        assert_eq!(
            ids,
            [target.id.as_str()],
            "search {title:?}/{role:?} must exclude forks"
        );
    }
}

/// ask_agent setup-failure cleanup: terminating a half-built fork (with or
/// without its spawn callback yet) ends it and fails that callback, so the
/// asker is not left holding a forever-pending ask.
#[tokio::test]
async fn half_built_fork_terminates_and_fails_its_callback() {
    for with_callback in [false, true] {
        let pool = test_pool().await;
        let (tx, _rx) = broadcast::channel(16);
        let asker = create_test_agent(&pool, "asker", None).await;
        let target = create_test_agent(&pool, "T", None).await;
        let fork = fork(&pool, "T", &target, None).await;
        let mut cb = None;
        if with_callback {
            let asker = MessageSender::Agent(asker.id.clone());
            let created = ask_callback(&pool, &asker, Some(&fork.id), 30, "Q").await;
            db::set_agent_spawn_callback_id(&pool, &fork.id, &created.id)
                .await
                .unwrap();
            cb = Some(created);
        }

        let outcome = terminate(&pool, &tx, &fork.id, "ephemeral_setup_failed").await;
        assert!(
            outcome.transitioned,
            "fork must terminate (callback: {with_callback})"
        );
        assert_eq!(outcome.obligations_failed, usize::from(with_callback));
        assert_eq!(outcome.outgoing_asks_failed, 0, "no outgoing asks");
        assert_eq!(
            agent_row(&pool, &fork.id).await.status,
            AgentStatus::Terminated
        );
        if let Some(cb) = cb {
            let cb = callback_row(&pool, &cb.id).await;
            assert_eq!(cb.status, db::CallbackStatus::Failed);
        }
    }
}

/// GraphNode.ephemeral_parent_id anchors a fork to its target (orbital render).
#[tokio::test]
async fn graph_nodes_include_ephemeral_parent_id() {
    let pool = test_pool().await;
    let target = create_test_agent(&pool, "target", None).await;
    let fork = fork(&pool, "target", &target, None).await;

    let (nodes, _edges) = db::get_graph_data(&pool).await.unwrap();
    let node = |id: &str| nodes.iter().find(|n| n.id == id).expect("graph node");
    assert_eq!(
        node(&fork.id).ephemeral_parent_id.as_deref(),
        Some(target.id.as_str()),
        "fork's GraphNode must carry ephemeral_parent_id pointing at its target"
    );
    assert!(
        node(&target.id).ephemeral_parent_id.is_none(),
        "persistent agent's GraphNode must have ephemeral_parent_id = None"
    );
}

/// In-flight asks draw one dotted `asked` edge per asker→target pair (never
/// asker→fork) carrying the pending count, so the visualizer need not dedup;
/// the edge is transient and drops once the asks are answered.
#[tokio::test]
async fn graph_asked_edges_aggregate_per_target_and_drop_when_answered() {
    for asks in [1, 3] {
        let pool = test_pool().await;
        let asker = create_test_agent(&pool, "asker", None).await;
        let target = create_test_agent(&pool, "target", None).await;
        let mut callbacks = Vec::new();
        for _ in 0..asks {
            let (_fork, cb) = pinned_fork(&pool, "target", &asker.id, &target.id).await;
            callbacks.push(cb);
        }

        let (_, edges) = db::get_graph_data(&pool).await.unwrap();
        let asked: Vec<_> = edges.iter().filter(|e| e.kind == "asked").collect();
        assert_eq!(asked.len(), 1, "{asks} parallel asks share one edge");
        assert_eq!(asked[0].from, asker.id);
        assert_eq!(
            asked[0].to, target.id,
            "asked edge must point at target, NOT at fork"
        );
        assert_eq!(asked[0].pending_callback_count, asks);

        for cb in &callbacks {
            db::fulfill_callback(&pool, &cb.id).await.unwrap();
        }
        let (_, edges) = db::get_graph_data(&pool).await.unwrap();
        assert!(
            !edges.iter().any(|e| e.kind == "asked"),
            "fulfilled callbacks must drop their asked edge"
        );
    }
}

/// AgentSpawned carries ephemeral_parent_id (the visualizer's fork-vs-
/// persistent switch, null when persistent) and the target's parent_id.
#[test]
fn agent_spawned_event_carries_ephemeral_parent_id_for_forks() {
    let ev = SystemEvent::AgentSpawned {
        id: "fork-id".into(),
        parent_id: Some("inherited-from-target".into()),
        title: "target".into(),
        role: None,
        ephemeral_parent_id: Some("target-id".into()),
        avatar_path: None,
    };
    let json = serde_json::to_value(&ev).unwrap();
    assert_eq!(json["type"], "agent_spawned");
    assert_eq!(json["ephemeral_parent_id"], "target-id");
    assert_eq!(json["parent_id"], "inherited-from-target");

    let persistent = SystemEvent::AgentSpawned {
        id: "persistent-id".into(),
        parent_id: Some("user-or-agent".into()),
        title: "regular".into(),
        role: None,
        ephemeral_parent_id: None,
        avatar_path: None,
    };
    let json = serde_json::to_value(&persistent).unwrap();
    assert!(json["ephemeral_parent_id"].is_null());
}

/// Message-flow edges are kind="message", drawn solid unlike "asked" edges.
#[tokio::test]
async fn graph_message_edges_have_kind_message() {
    let pool = test_pool().await;
    let a = create_test_agent(&pool, "a", None).await;
    let b = create_test_agent(&pool, "b", None).await;
    let sender = MessageSender::Agent(a.id.clone());
    db::create_message(&pool, db::NewMessage::new(&sender, &b.id, "hi"))
        .await
        .unwrap();

    let (_, edges) = db::get_graph_data(&pool).await.unwrap();
    let msg_edge = edges
        .iter()
        .find(|e| e.from == a.id && e.to == b.id)
        .expect("message edge a→b");
    assert_eq!(msg_edge.kind, "message");
}

/// Callback askers round-trip through `Callback.asker`: a user, or the system
/// (`sender_id` NULL; ephemeral-schedule fork spawns use it).
#[tokio::test]
async fn callback_askers_round_trip() {
    let pool = test_pool().await;
    insert_user(&pool, "u1", "alice").await;
    let target = create_test_agent(&pool, "T", None).await;
    for asker in [MessageSender::User("u1".into()), MessageSender::System] {
        let created = ask_callback(&pool, &asker, Some(&target.id), 30, "what is X?").await;
        let reread = callback_row(&pool, &created.id).await;
        for cb in [&created, &reread] {
            assert_eq!(cb.asker, asker);
            assert_eq!(cb.to_agent.as_deref(), Some(target.id.as_str()));
            assert_eq!(cb.question.as_deref(), Some("what is X?"));
            assert!(cb.response_payload.is_none());
        }
    }
}

/// The callbacks CHECK: (system, sender_id NULL) XOR (agent|user, sender_id
/// NOT NULL).
#[tokio::test]
async fn callbacks_check_constraint_pairs_sender_kind_with_sender_id() {
    let pool = test_pool().await;
    let a = create_test_agent(&pool, "A", None).await;
    for (kind, sender_id) in [("agent", None), ("system", Some("stray-id"))] {
        let insert = sqlx::query(
            "INSERT INTO callbacks (id, sender_kind, sender_id, to_agent, status, created_at, expected_wait_secs)
             VALUES ('cb1', ?, ?, ?, 'pending', 0, 30)",
        )
        .bind(kind)
        .bind(sender_id)
        .bind(&a.id)
        .execute(&pool)
        .await;
        assert!(
            insert.is_err(),
            "DB must reject a {kind}-kind callback with sender_id {sender_id:?}"
        );
    }
}

/// Users have no inbox: their answers persist as `response_payload`.
#[tokio::test]
async fn store_user_callback_response_persists_payload() {
    let pool = test_pool().await;
    insert_user(&pool, "u1", "alice").await;
    let target = create_test_agent(&pool, "T", None).await;
    let user = MessageSender::User("u1".into());
    let cb = ask_callback(&pool, &user, Some(&target.id), 30, "q").await;

    db::set_callback_response_payload(&pool, &cb.id, "the answer is X")
        .await
        .unwrap();

    let reread = callback_row(&pool, &cb.id).await;
    assert_eq!(reread.response_payload.as_deref(), Some("the answer is X"));
}

/// Multiplayer isolation: user B must NOT see user A's outbound asks.
#[tokio::test]
async fn get_user_asked_callbacks_isolates_users() {
    let pool = test_pool().await;
    insert_user(&pool, "alice", "Alice").await;
    insert_user(&pool, "bob", "Bob").await;
    let target = create_test_agent(&pool, "T", None).await;
    let alice = MessageSender::User("alice".into());
    let bob = MessageSender::User("bob".into());
    let alice_cb = ask_callback(&pool, &alice, Some(&target.id), 30, "alice's question").await;
    ask_callback(&pool, &bob, Some(&target.id), 30, "bob's question").await;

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

/// Responder-terminate cascade: the callback_failed row in the asker's inbox
/// names the responder as an agent sender; unbound it defaults to 'user'+NULL
/// and misrenders.
#[tokio::test]
async fn fail_pending_obligations_writes_callback_failed_message_with_typed_sender() {
    let pool = test_pool().await;
    let asker = create_test_agent(&pool, "asker", None).await;
    let responder = create_test_agent(&pool, "responder", None).await;
    let sender = MessageSender::Agent(asker.id.clone());
    let cb = ask_callback(&pool, &sender, Some(&responder.id), 30, "Q?").await;

    let failed = db::fail_pending_obligations(
        &pool,
        &responder.id,
        db::ObligationFailReason::Terminated,
        &Default::default(),
    )
    .await
    .unwrap();
    assert_eq!(
        failed.len(),
        1,
        "exactly one obligation should have been failed"
    );

    assert_eq!(
        failed_sender(&pool, &asker.id, &cb.id).await,
        ("agent".to_string(), Some(responder.id)),
        "the asker's callback_failed row names the dying responder"
    );
}

/// A user asker's callback fails without an inbox row (`to_agent` would be
/// NULL); lifecycle emits `UserCallbackFailed` instead.
#[tokio::test]
async fn fail_pending_obligations_skips_message_insert_for_user_asker() {
    let pool = test_pool().await;
    let (_target, fork, cb) = alice_asks_a_fork(&pool).await;

    let failed = db::fail_pending_obligations(
        &pool,
        &fork.id,
        db::ObligationFailReason::Terminated,
        &Default::default(),
    )
    .await
    .unwrap();
    assert_eq!(failed.len(), 1, "the user's pending ask is failed");
    assert_eq!(failed[0].id, cb.id);

    let sql = "SELECT COUNT(*) FROM messages WHERE callback_id = ?";
    let messages: i64 = scalar(&pool, sql, &[&cb.id]).await;
    assert_eq!(
        messages, 0,
        "no callback_failed message must be written for user-asker callbacks"
    );
}

#[tokio::test]
async fn lifecycle_terminate_emits_user_callback_failed_for_user_asker() {
    let pool = test_pool().await;
    let (tx, mut rx) = broadcast::channel(64);
    let (_target, fork, cb) = alice_asks_a_fork(&pool).await;
    db::set_agent_spawn_callback_id(&pool, &fork.id, &cb.id)
        .await
        .unwrap();

    terminate(&pool, &tx, &fork.id, "test").await;

    assert!(
        drain(&mut rx).iter().any(|e| matches!(e,
            SystemEvent::UserCallbackFailed { callback_id, user_id, .. }
                if *callback_id == cb.id && user_id == "alice")),
        "UserCallbackFailed SSE must fire when fork terminates while a user's ask is pending"
    );
}

/// The asked-edge query unifies agent and user askers; a user asker draws
/// from `user:<id>`, the message-flow edge convention.
#[tokio::test]
async fn graph_asked_edge_for_user_asker_uses_user_prefix() {
    let pool = test_pool().await;
    let (target, _fork, _cb) = alice_asks_a_fork(&pool).await;

    let (_nodes, edges) = db::get_graph_data(&pool).await.unwrap();
    let asked: Vec<&db::GraphEdge> = edges.iter().filter(|e| e.kind == "asked").collect();
    assert_eq!(asked.len(), 1);
    assert_eq!(asked[0].from, "user:alice");
    assert_eq!(asked[0].to, target.id);
}

/// The pending-count query must skip user-asker rows (no agent sender) or
/// `/graph` fails to decode them and 500s while any user ask is pending;
/// agent-to-agent counts must survive that filter.
#[tokio::test]
async fn get_graph_data_survives_pending_user_callback_with_agent_message_edges() {
    let pool = test_pool().await;
    alice_asks_a_fork(&pool).await;
    let a = create_test_agent(&pool, "asker", None).await;
    let b = create_test_agent(&pool, "responder", None).await;
    let sender = MessageSender::Agent(a.id.clone());
    db::create_message(&pool, db::NewMessage::new(&sender, &b.id, "hi"))
        .await
        .unwrap();
    create_test_callback(&pool, &a.id, Some(&b.id), 30).await;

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

/// `POST /agents/{id}/ask` admission: anonymous callers get 401 and a fork
/// is not an askable target (400).
#[tokio::test]
async fn post_agents_id_ask_admission() {
    let (app, pool) = test_app().await;
    let user = Api::login(&app, "test_user").await;
    let target = create_test_agent(&pool, "T", None).await;
    let fork = fork(&pool, "T", &target, None).await;
    for (caller, agent_id, status) in [
        (Api::anon(&app), &target.id, StatusCode::UNAUTHORIZED),
        (user, &fork.id, StatusCode::BAD_REQUEST),
    ] {
        let uri = format!("/api/v1/agents/{agent_id}/ask");
        caller
            .post(&uri, json!({ "question": "q" }))
            .await
            .is(status);
    }
}

#[tokio::test]
async fn post_agents_id_ask_creates_user_callback_and_fork() {
    let (api, pool) = Api::authed().await;
    let target = create_test_agent(&pool, "specialist", Some("researcher")).await;

    let uri = format!("/api/v1/agents/{}/ask", target.id);
    let reply = api
        .post(&uri, json!({ "question": "what's the weather?" }))
        .await;
    assert!(
        reply.header("location").starts_with("/api/v1/callbacks/"),
        "ask returns a Location header pointing at the callback"
    );
    let body = reply.is(StatusCode::ACCEPTED);
    let fork_id = body["fork_id"].as_str().unwrap();
    let callback_id = body["callback_id"].as_str().unwrap();

    let fork = agent_row(&pool, fork_id).await;
    assert_eq!(
        fork.ephemeral_parent_id.as_deref(),
        Some(target.id.as_str())
    );
    assert!(fork.auto_terminate_after_callback);

    let cb = callback_row(&pool, callback_id).await;
    assert!(
        matches!(cb.asker, MessageSender::User(_)),
        "expected user asker, got {:?}",
        cb.asker
    );
    assert_eq!(cb.to_agent.as_deref(), Some(fork_id));

    let queued: i64 = scalar(
        &pool,
        "SELECT COUNT(*) FROM messages
         WHERE to_agent = ? AND sender_kind = 'user' AND msg_type = 'callback_request'",
        &[fork_id],
    )
    .await;
    assert_eq!(queued, 1, "one CallbackRequest from the user is queued");
}

#[tokio::test]
async fn post_agents_id_ask_leaves_target_history_unchanged() {
    let (api, pool) = Api::authed().await;
    let target = create_test_agent(&pool, "T", None).await;
    say(&pool, &target.id, ChatRole::Assistant, "preexisting").await;
    let before = history_len(&pool, &target.id).await;

    let uri = format!("/api/v1/agents/{}/ask", target.id);
    api.post(&uri, json!({ "question": "q" }))
        .await
        .is(StatusCode::ACCEPTED);

    assert_eq!(
        history_len(&pool, &target.id).await,
        before,
        "target history must not be touched by user ask"
    );
}

/// End-to-end multiplayer isolation through the HTTP layer.
#[tokio::test]
async fn get_callbacks_asked_returns_only_current_users_callbacks() {
    let (app, pool) = test_app().await;
    let alice = Api::login(&app, "alice").await;
    let bob = Api::login(&app, "bob").await;
    let target = create_test_agent(&pool, "T", None).await;
    let uri = format!("/api/v1/agents/{}/ask", target.id);
    let asks = [(&alice, "alice's q"), (&bob, "bob's q")];
    for (user, question) in asks {
        user.post(&uri, json!({ "question": question }))
            .await
            .is(StatusCode::ACCEPTED);
    }

    for (user, question) in asks {
        let asked = user.get("/api/v1/callbacks/asked").await.ok();
        assert_eq!(asked.as_array().unwrap().len(), 1, "{question} only");
        assert_eq!(asked[0]["question"], question);
    }
}

/// A mid-turn fork must not inherit the in-flight turn: its inbound user row
/// (message still unprocessed) and the partial reply after it.
#[tokio::test]
async fn pre_inflight_snapshot_excludes_in_flight_turn() {
    let pool = test_pool().await;
    let parent = create_test_agent(&pool, "P", None).await;
    say(&pool, &parent.id, ChatRole::Assistant, "settled-answer").await;
    let settled = db::get_latest_history_rowid(&pool, &parent.id)
        .await
        .unwrap()
        .unwrap();
    start_turn(&pool, &parent.id, "what is the status?", "partial-reply").await;

    let snap = db::get_pre_inflight_snapshot_rowid(&pool, &parent.id)
        .await
        .unwrap();
    assert_eq!(
        snap,
        Some(settled),
        "snapshot must exclude the in-flight turn and land on the last settled row"
    );
    let fork = fork(&pool, "F", &parent, snap).await;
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
    let parent = create_test_agent(&pool, "P", None).await;
    let done = start_turn(&pool, &parent.id, "done question", "done answer").await;
    db::mark_message_processed(&pool, &done.id).await.unwrap();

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
    let pool = test_pool().await;
    let parent = create_test_agent(&pool, "P", None).await;
    start_turn(&pool, &parent.id, "first question", "partial-first-reply").await;

    let snap = db::get_pre_inflight_snapshot_rowid(&pool, &parent.id)
        .await
        .unwrap();
    let fork = fork(&pool, "F", &parent, snap).await;
    let history = db::get_history_messages(&pool, &fork.id).await.unwrap();
    assert!(
        history.is_empty(),
        "no settled history before the in-flight turn → fork inherits nothing"
    );
}
