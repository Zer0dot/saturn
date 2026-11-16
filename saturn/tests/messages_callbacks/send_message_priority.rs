//! Agent-sent urgent messages: `send_message` with `priority: true` creates a
//! standard-typed message with priority urgency and signals the recipient's
//! interrupt channel; combined with `request_callback` it makes an urgent ask.
//! The flag is rejected alongside `callback_id` and for self-sends; a plain
//! send must not signal, while callback answers always signal the asker.

use saturn::config::Config;
use saturn::credentials::CredentialKey;
use saturn::db::{self, MessageSender, MessageType, Urgency};
use saturn::events::SystemEvent;
use saturn::interrupt::InterruptCause;
use saturn::mcp::{McpSpawnConfig, McpSupervisor};
use saturn::skills::sync_wait;
use saturn::tools::{execute_tool, ToolContext, ToolResult};
use saturn::watcher::WatcherRuntime;
use serde_json::json;
use sqlx::SqlitePool;
use std::collections::HashMap;
use tokio::sync::{broadcast, watch};

use crate::common::{create_test_agent, test_pool};

/// Owns every `ToolContext` dependency so tests can borrow a context per call.
struct Harness {
    config: Config,
    resolved_tiers: saturn::config::ResolvedTiers,
    sandbox: saturn::tools::sandbox::SandboxPolicy,
    protected_paths: saturn::tools::protected::ProtectedPaths,
    credential_key: CredentialKey,
    mcp: McpSupervisor,
    watcher_runtime: WatcherRuntime,
    interrupt_map: saturn::InterruptMap,
    sync_parked: sync_wait::SyncParked,
    injected_integrations: Vec<saturn::db::Integration>,
    mcp_namespace_map: HashMap<String, (String, String)>,
    events: broadcast::Sender<SystemEvent>,
}

impl Harness {
    fn new(pool: &SqlitePool) -> Self {
        let config = Config::default();
        let resolved_tiers = config.resolve_tiers().expect("default tiers resolve");
        let (events, _) = broadcast::channel(64);
        Self {
            resolved_tiers,
            sandbox: saturn::tools::sandbox::SandboxPolicy::default(),
            protected_paths: saturn::tools::protected::ProtectedPaths::default(),
            credential_key: CredentialKey::from_secret("test-credential-key-at-least-32-bytes!"),
            mcp: McpSupervisor::new(pool.clone(), McpSpawnConfig::default()),
            watcher_runtime: WatcherRuntime::new(),
            interrupt_map: saturn::InterruptMap::default(),
            sync_parked: sync_wait::new_parked(),
            injected_integrations: Vec::new(),
            mcp_namespace_map: HashMap::new(),
            events,
            config,
        }
    }

    fn ctx<'a>(&'a self, pool: &'a SqlitePool, agent_id: &'a str) -> ToolContext<'a> {
        ToolContext {
            pool,
            agent_id,
            config: &self.config.tools,
            workspace: &self.config.workspace,
            limits: &self.config.limits,
            skills: &self.config.skills,
            mcp_config: &self.config.mcp,
            api: &self.config.api,
            events: &self.events,
            sandbox: &self.sandbox,
            protected_paths: &self.protected_paths,
            uploads_dir: "data/uploads",
            injected_integrations: &self.injected_integrations,
            resolved_tiers: &self.resolved_tiers,
            workspace_dir: None,
            shared_dir: None,
            github: None,
            github_config: &self.config.github,
            credential_key: &self.credential_key,
            mcp: &self.mcp,
            demos: Default::default(),
            mcp_namespace_map: &self.mcp_namespace_map,
            ephemeral_parent_id: None,
            is_skill_scout: false,
            interrupt_map: &self.interrupt_map,
            sync_parked: &self.sync_parked,
            watcher_runtime: &self.watcher_runtime,
        }
    }

    fn install_channel(&self, agent_id: &str) -> watch::Receiver<Option<InterruptCause>> {
        let (tx, rx) = watch::channel::<Option<InterruptCause>>(None);
        self.interrupt_map
            .lock()
            .unwrap()
            .insert(agent_id.to_string(), tx.into());
        rx
    }
}

#[tokio::test]
async fn priority_send_creates_priority_message_and_signals_interrupt() {
    let pool = test_pool().await;
    let harness = Harness::new(&pool);
    let sender = create_test_agent(&pool, "sender", None).await;
    let receiver = create_test_agent(&pool, "receiver", None).await;
    let mut interrupt_rx = harness.install_channel(&receiver.id);
    let mut events_rx = harness.events.subscribe();

    let result = execute_tool(
        &harness.ctx(&pool, &sender.id),
        "send_message",
        &json!({ "to_agent": "receiver", "payload": "critical update", "priority": true }),
    )
    .await;

    assert!(
        matches!(result, ToolResult::Success(_)),
        "priority send must succeed"
    );

    let inbox = db::get_agent_inbox(&pool, &receiver.id, true)
        .await
        .unwrap();
    assert_eq!(inbox.len(), 1);
    assert_eq!(inbox[0].msg_type, MessageType::Standard);
    assert_eq!(inbox[0].urgency, Urgency::Priority);
    assert_eq!(inbox[0].sender, MessageSender::Agent(sender.id.clone()));

    assert!(
        interrupt_rx.has_changed().unwrap(),
        "recipient's interrupt channel must be signaled"
    );
    assert_eq!(
        *interrupt_rx.borrow_and_update(),
        Some(InterruptCause::PriorityMessage)
    );

    let event = events_rx.try_recv().expect("a message.sent event");
    match event {
        SystemEvent::MessageSent {
            msg_type,
            urgency,
            sender: event_sender,
            ..
        } => {
            assert_eq!(msg_type, "standard");
            assert_eq!(urgency, "priority");
            assert_eq!(event_sender, MessageSender::Agent(sender.id.clone()));
        }
        other => panic!("expected MessageSent, got {other:?}"),
    }
}

#[tokio::test]
async fn send_resolves_exact_titles_and_ids_deterministically() {
    let pool = test_pool().await;
    let harness = Harness::new(&pool);
    let sender = create_test_agent(&pool, "sender", None).await;
    let receiver = create_test_agent(&pool, "recipient", None).await;

    let duplicate = db::create_agent(
        &pool,
        "recipient",
        None,
        None,
        None,
        None,
        None,
        None,
        false,
    )
    .await
    .expect_err("active persistent titles must remain unique");
    assert!(
        format!("{duplicate}").to_lowercase().contains("unique")
            || format!("{duplicate}").to_lowercase().contains("constraint"),
        "the title uniqueness constraint makes title resolution deterministic"
    );

    for recipient in [receiver.title.as_str(), receiver.id.as_str()] {
        let result = execute_tool(
            &harness.ctx(&pool, &sender.id),
            "send_message",
            &json!({ "to_agent": recipient, "payload": recipient }),
        )
        .await;
        assert!(
            matches!(result, ToolResult::Success(_)),
            "send_message must resolve the exact {recipient:?} recipient"
        );
    }

    let inbox = db::get_agent_inbox(&pool, &receiver.id, true)
        .await
        .unwrap();
    assert_eq!(
        inbox.len(),
        2,
        "both exact title and UUID sends reach the target"
    );
}

#[tokio::test]
async fn send_and_ask_accept_unique_id_prefixes_and_reject_ambiguous_ones() {
    let pool = test_pool().await;
    let harness = Harness::new(&pool);
    let sender = create_test_agent(&pool, "sender", None).await;
    let mut ids = Vec::new();
    for (title, id) in [
        ("one", "c0de0001-0000-4000-8000-000000000001"),
        ("two", "c0de0002-0000-4000-8000-000000000002"),
    ] {
        let agent = create_test_agent(&pool, title, None).await;
        sqlx::query("UPDATE agents SET id = ? WHERE id = ?")
            .bind(id)
            .bind(&agent.id)
            .execute(&pool)
            .await
            .unwrap();
        ids.push(id);
    }

    let ok = execute_tool(
        &harness.ctx(&pool, &sender.id),
        "send_message",
        &json!({ "to_agent": "c0de0001", "payload": "hi" }),
    )
    .await;
    assert!(
        matches!(ok, ToolResult::Success(_)),
        "unique prefix must send"
    );
    assert_eq!(
        db::get_agent_inbox(&pool, ids[0], true)
            .await
            .unwrap()
            .len(),
        1
    );

    for tool in ["send_message", "ask_agent"] {
        for (target, expect) in [("c0de", "more ID characters"), ("c0d", "at least 4")] {
            let result = execute_tool(
                &harness.ctx(&pool, &sender.id),
                tool,
                &json!({ "to_agent": target, "target_agent": target, "payload": "x", "question": "x" }),
            )
            .await;
            match result {
                ToolResult::Error(msg) => assert!(msg.contains(expect), "{tool} {target}: {msg}"),
                _ => panic!("{tool} {target} must fail"),
            }
        }
    }
    assert_eq!(
        db::get_agent_inbox(&pool, ids[1], true)
            .await
            .unwrap()
            .len(),
        0
    );
}

#[tokio::test]
async fn send_rejects_ephemeral_recipient_ids_without_creating_delivery_or_callback() {
    let pool = test_pool().await;
    let harness = Harness::new(&pool);
    let sender = create_test_agent(&pool, "sender", None).await;
    let parent = create_test_agent(&pool, "parent", None).await;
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
        Some(0),
    )
    .await
    .expect("live ephemeral fork");

    let result = execute_tool(
        &harness.ctx(&pool, &sender.id),
        "send_message",
        &json!({ "to_agent": fork.id, "payload": "do not deliver", "request_callback": true }),
    )
    .await;
    assert!(
        matches!(result, ToolResult::Error(_)),
        "fork IDs are not addressable"
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM messages")
            .fetch_one(&pool)
            .await
            .unwrap(),
        0,
        "rejected fork sends must not create a message"
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM callbacks")
            .fetch_one(&pool)
            .await
            .unwrap(),
        0,
        "rejected fork sends must not create a callback"
    );
}

#[tokio::test]
async fn send_prefers_id_over_another_agents_matching_title() {
    let pool = test_pool().await;
    let harness = Harness::new(&pool);
    let sender = create_test_agent(&pool, "sender", None).await;
    let id_owner = create_test_agent(&pool, "id owner", None).await;
    let title_owner = create_test_agent(&pool, &id_owner.id, None).await;

    let result = execute_tool(
        &harness.ctx(&pool, &sender.id),
        "send_message",
        &json!({ "to_agent": id_owner.id, "payload": "ID wins" }),
    )
    .await;
    assert!(matches!(result, ToolResult::Success(_)));
    assert_eq!(
        db::get_agent_inbox(&pool, &id_owner.id, true)
            .await
            .unwrap()
            .len(),
        1,
        "the UUID owner receives a colliding recipient value"
    );
    assert!(
        db::get_agent_inbox(&pool, &title_owner.id, true)
            .await
            .unwrap()
            .is_empty(),
        "the title holder must not receive an ID-precedence send"
    );
}

#[tokio::test]
async fn fulfilled_callback_removes_its_queued_reminder_before_next_turn() {
    let pool = test_pool().await;
    let harness = Harness::new(&pool);
    let requester = create_test_agent(&pool, "requester", None).await;
    let responder = create_test_agent(&pool, "responder", None).await;
    let helper = create_test_agent(&pool, "helper", None).await;

    let ToolResult::Success(request) = execute_tool(
        &harness.ctx(&pool, &requester.id),
        "send_message",
        &json!({
            "to_agent": responder.id,
            "payload": "original request",
            "request_callback": true
        }),
    )
    .await
    else {
        panic!("UUID-addressed callback request must succeed");
    };
    let inbound_id = request["callback_id"]
        .as_str()
        .expect("request_callback returns an id");
    let original = db::get_next_message(&pool, &responder.id, None)
        .await
        .unwrap()
        .expect("callback request");
    assert_eq!(original.msg_type, MessageType::CallbackRequest);
    db::mark_message_processed(&pool, &original.id)
        .await
        .unwrap();

    let reminder = db::enqueue_callback_ping(
        &pool,
        &responder.id,
        30,
        saturn::dispatcher::ping::build_ping_payload,
    )
    .await
    .unwrap()
    .expect("pending callback reminder");
    assert_eq!(reminder.msg_type, MessageType::System);

    let ordinary = db::create_message(
        &pool,
        &MessageSender::System,
        &responder.id,
        MessageType::System,
        Urgency::Normal,
        None,
        "ordinary system notice",
        None,
        None,
    )
    .await
    .unwrap();

    let ToolResult::Success(delegated) = execute_tool(
        &harness.ctx(&pool, &responder.id),
        "send_message",
        &json!({
            "to_agent": helper.id,
            "payload": "delegated work",
            "request_callback": true
        }),
    )
    .await
    else {
        panic!("UUID-addressed delegated callback must succeed");
    };
    let delegated_id = delegated["callback_id"]
        .as_str()
        .expect("delegated callback id");
    let helper_request = db::get_next_message(&pool, &helper.id, None)
        .await
        .unwrap()
        .expect("helper callback request");
    db::mark_message_processed(&pool, &helper_request.id)
        .await
        .unwrap();

    assert!(matches!(
        execute_tool(
            &harness.ctx(&pool, &helper.id),
            "send_message",
            &json!({ "callback_id": delegated_id, "payload": "helper answer" }),
        )
        .await,
        ToolResult::Success(_)
    ));
    let intervening = db::get_next_message(&pool, &responder.id, None)
        .await
        .unwrap()
        .expect("callback response outranks system messages");
    assert_eq!(intervening.msg_type, MessageType::CallbackResponse);
    db::mark_message_processed(&pool, &intervening.id)
        .await
        .unwrap();

    assert!(matches!(
        execute_tool(
            &harness.ctx(&pool, &responder.id),
            "send_message",
            &json!({ "callback_id": inbound_id, "payload": "final answer" }),
        )
        .await,
        ToolResult::Success(_)
    ));

    assert!(
        db::get_message(&pool, &reminder.id)
            .await
            .unwrap()
            .is_none(),
        "fulfillment must remove the queued reminder it made stale"
    );
    let next = db::get_next_message(&pool, &responder.id, None)
        .await
        .unwrap()
        .expect("ordinary system messages remain queued");
    assert_eq!(next.id, ordinary.id);
    db::mark_message_processed(&pool, &next.id).await.unwrap();
    assert!(
        db::get_next_message(&pool, &responder.id, None)
            .await
            .unwrap()
            .is_none(),
        "no stale callback reminder may reach the following turn"
    );
}

#[tokio::test]
async fn standard_send_does_not_signal_interrupt() {
    let pool = test_pool().await;
    let harness = Harness::new(&pool);
    let sender = create_test_agent(&pool, "sender", None).await;
    let receiver = create_test_agent(&pool, "receiver", None).await;
    let interrupt_rx = harness.install_channel(&receiver.id);

    let result = execute_tool(
        &harness.ctx(&pool, &sender.id),
        "send_message",
        &json!({ "to_agent": "receiver", "payload": "routine update" }),
    )
    .await;

    assert!(matches!(result, ToolResult::Success(_)));
    let inbox = db::get_agent_inbox(&pool, &receiver.id, true)
        .await
        .unwrap();
    assert_eq!(inbox[0].msg_type, MessageType::Standard);
    assert!(
        !interrupt_rx.has_changed().unwrap(),
        "a standard send must not signal the interrupt channel"
    );
}

#[tokio::test]
async fn priority_bypasses_recipient_workstream_filter() {
    let pool = test_pool().await;
    let harness = Harness::new(&pool);
    let sender = create_test_agent(&pool, "sender", None).await;
    let receiver = create_test_agent(&pool, "receiver", None).await;
    db::set_agent_workstream(&pool, &receiver.id, Some("alpha"))
        .await
        .unwrap();

    // Sender has no workstream, so both messages land untagged (NULL).
    for (payload, priority) in [("routine", false), ("urgent", true)] {
        let result = execute_tool(
            &harness.ctx(&pool, &sender.id),
            "send_message",
            &json!({ "to_agent": "receiver", "payload": payload, "priority": priority }),
        )
        .await;
        assert!(matches!(result, ToolResult::Success(_)));
    }

    // Dequeue as the dispatcher would for a receiver working in "alpha":
    // the untagged standard message is filtered out, priority jumps through.
    let head = db::get_next_message(&pool, &receiver.id, Some("alpha"))
        .await
        .unwrap()
        .expect("priority message must dequeue despite the workstream filter");
    assert_eq!(head.urgency, Urgency::Priority);
    assert_eq!(head.payload, "urgent");

    db::mark_message_processed(&pool, &head.id).await.unwrap();
    assert!(
        db::get_next_message(&pool, &receiver.id, Some("alpha"))
            .await
            .unwrap()
            .is_none(),
        "the untagged standard message must stay filtered by the workstream"
    );
}

#[tokio::test]
async fn urgent_ask_creates_urgent_callback_request_and_signals() {
    let pool = test_pool().await;
    let harness = Harness::new(&pool);
    let sender = create_test_agent(&pool, "sender", None).await;
    let receiver = create_test_agent(&pool, "receiver", None).await;
    let mut interrupt_rx = harness.install_channel(&receiver.id);

    let result = execute_tool(
        &harness.ctx(&pool, &sender.id),
        "send_message",
        &json!({
            "to_agent": "receiver",
            "payload": "urgent + answer me",
            "priority": true,
            "request_callback": true
        }),
    )
    .await;

    let ToolResult::Success(response) = result else {
        panic!("urgent ask must succeed");
    };
    let cb_id = response["callback_id"]
        .as_str()
        .expect("urgent ask returns a callback_id");

    let inbox = db::get_agent_inbox(&pool, &receiver.id, true)
        .await
        .unwrap();
    assert_eq!(inbox.len(), 1);
    assert_eq!(inbox[0].msg_type, MessageType::CallbackRequest);
    assert_eq!(inbox[0].urgency, Urgency::Priority);
    assert_eq!(inbox[0].callback_id.as_deref(), Some(cb_id));

    let status: String = sqlx::query_scalar("SELECT status FROM callbacks WHERE id = ?")
        .bind(cb_id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(status, "pending", "urgent ask creates a live obligation");

    assert!(
        interrupt_rx.has_changed().unwrap(),
        "urgent ask must signal the recipient's interrupt channel"
    );
    assert_eq!(
        *interrupt_rx.borrow_and_update(),
        Some(InterruptCause::PriorityMessage)
    );
}

/// The priority signal must fire BEFORE the message is published (publishing
/// first lets the dispatcher install the new turn's channel, which the late
/// signal would abort). With the DB write-locked, `exec` must signal while
/// its publication is still blocked.
#[tokio::test]
async fn priority_signal_fires_before_message_publication() {
    let dir = tempfile::tempdir().unwrap();
    let options = sqlx::sqlite::SqliteConnectOptions::new()
        .filename(dir.path().join("order.db"))
        .create_if_missing(true)
        .journal_mode(sqlx::sqlite::SqliteJournalMode::Wal)
        .busy_timeout(std::time::Duration::from_secs(30));
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(2)
        .connect_with(options)
        .await
        .unwrap();
    db::run_migrations(&pool).await.unwrap();
    let harness = Harness::new(&pool);
    let sender = create_test_agent(&pool, "sender", None).await;
    let receiver = create_test_agent(&pool, "receiver", None).await;

    for args in [
        json!({ "to_agent": "receiver", "payload": "p", "priority": true }),
        json!({ "to_agent": "receiver", "payload": "p", "priority": true, "request_callback": true }),
    ] {
        let mut interrupt_rx = harness.install_channel(&receiver.id);
        let mut lock = pool.acquire().await.unwrap();
        sqlx::query("BEGIN IMMEDIATE")
            .execute(&mut *lock)
            .await
            .unwrap();
        let ctx = harness.ctx(&pool, &sender.id);
        let send = execute_tool(&ctx, "send_message", &args);
        let release = async {
            crate::common::wait_until(
                "signal while publication is blocked",
                crate::common::WAIT_DEADLINE,
                || async { interrupt_rx.has_changed().unwrap() },
            )
            .await;
            sqlx::query("COMMIT").execute(&mut *lock).await.unwrap();
        };
        let (result, ()) = tokio::join!(send, release);
        assert!(
            matches!(result, ToolResult::Success(_)),
            "send completes once unblocked: {args}"
        );
        assert_eq!(
            *interrupt_rx.borrow_and_update(),
            Some(InterruptCause::PriorityMessage)
        );
        drop(lock);
        harness.interrupt_map.lock().unwrap().remove(&receiver.id);
    }
    assert_eq!(
        db::get_agent_inbox(&pool, &receiver.id, true)
            .await
            .unwrap()
            .len(),
        2
    );
}

#[tokio::test]
async fn agent_callback_answer_signals_asker_interrupt() {
    // Decision: answers always wake a mid-turn asker, matching the user-answer
    // and failure-notice paths.
    let pool = test_pool().await;
    let harness = Harness::new(&pool);
    let asker = create_test_agent(&pool, "asker", None).await;
    let responder = create_test_agent(&pool, "responder", None).await;
    let cb = crate::common::create_test_callback(&pool, &asker.id, Some(&responder.id), 60).await;
    let mut interrupt_rx = harness.install_channel(&asker.id);

    let result = execute_tool(
        &harness.ctx(&pool, &responder.id),
        "send_message",
        &json!({ "callback_id": cb.id, "payload": "here is the answer" }),
    )
    .await;

    assert!(matches!(result, ToolResult::Success(_)));
    let inbox = db::get_agent_inbox(&pool, &asker.id, true).await.unwrap();
    assert_eq!(inbox.len(), 1);
    // Urgent treatment must not change the wire type — pairing survives.
    assert_eq!(inbox[0].msg_type, MessageType::CallbackResponse);
    assert_eq!(inbox[0].urgency, Urgency::Normal);

    assert!(
        interrupt_rx.has_changed().unwrap(),
        "an agent's callback answer must signal the asker's interrupt channel"
    );
    assert_eq!(
        *interrupt_rx.borrow_and_update(),
        Some(InterruptCause::PriorityMessage)
    );
}

#[tokio::test]
async fn priority_with_callback_id_rejected_and_callback_stays_pending() {
    let pool = test_pool().await;
    let harness = Harness::new(&pool);
    let asker = create_test_agent(&pool, "asker", None).await;
    let responder = create_test_agent(&pool, "responder", None).await;
    let cb = crate::common::create_test_callback(&pool, &asker.id, Some(&responder.id), 60).await;
    let interrupt_rx = harness.install_channel(&asker.id);

    let result = execute_tool(
        &harness.ctx(&pool, &responder.id),
        "send_message",
        &json!({ "callback_id": cb.id, "payload": "answer", "priority": true }),
    )
    .await;

    assert!(
        matches!(result, ToolResult::Error(_)),
        "priority + callback_id must be rejected"
    );
    let status: String = sqlx::query_scalar("SELECT status FROM callbacks WHERE id = ?")
        .bind(&cb.id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(status, "pending", "rejection must not consume the callback");
    let inbox = db::get_agent_inbox(&pool, &asker.id, true).await.unwrap();
    assert!(inbox.is_empty());
    assert!(!interrupt_rx.has_changed().unwrap());
}

#[tokio::test]
async fn priority_to_self_rejected() {
    let pool = test_pool().await;
    let harness = Harness::new(&pool);
    let sender = create_test_agent(&pool, "sender", None).await;
    let interrupt_rx = harness.install_channel(&sender.id);

    let result = execute_tool(
        &harness.ctx(&pool, &sender.id),
        "send_message",
        &json!({ "to_agent": "sender", "payload": "note to self", "priority": true }),
    )
    .await;

    assert!(
        matches!(result, ToolResult::Error(_)),
        "priority-to-self must be rejected"
    );
    let inbox = db::get_agent_inbox(&pool, &sender.id, true).await.unwrap();
    assert!(inbox.is_empty());
    assert!(
        !interrupt_rx.has_changed().unwrap(),
        "a rejected self-priority must not signal the sender's own channel"
    );
}
