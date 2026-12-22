//! Agent-sent urgent messages: `send_message` with `priority: true` creates a
//! standard-typed message with priority urgency and signals the recipient's
//! interrupt channel; combined with `request_callback` it makes an urgent ask.
//! The flag is rejected alongside `callback_id` and for self-sends; a plain
//! send must not signal, while callback answers always signal the asker.

use crate::common::{
    callback_row, create_test_agent, create_test_callback, exec, fork, scalar, test_pool,
    wait_until, ToolResultExt, WAIT_DEADLINE,
};
use crate::support::{assert_priority_signal, inbox, Tools};
use saturn::db::{self, CallbackStatus, MessageSender, MessageType, Urgency};
use saturn::events::SystemEvent;
use saturn::interrupt::InterruptCause;
use serde_json::json;

#[tokio::test]
async fn priority_send_creates_priority_message_and_signals_interrupt() {
    let pool = test_pool().await;
    let tools = Tools::new(&pool);
    let sender = create_test_agent(&pool, "sender", None).await;
    let receiver = create_test_agent(&pool, "receiver", None).await;
    let mut interrupt = tools.watch(&receiver.id);
    let mut events = tools.rig.events.subscribe();

    let args = json!({ "to_agent": "receiver", "payload": "critical update", "priority": true });
    tools.run(&sender.id, "send_message", args).await.ok();

    let received = inbox(&pool, &receiver.id).await;
    assert_eq!(received.len(), 1);
    assert_eq!(received[0].msg_type, MessageType::Standard);
    assert_eq!(received[0].urgency, Urgency::Priority);
    assert_eq!(received[0].sender, MessageSender::Agent(sender.id.clone()));
    assert_priority_signal(&mut interrupt, "priority send");
    match events.try_recv().expect("a message.sent event") {
        SystemEvent::MessageSent {
            msg_type,
            urgency,
            sender: event_sender,
            ..
        } => {
            assert_eq!(msg_type, "standard");
            assert_eq!(urgency, "priority");
            assert_eq!(event_sender, MessageSender::Agent(sender.id));
        }
        other => panic!("expected MessageSent, got {other:?}"),
    }
}

#[tokio::test]
async fn send_resolves_exact_titles_and_ids_deterministically() {
    let pool = test_pool().await;
    let tools = Tools::new(&pool);
    let sender = create_test_agent(&pool, "sender", None).await;
    let receiver = create_test_agent(&pool, "recipient", None).await;

    let duplicate = db::create_agent(&pool, db::NewAgent::new("recipient"))
        .await
        .expect_err("active persistent titles must remain unique")
        .to_string()
        .to_lowercase();
    assert!(
        duplicate.contains("unique") || duplicate.contains("constraint"),
        "the title uniqueness constraint makes title resolution deterministic"
    );

    for recipient in [&receiver.title, &receiver.id] {
        let args = json!({ "to_agent": recipient, "payload": recipient });
        tools.run(&sender.id, "send_message", args).await.ok();
    }
    assert_eq!(
        inbox(&pool, &receiver.id).await.len(),
        2,
        "both exact title and UUID sends reach the target"
    );
}

#[tokio::test]
async fn send_and_ask_accept_unique_id_prefixes_and_reject_ambiguous_ones() {
    let pool = test_pool().await;
    let tools = Tools::new(&pool);
    let sender = create_test_agent(&pool, "sender", None).await;
    let one = "c0de0001-0000-4000-8000-000000000001";
    let two = "c0de0002-0000-4000-8000-000000000002";
    for (title, id) in [("one", one), ("two", two)] {
        let agent = create_test_agent(&pool, title, None).await;
        exec(
            &pool,
            "UPDATE agents SET id = ? WHERE id = ?",
            &[id, &agent.id],
        )
        .await;
    }

    let args = json!({ "to_agent": "c0de0001", "payload": "hi" });
    tools.run(&sender.id, "send_message", args).await.ok();
    assert_eq!(inbox(&pool, one).await.len(), 1, "unique prefix must send");

    for tool in ["send_message", "ask_agent"] {
        for (target, expect) in [("c0de", "more ID characters"), ("c0d", "at least 4")] {
            let args = json!({ "to_agent": target, "target_agent": target, "payload": "x", "question": "x" });
            let msg = tools.run(&sender.id, tool, args).await.err();
            assert!(msg.contains(expect), "{tool} {target}: {msg}");
        }
    }
    assert!(inbox(&pool, two).await.is_empty());
}

#[tokio::test]
async fn send_rejects_ephemeral_recipient_ids_without_creating_delivery_or_callback() {
    let pool = test_pool().await;
    let tools = Tools::new(&pool);
    let sender = create_test_agent(&pool, "sender", None).await;
    let parent = create_test_agent(&pool, "parent", None).await;
    let fork = fork(&pool, "fork", &parent, Some(0)).await;

    let args =
        json!({ "to_agent": fork.id, "payload": "do not deliver", "request_callback": true });
    tools.run(&sender.id, "send_message", args).await.err();

    for table in ["messages", "callbacks"] {
        let rows: i64 = scalar(&pool, &format!("SELECT COUNT(*) FROM {table}"), &[]).await;
        assert_eq!(rows, 0, "a rejected fork send created a row in {table}");
    }
}

#[tokio::test]
async fn send_prefers_id_over_another_agents_matching_title() {
    let pool = test_pool().await;
    let tools = Tools::new(&pool);
    let sender = create_test_agent(&pool, "sender", None).await;
    let id_owner = create_test_agent(&pool, "id owner", None).await;
    let title_owner = create_test_agent(&pool, &id_owner.id, None).await;

    let args = json!({ "to_agent": id_owner.id, "payload": "ID wins" });
    tools.run(&sender.id, "send_message", args).await.ok();

    assert_eq!(
        inbox(&pool, &id_owner.id).await.len(),
        1,
        "the UUID owner receives a colliding recipient value"
    );
    assert!(
        inbox(&pool, &title_owner.id).await.is_empty(),
        "the title holder must not receive an ID-precedence send"
    );
}

#[tokio::test]
async fn fulfilled_callback_removes_its_queued_reminder_before_next_turn() {
    let pool = test_pool().await;
    let tools = Tools::new(&pool);
    let requester = create_test_agent(&pool, "requester", None).await;
    let responder = create_test_agent(&pool, "responder", None).await;
    let helper = create_test_agent(&pool, "helper", None).await;
    let next = || async {
        let message = db::get_next_message(&pool, &responder.id, None)
            .await
            .unwrap();
        message.expect("a queued message")
    };

    let args = json!({ "to_agent": responder.id, "payload": "original request", "request_callback": true });
    let request = tools.run(&requester.id, "send_message", args).await.ok();
    let inbound_id = request["callback_id"].as_str().unwrap();
    let original = next().await;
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
    let notice = db::NewMessage {
        msg_type: MessageType::System,
        ..db::NewMessage::new(
            &MessageSender::System,
            &responder.id,
            "ordinary system notice",
        )
    };
    let ordinary = db::create_message(&pool, notice).await.unwrap();

    let args =
        json!({ "to_agent": helper.id, "payload": "delegated work", "request_callback": true });
    let delegated = tools.run(&responder.id, "send_message", args).await.ok();
    let helper_request = db::get_next_message(&pool, &helper.id, None)
        .await
        .unwrap()
        .expect("helper callback request");
    db::mark_message_processed(&pool, &helper_request.id)
        .await
        .unwrap();
    let args = json!({ "callback_id": delegated["callback_id"], "payload": "helper answer" });
    tools.run(&helper.id, "send_message", args).await.ok();
    let intervening = next().await;
    assert_eq!(
        intervening.msg_type,
        MessageType::CallbackResponse,
        "callback response outranks system messages"
    );
    db::mark_message_processed(&pool, &intervening.id)
        .await
        .unwrap();

    let args = json!({ "callback_id": inbound_id, "payload": "final answer" });
    tools.run(&responder.id, "send_message", args).await.ok();

    assert!(
        db::get_message(&pool, &reminder.id)
            .await
            .unwrap()
            .is_none(),
        "fulfillment must remove the queued reminder it made stale"
    );
    let queued = next().await;
    assert_eq!(queued.id, ordinary.id, "ordinary system messages remain");
    db::mark_message_processed(&pool, &queued.id).await.unwrap();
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
    let tools = Tools::new(&pool);
    let sender = create_test_agent(&pool, "sender", None).await;
    let receiver = create_test_agent(&pool, "receiver", None).await;
    let interrupt = tools.watch(&receiver.id);

    let args = json!({ "to_agent": "receiver", "payload": "routine update" });
    tools.run(&sender.id, "send_message", args).await.ok();

    assert_eq!(
        inbox(&pool, &receiver.id).await[0].msg_type,
        MessageType::Standard
    );
    assert!(
        !interrupt.has_changed().unwrap(),
        "a standard send must not signal the interrupt channel"
    );
}

#[tokio::test]
async fn priority_bypasses_recipient_workstream_filter() {
    let pool = test_pool().await;
    let tools = Tools::new(&pool);
    let sender = create_test_agent(&pool, "sender", None).await;
    let receiver = create_test_agent(&pool, "receiver", None).await;
    db::set_agent_workstream(&pool, &receiver.id, Some("alpha"))
        .await
        .unwrap();

    // The sender has no workstream, so both messages land untagged.
    for (payload, priority) in [("routine", false), ("urgent", true)] {
        let args = json!({ "to_agent": "receiver", "payload": payload, "priority": priority });
        tools.run(&sender.id, "send_message", args).await.ok();
    }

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
    let tools = Tools::new(&pool);
    let sender = create_test_agent(&pool, "sender", None).await;
    let receiver = create_test_agent(&pool, "receiver", None).await;
    let mut interrupt = tools.watch(&receiver.id);

    let args = json!({
        "to_agent": "receiver",
        "payload": "urgent + answer me",
        "priority": true,
        "request_callback": true
    });
    let response = tools.run(&sender.id, "send_message", args).await.ok();
    let cb_id = response["callback_id"].as_str().unwrap();

    let received = inbox(&pool, &receiver.id).await;
    assert_eq!(received.len(), 1);
    assert_eq!(received[0].msg_type, MessageType::CallbackRequest);
    assert_eq!(received[0].urgency, Urgency::Priority);
    assert_eq!(received[0].callback_id.as_deref(), Some(cb_id));
    assert_eq!(
        callback_row(&pool, cb_id).await.status,
        CallbackStatus::Pending,
        "urgent ask creates a live obligation"
    );
    assert_priority_signal(&mut interrupt, "urgent ask");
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
    let tools = Tools::new(&pool);
    let sender = create_test_agent(&pool, "sender", None).await;
    let receiver = create_test_agent(&pool, "receiver", None).await;

    for args in [
        json!({ "to_agent": "receiver", "payload": "p", "priority": true }),
        json!({ "to_agent": "receiver", "payload": "p", "priority": true, "request_callback": true }),
    ] {
        let mut interrupt = tools.watch(&receiver.id);
        let mut lock = pool.acquire().await.unwrap();
        sqlx::query("BEGIN IMMEDIATE")
            .execute(&mut *lock)
            .await
            .unwrap();
        let send = tools.run(&sender.id, "send_message", args.clone());
        let release = async {
            wait_until(
                "signal while publication is blocked",
                WAIT_DEADLINE,
                || async { interrupt.has_changed().unwrap() },
            )
            .await;
            sqlx::query("COMMIT").execute(&mut *lock).await.unwrap();
        };
        let (result, ()) = tokio::join!(send, release);
        result.ok();
        assert_eq!(
            *interrupt.borrow_and_update(),
            Some(InterruptCause::PriorityMessage),
            "{args}"
        );
        drop(lock);
        tools.interrupts.lock().unwrap().remove(&receiver.id);
    }
    assert_eq!(inbox(&pool, &receiver.id).await.len(), 2);
}

/// Answers always wake a mid-turn asker, like user answers and failure
/// notices; the reply keeps its `callback_response` type and normal urgency.
#[tokio::test]
async fn agent_callback_answer_signals_asker_interrupt() {
    let pool = test_pool().await;
    let tools = Tools::new(&pool);
    let asker = create_test_agent(&pool, "asker", None).await;
    let responder = create_test_agent(&pool, "responder", None).await;
    let cb = create_test_callback(&pool, &asker.id, Some(&responder.id), 60).await;
    let mut interrupt = tools.watch(&asker.id);

    let args = json!({ "callback_id": cb.id, "payload": "here is the answer" });
    tools.run(&responder.id, "send_message", args).await.ok();

    let received = inbox(&pool, &asker.id).await;
    assert_eq!(received.len(), 1);
    assert_eq!(received[0].msg_type, MessageType::CallbackResponse);
    assert_eq!(received[0].urgency, Urgency::Normal);
    assert_priority_signal(&mut interrupt, "callback answer");
}

#[tokio::test]
async fn priority_rejected_with_callback_id_or_to_self() {
    let pool = test_pool().await;
    let tools = Tools::new(&pool);
    let asker = create_test_agent(&pool, "asker", None).await;
    let responder = create_test_agent(&pool, "responder", None).await;
    let cb = create_test_callback(&pool, &asker.id, Some(&responder.id), 60).await;
    let asker_interrupt = tools.watch(&asker.id);
    let responder_interrupt = tools.watch(&responder.id);

    let args = json!({ "callback_id": cb.id, "payload": "answer", "priority": true });
    tools.run(&responder.id, "send_message", args).await.err();
    let args = json!({ "to_agent": "responder", "payload": "note to self", "priority": true });
    tools.run(&responder.id, "send_message", args).await.err();

    assert_eq!(
        callback_row(&pool, &cb.id).await.status,
        CallbackStatus::Pending,
        "rejection must not consume the callback"
    );
    for (agent, interrupt) in [(&asker, asker_interrupt), (&responder, responder_interrupt)] {
        assert!(inbox(&pool, &agent.id).await.is_empty(), "{}", agent.title);
        assert!(
            !interrupt.has_changed().unwrap(),
            "{} signaled",
            agent.title
        );
    }
}
