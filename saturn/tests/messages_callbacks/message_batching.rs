//! Batching of pending same-class messages into one turn.
//!
//! `get_next_message_batch` pulls the next eligible message PLUS the other
//! pending messages of the same dispatch class so rapid sends collapse into a
//! single turn. Arms: user standard (normal or urgent, any user) and urgent
//! agent standard (same sender only). Callback / system classes never fold.

use saturn::db::{self, MessageSender, MessageType, Urgency};
use sqlx::SqlitePool;

use crate::common::{create_test_agent, test_pool};

/// Sets `created_at` explicitly — FIFO tests need it since helper timestamps tie at 1s.
async fn insert_msg(
    pool: &SqlitePool,
    to: &str,
    payload: &str,
    msg_type: MessageType,
    workstream: Option<&str>,
    created_at: i64,
) -> String {
    insert_msg_from(
        pool,
        &MessageSender::User("u1".into()),
        to,
        payload,
        msg_type,
        Urgency::Normal,
        workstream,
        created_at,
    )
    .await
}

/// User-sent urgent standard message (the old Priority-typed shape).
async fn insert_urgent(
    pool: &SqlitePool,
    to: &str,
    payload: &str,
    workstream: Option<&str>,
    created_at: i64,
) -> String {
    insert_msg_from(
        pool,
        &MessageSender::User("u1".into()),
        to,
        payload,
        MessageType::Standard,
        Urgency::Priority,
        workstream,
        created_at,
    )
    .await
}

/// Like `insert_msg` but with an explicit sender + urgency, for mixing traffic.
#[allow(clippy::too_many_arguments)]
async fn insert_msg_from(
    pool: &SqlitePool,
    sender: &MessageSender,
    to: &str,
    payload: &str,
    msg_type: MessageType,
    urgency: Urgency,
    workstream: Option<&str>,
    created_at: i64,
) -> String {
    let m = db::create_message(
        pool,
        db::NewMessage {
            msg_type,
            urgency,
            workstream,
            ..db::NewMessage::new(sender, to, payload)
        },
    )
    .await
    .unwrap();
    sqlx::query("UPDATE messages SET created_at = ? WHERE id = ?")
        .bind(created_at)
        .bind(&m.id)
        .execute(pool)
        .await
        .unwrap();
    m.id
}

#[tokio::test]
async fn two_pending_standards_batch_in_fifo_order() {
    let pool = test_pool().await;
    let agent = create_test_agent(&pool, "alpha", None).await;

    let first = insert_msg(&pool, &agent.id, "first", MessageType::Standard, None, 100).await;
    let second = insert_msg(&pool, &agent.id, "second", MessageType::Standard, None, 200).await;

    let batch = db::get_next_message_batch(&pool, &agent.id, None)
        .await
        .unwrap();

    assert_eq!(batch.len(), 2, "both pending standards must batch together");
    assert_eq!(batch[0].id, first, "FIFO: oldest first");
    assert_eq!(batch[1].id, second, "FIFO: newest second");
    assert_eq!(batch[0].payload, "first");
    assert_eq!(batch[1].payload, "second");
}

#[tokio::test]
async fn head_leads_batch_even_when_created_at_ties_with_sibling() {
    // Explicit re-prepend (not the rest query's `created_at ASC, id ASC` order) pins the
    // head to batch[0], even when a same-created_at sibling would sort ahead by lower id.
    let pool = test_pool().await;
    let agent = create_test_agent(&pool, "alpha", None).await;

    insert_msg(&pool, &agent.id, "m1", MessageType::Standard, None, 100).await;
    insert_msg(&pool, &agent.id, "m2", MessageType::Standard, None, 100).await;

    let head = db::get_next_message(&pool, &agent.id, None)
        .await
        .unwrap()
        .expect("a head must be selected");

    let batch = db::get_next_message_batch(&pool, &agent.id, None)
        .await
        .unwrap();

    assert_eq!(batch.len(), 2, "both tied standards batch together");
    assert_eq!(
        batch[0].id, head.id,
        "head stays first despite the created_at tie and id-ordered rest query"
    );
}

#[tokio::test]
async fn batch_marks_all_processed_atomically() {
    let pool = test_pool().await;
    let agent = create_test_agent(&pool, "alpha", None).await;

    let first = insert_msg(&pool, &agent.id, "a", MessageType::Standard, None, 100).await;
    let second = insert_msg(&pool, &agent.id, "b", MessageType::Standard, None, 200).await;

    let batch = db::get_next_message_batch(&pool, &agent.id, None)
        .await
        .unwrap();
    let ids: Vec<String> = batch.iter().map(|m| m.id.clone()).collect();
    db::mark_messages_processed(&pool, &ids).await.unwrap();

    for id in [&first, &second] {
        let m = db::get_message(&pool, id).await.unwrap().unwrap();
        assert!(
            m.processed,
            "every batched message must be marked processed"
        );
    }
    let next = db::get_next_message_batch(&pool, &agent.id, None)
        .await
        .unwrap();
    assert!(next.is_empty(), "inbox drained after batch processed");
}

#[tokio::test]
async fn callback_response_is_not_merged_into_standard_batch() {
    let pool = test_pool().await;
    let agent = create_test_agent(&pool, "alpha", None).await;

    // callback_response outranks standard and is non-batchable — delivered ALONE.
    insert_msg(&pool, &agent.id, "std", MessageType::Standard, None, 100).await;
    let cb = insert_msg(
        &pool,
        &agent.id,
        "cb",
        MessageType::CallbackResponse,
        None,
        200,
    )
    .await;

    let batch = db::get_next_message_batch(&pool, &agent.id, None)
        .await
        .unwrap();

    assert_eq!(batch.len(), 1, "callback_response must not batch");
    assert_eq!(batch[0].id, cb);
    assert_eq!(batch[0].msg_type, MessageType::CallbackResponse);
}

#[tokio::test]
async fn single_pending_message_behaves_as_before() {
    let pool = test_pool().await;
    let agent = create_test_agent(&pool, "alpha", None).await;

    let only = insert_msg(&pool, &agent.id, "solo", MessageType::Standard, None, 100).await;

    let batch = db::get_next_message_batch(&pool, &agent.id, None)
        .await
        .unwrap();
    assert_eq!(batch.len(), 1);
    assert_eq!(batch[0].id, only);

    // Identical head to the legacy single-fetch path.
    let single = db::get_next_message(&pool, &agent.id, None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(single.id, batch[0].id);
}

#[tokio::test]
async fn legacy_priority_msg_type_row_reads_as_urgent_standard() {
    // A downgraded writer may still insert msg_type='priority' after 018's
    // backfill ran; the read path folds it to Standard + Priority urgency so
    // the row keeps its queue-jump semantics instead of warning to Standard.
    let pool = test_pool().await;
    let agent = create_test_agent(&pool, "alpha", None).await;
    sqlx::query(
        "INSERT INTO messages (id, to_agent, msg_type, payload, processed, created_at, sender_kind)
         VALUES ('legacy', ?, 'priority', 'old row', 0, 100, 'user')",
    )
    .bind(&agent.id)
    .execute(&pool)
    .await
    .unwrap();

    let m = db::get_message(&pool, "legacy").await.unwrap().unwrap();
    assert_eq!(m.msg_type, MessageType::Standard);
    assert_eq!(m.urgency, Urgency::Priority);
}

#[tokio::test]
async fn urgency_outranks_class_and_class_rank_breaks_ties_within_urgency() {
    // Two-key dequeue: urgency first, msg_type rank second, FIFO third — an
    // urgent ask beats an urgent standard, which beats a normal callback_response.
    let pool = test_pool().await;
    let agent = create_test_agent(&pool, "alpha", None).await;

    let normal_cb = insert_msg(
        &pool,
        &agent.id,
        "cb",
        MessageType::CallbackResponse,
        None,
        100,
    )
    .await;
    let urgent_std = insert_urgent(&pool, &agent.id, "urgent-std", None, 200).await;
    let urgent_ask = insert_msg_from(
        &pool,
        &MessageSender::User("u1".into()),
        &agent.id,
        "urgent-ask",
        MessageType::CallbackRequest,
        Urgency::Priority,
        None,
        300,
    )
    .await;

    let mut order = Vec::new();
    while let Some(m) = db::get_next_message(&pool, &agent.id, None).await.unwrap() {
        order.push(m.id.clone());
        db::mark_message_processed(&pool, &m.id).await.unwrap();
    }
    assert_eq!(
        order,
        vec![urgent_ask, urgent_std, normal_cb],
        "urgency is the primary sort key; class rank breaks ties within it"
    );
}

#[tokio::test]
async fn urgent_messages_batch_together() {
    let pool = test_pool().await;
    let agent = create_test_agent(&pool, "alpha", None).await;

    let p1 = insert_urgent(&pool, &agent.id, "p1", None, 100).await;
    let p2 = insert_urgent(&pool, &agent.id, "p2", None, 200).await;
    // Urgent outranks normal but is a different batch class — no absorption.
    insert_msg(&pool, &agent.id, "std", MessageType::Standard, None, 50).await;

    let batch = db::get_next_message_batch(&pool, &agent.id, None)
        .await
        .unwrap();
    let ids: Vec<String> = batch.iter().map(|m| m.id.clone()).collect();
    assert_eq!(ids, vec![p1, p2], "urgent batches with urgent only, FIFO");
}

#[tokio::test]
async fn urgent_batch_bypasses_workstream_filter() {
    // Urgency is source-agnostic — batch pulls siblings regardless of workstream tag.
    let pool = test_pool().await;
    let agent = create_test_agent(&pool, "alpha", None).await;
    db::set_agent_workstream(&pool, &agent.id, Some("ws1"))
        .await
        .unwrap();

    let p1 = insert_urgent(&pool, &agent.id, "p1", None, 100).await;
    // Different workstream — still batches; urgency bypasses the filter.
    let p2 = insert_urgent(&pool, &agent.id, "p2", Some("ws2"), 200).await;

    let batch = db::get_next_message_batch(&pool, &agent.id, Some("ws1"))
        .await
        .unwrap();
    let ids: Vec<String> = batch.iter().map(|m| m.id.clone()).collect();
    assert_eq!(
        ids,
        vec![p1, p2],
        "urgent siblings batch regardless of workstream"
    );
}

#[tokio::test]
async fn agent_urgent_batches_same_sender_only() {
    // Urgent agent standard batches per-source: sender A's run folds, B's stays.
    let pool = test_pool().await;
    let agent = create_test_agent(&pool, "alpha", None).await;
    let a = create_test_agent(&pool, "beta", None).await;
    let b = create_test_agent(&pool, "gamma", None).await;

    let a1 = insert_msg_from(
        &pool,
        &MessageSender::Agent(a.id.clone()),
        &agent.id,
        "a1",
        MessageType::Standard,
        Urgency::Priority,
        None,
        100,
    )
    .await;
    let b1 = insert_msg_from(
        &pool,
        &MessageSender::Agent(b.id.clone()),
        &agent.id,
        "b1",
        MessageType::Standard,
        Urgency::Priority,
        None,
        150,
    )
    .await;
    let a2 = insert_msg_from(
        &pool,
        &MessageSender::Agent(a.id.clone()),
        &agent.id,
        "a2",
        MessageType::Standard,
        Urgency::Priority,
        None,
        200,
    )
    .await;

    let batch = db::get_next_message_batch(&pool, &agent.id, None)
        .await
        .unwrap();
    let ids: Vec<String> = batch.iter().map(|m| m.id.clone()).collect();
    assert_eq!(
        ids,
        vec![a1, a2],
        "urgent agent batch folds the same sender only; B's message waits"
    );
    let _ = b1;
}

#[tokio::test]
async fn agent_urgent_does_not_fold_into_user_urgent_batch() {
    // User-urgent head pulls user urgents only — agent urgent traffic stays out.
    let pool = test_pool().await;
    let agent = create_test_agent(&pool, "alpha", None).await;
    let other = create_test_agent(&pool, "beta", None).await;

    let u1 = insert_urgent(&pool, &agent.id, "u1", None, 100).await;
    insert_msg_from(
        &pool,
        &MessageSender::Agent(other.id.clone()),
        &agent.id,
        "from-agent",
        MessageType::Standard,
        Urgency::Priority,
        None,
        150,
    )
    .await;
    let u2 = insert_urgent(&pool, &agent.id, "u2", None, 200).await;

    let batch = db::get_next_message_batch(&pool, &agent.id, None)
        .await
        .unwrap();
    let ids: Vec<String> = batch.iter().map(|m| m.id.clone()).collect();
    assert_eq!(
        ids,
        vec![u1, u2],
        "user urgent batch excludes agent-origin urgent messages"
    );
}

#[tokio::test]
async fn normal_agent_standard_still_turns_solo() {
    // Same-source batching is urgent-only for agents; normal agent runs stay one-per-turn.
    let pool = test_pool().await;
    let agent = create_test_agent(&pool, "alpha", None).await;
    let other = create_test_agent(&pool, "beta", None).await;

    let first = insert_msg_from(
        &pool,
        &MessageSender::Agent(other.id.clone()),
        &agent.id,
        "one",
        MessageType::Standard,
        Urgency::Normal,
        None,
        100,
    )
    .await;
    insert_msg_from(
        &pool,
        &MessageSender::Agent(other.id.clone()),
        &agent.id,
        "two",
        MessageType::Standard,
        Urgency::Normal,
        None,
        200,
    )
    .await;

    let batch = db::get_next_message_batch(&pool, &agent.id, None)
        .await
        .unwrap();
    assert_eq!(batch.len(), 1, "normal agent standard delivers solo");
    assert_eq!(batch[0].id, first);
}

#[tokio::test]
async fn standard_batch_respects_workstream_filter() {
    let pool = test_pool().await;
    let agent = create_test_agent(&pool, "alpha", None).await;
    db::set_agent_workstream(&pool, &agent.id, Some("ws1"))
        .await
        .unwrap();

    let in_ws = insert_msg(
        &pool,
        &agent.id,
        "in",
        MessageType::Standard,
        Some("ws1"),
        100,
    )
    .await;
    let also_in_ws = insert_msg(
        &pool,
        &agent.id,
        "in2",
        MessageType::Standard,
        Some("ws1"),
        200,
    )
    .await;
    // Different workstream — must be excluded from the batch.
    insert_msg(
        &pool,
        &agent.id,
        "other",
        MessageType::Standard,
        Some("ws2"),
        150,
    )
    .await;

    let batch = db::get_next_message_batch(&pool, &agent.id, Some("ws1"))
        .await
        .unwrap();
    let ids: Vec<String> = batch.iter().map(|m| m.id.clone()).collect();
    assert_eq!(
        ids,
        vec![in_ws, also_in_ws],
        "only same-workstream standards batch"
    );
}

#[tokio::test]
async fn agent_origin_standard_is_not_folded_into_user_batch() {
    // Batching is user-origin collapse, not same-class merge — agent traffic also rides
    // MessageType::Standard, so it's filtered even when interleaved with user standards.
    let pool = test_pool().await;
    let agent = create_test_agent(&pool, "alpha", None).await;
    let other = create_test_agent(&pool, "beta", None).await;

    let u1 = insert_msg(&pool, &agent.id, "u1", MessageType::Standard, None, 100).await;
    // An agent-origin standard interleaved in time — must NOT join the batch.
    insert_msg_from(
        &pool,
        &MessageSender::Agent(other.id.clone()),
        &agent.id,
        "from-agent",
        MessageType::Standard,
        Urgency::Normal,
        None,
        150,
    )
    .await;
    let u2 = insert_msg(&pool, &agent.id, "u2", MessageType::Standard, None, 200).await;

    let batch = db::get_next_message_batch(&pool, &agent.id, None)
        .await
        .unwrap();
    let ids: Vec<String> = batch.iter().map(|m| m.id.clone()).collect();
    assert_eq!(
        ids,
        vec![u1, u2],
        "only user-origin standards batch; the agent-origin standard is excluded"
    );
}

#[tokio::test]
async fn agent_origin_standard_head_is_delivered_solo() {
    // Agent-origin head skips batching — delivers alone even with user standards pending.
    let pool = test_pool().await;
    let agent = create_test_agent(&pool, "alpha", None).await;
    let other = create_test_agent(&pool, "beta", None).await;

    // Agent-origin standard is the oldest, so it is the head.
    let from_agent = insert_msg_from(
        &pool,
        &MessageSender::Agent(other.id.clone()),
        &agent.id,
        "from-agent",
        MessageType::Standard,
        Urgency::Normal,
        None,
        100,
    )
    .await;
    insert_msg(&pool, &agent.id, "u1", MessageType::Standard, None, 200).await;

    let batch = db::get_next_message_batch(&pool, &agent.id, None)
        .await
        .unwrap();
    assert_eq!(batch.len(), 1, "agent-origin head delivers solo");
    assert_eq!(batch[0].id, from_agent);
}

#[tokio::test]
async fn batch_marks_roll_back_atomically_on_failure() {
    // mark_messages_processed is one batched UPDATE; an abort mid-statement leaves
    // ALL siblings re-deliverable. Abort on the 2nd id — 1st must stay processed=0.
    let pool = test_pool().await;
    let agent = create_test_agent(&pool, "alpha", None).await;

    let first = insert_msg(&pool, &agent.id, "a", MessageType::Standard, None, 100).await;
    let second = insert_msg(&pool, &agent.id, "b", MessageType::Standard, None, 200).await;

    // RAISE(ABORT) on the 2nd row simulates mid-loop failure — must roll back the tx.
    sqlx::query(&format!(
        "CREATE TRIGGER fail_second BEFORE UPDATE ON messages
         WHEN NEW.id = '{second}'
         BEGIN SELECT RAISE(ABORT, 'boom'); END"
    ))
    .execute(&pool)
    .await
    .unwrap();

    let err = db::mark_messages_processed(&pool, &[first.clone(), second.clone()])
        .await
        .expect_err("mid-batch UPDATE must surface the abort");
    let _ = err;

    sqlx::query("DROP TRIGGER fail_second")
        .execute(&pool)
        .await
        .unwrap();

    for id in [&first, &second] {
        let m = db::get_message(&pool, id).await.unwrap().unwrap();
        assert!(
            !m.processed,
            "rollback must leave every sibling unprocessed (id {id})"
        );
    }
    let next = db::get_next_message_batch(&pool, &agent.id, None)
        .await
        .unwrap();
    assert_eq!(next.len(), 2, "both messages re-deliverable after rollback");
}

#[tokio::test]
async fn mark_messages_processed_ignores_unknown_id_mixed_in() {
    let pool = test_pool().await;
    let agent = create_test_agent(&pool, "alpha", None).await;

    let first = insert_msg(&pool, &agent.id, "a", MessageType::Standard, None, 100).await;
    let second = insert_msg(&pool, &agent.id, "b", MessageType::Standard, None, 200).await;

    db::mark_messages_processed(
        &pool,
        &[first.clone(), "does-not-exist".to_string(), second.clone()],
    )
    .await
    .expect("unknown id must not error the call");

    for id in [&first, &second] {
        let m = db::get_message(&pool, id).await.unwrap().unwrap();
        assert!(m.processed, "known siblings still marked (id {id})");
    }
}

#[tokio::test]
async fn empty_inbox_yields_empty_batch() {
    let pool = test_pool().await;
    let agent = create_test_agent(&pool, "alpha", None).await;
    let batch = db::get_next_message_batch(&pool, &agent.id, None)
        .await
        .unwrap();
    assert!(batch.is_empty());
}

/// Concatenates text parts of a history ChatMessage for read-back assertions.
fn msg_text(msg: &genai::chat::ChatMessage) -> String {
    use genai::chat::ContentPart;
    msg.content
        .parts()
        .iter()
        .filter_map(|p| match p {
            ContentPart::Text(t) => Some(t.clone()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("")
}

#[tokio::test]
async fn batched_user_rows_land_fifo_one_per_message_in_history() {
    // Pins the append loop's contract: each batched message gets its own history row,
    // read back FIFO (unit tests only cover index selection, not that rows land FIFO).
    let pool = test_pool().await;
    let agent = create_test_agent(&pool, "alpha", None).await;

    let m0 = insert_msg(&pool, &agent.id, "first", MessageType::Standard, None, 100).await;
    let m1 = insert_msg(&pool, &agent.id, "second", MessageType::Standard, None, 200).await;
    let m2 = insert_msg(&pool, &agent.id, "third", MessageType::Standard, None, 300).await;

    let batch = db::get_next_message_batch(&pool, &agent.id, None)
        .await
        .unwrap();
    assert_eq!(batch.len(), 3, "all three standards batch together");

    // Mirrors the executor append loop: one history row per message, keyed by id, FIFO.
    for m in &batch {
        db::append_history_message(
            &pool,
            &agent.id,
            &genai::chat::ChatMessage::user(m.payload.clone()),
            Some(&m.id),
            Some("user:u1:User One"),
        )
        .await
        .unwrap();
    }

    let history = db::get_history_messages(&pool, &agent.id).await.unwrap();
    let texts: Vec<String> = history.iter().map(msg_text).collect();
    assert_eq!(
        texts,
        vec!["first", "second", "third"],
        "one history row per batched message, in FIFO order"
    );
    // Each message contributed exactly one row (no double-append).
    for id in [&m0, &m1, &m2] {
        assert!(
            db::has_history_for_message(&pool, &agent.id, id)
                .await
                .unwrap(),
            "every batched message has a history row (id {id})"
        );
    }
}

#[tokio::test]
async fn redispatch_skips_persisted_head_no_duplicate_history_row() {
    // A partial prior attempt already persisted the head's row; re-dispatch must skip it
    // (idempotency filter): head keeps one row, sibling still appends.
    let pool = test_pool().await;
    let agent = create_test_agent(&pool, "alpha", None).await;

    let m0 = insert_msg(&pool, &agent.id, "first", MessageType::Standard, None, 100).await;
    let m1 = insert_msg(&pool, &agent.id, "second", MessageType::Standard, None, 200).await;

    // Prior partial attempt: head row already in history.
    db::append_history_message(
        &pool,
        &agent.id,
        &genai::chat::ChatMessage::user("first"),
        Some(&m0),
        Some("user:u1:User One"),
    )
    .await
    .unwrap();

    let batch = db::get_next_message_batch(&pool, &agent.id, None)
        .await
        .unwrap();
    // Append-loop with the idempotency skip applied.
    for m in &batch {
        if db::has_history_for_message(&pool, &agent.id, &m.id)
            .await
            .unwrap()
        {
            continue;
        }
        db::append_history_message(
            &pool,
            &agent.id,
            &genai::chat::ChatMessage::user(m.payload.clone()),
            Some(&m.id),
            Some("user:u1:User One"),
        )
        .await
        .unwrap();
    }

    let history = db::get_history_messages(&pool, &agent.id).await.unwrap();
    let texts: Vec<String> = history.iter().map(msg_text).collect();
    assert_eq!(
        texts,
        vec!["first", "second"],
        "head appears once (not double-appended), sibling follows FIFO"
    );
    let _ = m1;
}
