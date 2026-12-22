//! Batching of pending same-class messages into one turn.
//!
//! `get_next_message_batch` pulls the next eligible message PLUS the other
//! pending messages of the same dispatch class so rapid sends collapse into a
//! single turn. Arms: user standard (normal or urgent, any user) and urgent
//! agent standard (same sender only). Callback / system classes never fold.

use crate::common::{
    agent_row, create_test_agent, exec, mock_llm, openai_chat_sse, run_turn,
    test_app_with_config_and_state, test_config, test_executor, test_pool,
};
use saturn::db::{self, MessageSender, MessageType, Urgency};
use sqlx::SqlitePool;

use MessageType::{CallbackRequest, CallbackResponse, Standard};
use Urgency::{Normal, Priority};

#[derive(Clone, Copy)]
enum Who {
    User,
    AgentA,
    AgentB,
}

/// One pending message: sender, class, urgency, workstream tag, `created_at`.
type Row = (Who, MessageType, Urgency, Option<&'static str>, i64);

struct Inbox {
    pool: SqlitePool,
    agent: String,
    senders: [MessageSender; 3],
}

impl Inbox {
    async fn new() -> Self {
        Self::on(test_pool().await).await
    }

    async fn on(pool: SqlitePool) -> Self {
        let agent = create_test_agent(&pool, "alpha", None).await.id;
        let a = create_test_agent(&pool, "beta", None).await.id;
        let b = create_test_agent(&pool, "gamma", None).await.id;
        let senders = [
            MessageSender::User("u1".into()),
            MessageSender::Agent(a),
            MessageSender::Agent(b),
        ];
        Self {
            pool,
            agent,
            senders,
        }
    }

    /// Inserts with an explicit `created_at`, since helper timestamps tie at 1s.
    async fn insert(&self, payload: &str, row: &Row) -> String {
        let (who, msg_type, urgency, workstream, created_at) = row;
        let message = db::NewMessage {
            msg_type: msg_type.clone(),
            urgency: *urgency,
            workstream: *workstream,
            ..db::NewMessage::new(&self.senders[*who as usize], &self.agent, payload)
        };
        let id = db::create_message(&self.pool, message).await.unwrap().id;
        let sql = "UPDATE messages SET created_at = ? WHERE id = ?";
        exec(&self.pool, sql, &[&created_at.to_string(), &id]).await;
        id
    }

    async fn batch(&self, workstream: Option<&str>) -> Vec<db::Message> {
        db::get_next_message_batch(&self.pool, &self.agent, workstream)
            .await
            .unwrap()
    }

    async fn processed(&self, id: &str) -> bool {
        let message = db::get_message(&self.pool, id).await.unwrap().unwrap();
        message.processed
    }
}

fn user(at: i64) -> Row {
    (Who::User, Standard, Normal, None, at)
}

#[tokio::test]
async fn batch_folds_only_its_dispatch_class() {
    let urgent = |who, at| (who, Standard, Priority, None, at);
    let agent = |at| (Who::AgentA, Standard, Normal, None, at);
    type Case = (
        &'static str,
        Option<&'static str>,
        Vec<Row>,
        &'static [usize],
    );
    let cases: [Case; 12] = [
        ("empty inbox yields empty batch", None, vec![], &[]),
        ("single pending message", None, vec![user(100)], &[0]),
        (
            "two user standards batch FIFO",
            None,
            vec![user(100), user(200)],
            &[0, 1],
        ),
        (
            "callback_response outranks standard and never batches",
            None,
            vec![user(100), (Who::User, CallbackResponse, Normal, None, 200)],
            &[1],
        ),
        (
            "urgent batches with urgent only, FIFO",
            None,
            vec![urgent(Who::User, 100), urgent(Who::User, 200), user(50)],
            &[0, 1],
        ),
        (
            "urgent siblings batch regardless of workstream",
            Some("ws1"),
            vec![
                urgent(Who::User, 100),
                (Who::User, Standard, Priority, Some("ws2"), 200),
            ],
            &[0, 1],
        ),
        (
            "urgent agent batch folds the same sender only",
            None,
            vec![
                urgent(Who::AgentA, 100),
                urgent(Who::AgentB, 150),
                urgent(Who::AgentA, 200),
            ],
            &[0, 2],
        ),
        (
            "user urgent batch excludes agent-origin urgent messages",
            None,
            vec![
                urgent(Who::User, 100),
                urgent(Who::AgentA, 150),
                urgent(Who::User, 200),
            ],
            &[0, 2],
        ),
        (
            "normal agent standard delivers solo",
            None,
            vec![agent(100), agent(200)],
            &[0],
        ),
        (
            "only same-workstream standards batch",
            Some("ws1"),
            vec![
                (Who::User, Standard, Normal, Some("ws1"), 100),
                (Who::User, Standard, Normal, Some("ws1"), 200),
                (Who::User, Standard, Normal, Some("ws2"), 150),
            ],
            &[0, 1],
        ),
        (
            "agent-origin standard is not folded into a user batch",
            None,
            vec![user(100), agent(150), user(200)],
            &[0, 2],
        ),
        (
            "agent-origin head delivers solo",
            None,
            vec![agent(100), user(200)],
            &[0],
        ),
    ];
    for (why, workstream, rows, expected) in cases {
        let inbox = Inbox::new().await;
        if workstream.is_some() {
            db::set_agent_workstream(&inbox.pool, &inbox.agent, workstream)
                .await
                .unwrap();
        }
        for (i, row) in rows.iter().enumerate() {
            inbox.insert(&format!("m{i}"), row).await;
        }

        let batch = inbox.batch(workstream).await;

        let got: Vec<&str> = batch.iter().map(|m| m.payload.as_str()).collect();
        let want: Vec<String> = expected.iter().map(|i| format!("m{i}")).collect();
        assert_eq!(got, want, "{why}");
        for (m, i) in batch.iter().zip(expected) {
            assert_eq!((&m.msg_type, m.urgency), (&rows[*i].1, rows[*i].2), "{why}");
        }
        let head = db::get_next_message(&inbox.pool, &inbox.agent, workstream)
            .await
            .unwrap();
        assert_eq!(
            head.map(|m| m.id),
            batch.first().map(|m| m.id.clone()),
            "{why}: batch head is the single-fetch head"
        );
    }
}

/// The head is re-prepended, not taken from the rest query's
/// `created_at ASC, id ASC` order, so a tied sibling with a lower id
/// cannot displace it.
#[tokio::test]
async fn head_leads_batch_even_when_created_at_ties_with_sibling() {
    let inbox = Inbox::new().await;
    inbox.insert("m1", &user(100)).await;
    inbox.insert("m2", &user(100)).await;

    let head = db::get_next_message(&inbox.pool, &inbox.agent, None)
        .await
        .unwrap()
        .expect("a head must be selected");
    let batch = inbox.batch(None).await;

    assert_eq!(batch.len(), 2, "both tied standards batch together");
    assert_eq!(batch[0].id, head.id, "head stays first despite the tie");
}

/// Two-key dequeue: urgency first, class rank second, FIFO third.
#[tokio::test]
async fn urgency_outranks_class_and_class_rank_breaks_ties_within_urgency() {
    let inbox = Inbox::new().await;
    let normal_cb = inbox
        .insert("cb", &(Who::User, CallbackResponse, Normal, None, 100))
        .await;
    let urgent_std = inbox
        .insert("urgent-std", &(Who::User, Standard, Priority, None, 200))
        .await;
    let urgent_ask = inbox
        .insert(
            "urgent-ask",
            &(Who::User, CallbackRequest, Priority, None, 300),
        )
        .await;

    let mut order = Vec::new();
    while let Some(m) = db::get_next_message(&inbox.pool, &inbox.agent, None)
        .await
        .unwrap()
    {
        db::mark_message_processed(&inbox.pool, &m.id)
            .await
            .unwrap();
        order.push(m.id);
    }
    assert_eq!(order, vec![urgent_ask, urgent_std, normal_cb]);
}

/// A downgraded writer may still insert `msg_type='priority'`; the read
/// path folds it to Standard + Priority so it keeps its queue jump.
#[tokio::test]
async fn legacy_priority_msg_type_row_reads_as_urgent_standard() {
    let inbox = Inbox::new().await;
    exec(
        &inbox.pool,
        "INSERT INTO messages (id, to_agent, msg_type, payload, processed, created_at, sender_kind)
         VALUES ('legacy', ?, 'priority', 'old row', 0, 100, 'user')",
        &[&inbox.agent],
    )
    .await;

    let m = db::get_message(&inbox.pool, "legacy")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(m.msg_type, Standard);
    assert_eq!(m.urgency, Priority);
}

/// The real turn appends each batched message as its own history row, FIFO.
#[tokio::test]
async fn executed_batch_lands_one_history_row_per_message_fifo() {
    let server = mock_llm(vec![openai_chat_sse("done", &[])]).await;
    let (_, state) = test_app_with_config_and_state(test_config()).await;
    let inbox = Inbox::on(state.pool.clone()).await;
    let mut ids = Vec::new();
    for (i, at) in [300, 100, 200].into_iter().enumerate() {
        ids.push((at, inbox.insert(&format!("m{i}"), &user(at)).await));
    }
    ids.sort();
    let expected: Vec<String> = ids.into_iter().map(|(_, id)| id).collect();
    let ctx = test_executor(&state, "openai::gpt-4o", &format!("{}/v1/", server.uri()));
    let agent = agent_row(&inbox.pool, &inbox.agent).await;

    run_turn(&ctx, &agent).await;

    let landed: Vec<String> = sqlx::query_scalar(
        "SELECT message_id FROM agent_history
         WHERE agent_id = ? AND message_id IS NOT NULL ORDER BY rowid",
    )
    .bind(&inbox.agent)
    .fetch_all(&inbox.pool)
    .await
    .unwrap();
    assert_eq!(
        landed, expected,
        "one history row per batched message, FIFO"
    );
}

#[tokio::test]
async fn mark_messages_processed_is_atomic_and_tolerates_unknown_ids() {
    let inbox = Inbox::new().await;
    let first = inbox.insert("a", &user(100)).await;
    let second = inbox.insert("b", &user(200)).await;

    // RAISE(ABORT) on the 2nd row must roll back the whole batched UPDATE.
    let trigger = format!(
        "CREATE TRIGGER fail_second BEFORE UPDATE ON messages
         WHEN NEW.id = '{second}' BEGIN SELECT RAISE(ABORT, 'boom'); END"
    );
    exec(&inbox.pool, &trigger, &[]).await;
    db::mark_messages_processed(&inbox.pool, &[first.clone(), second.clone()])
        .await
        .expect_err("mid-batch UPDATE must surface the abort");
    exec(&inbox.pool, "DROP TRIGGER fail_second", &[]).await;
    for id in [&first, &second] {
        assert!(!inbox.processed(id).await, "rollback left {id} processed");
    }
    assert_eq!(inbox.batch(None).await.len(), 2, "both re-deliverable");

    let ids: Vec<String> = inbox.batch(None).await.into_iter().map(|m| m.id).collect();
    let mixed = [ids[0].clone(), "does-not-exist".to_string(), ids[1].clone()];
    db::mark_messages_processed(&inbox.pool, &mixed)
        .await
        .expect("unknown id must not error the call");
    for id in [&first, &second] {
        assert!(inbox.processed(id).await, "known sibling {id} not marked");
    }
    assert!(inbox.batch(None).await.is_empty(), "inbox drained");
}
