//! Batching of pending user-origin messages into one turn.
//!
//! `get_next_message_batch` pulls the next eligible message PLUS the other
//! pending messages of the same user-origin dispatch class (Standard / Priority)
//! so rapid messages collapse into a single turn instead of one-per-turn.
//! Callback / system classes are never folded into a standard batch.

use saturn::db::{self, MessageSender, MessageType};
use sqlx::SqlitePool;

use crate::common::{create_test_agent, test_pool};

/// Force a deterministic `created_at` on a message so FIFO ordering in the batch
/// is testable (the helper-minted timestamp is whole-second and ties on rapid
/// inserts). Returns the message id.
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
        workstream,
        created_at,
    )
    .await
}

/// Like `insert_msg` but with an explicit sender, so tests can mix user-origin
/// and agent-origin traffic of the same `msg_type`.
async fn insert_msg_from(
    pool: &SqlitePool,
    sender: &MessageSender,
    to: &str,
    payload: &str,
    msg_type: MessageType,
    workstream: Option<&str>,
    created_at: i64,
) -> String {
    let m = db::create_message(pool, sender, to, msg_type, workstream, payload, None, None)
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
    // The explicit re-prepend (not the rest query's ordering) is what pins the
    // head to batch[0]. Insert head + sibling at the SAME created_at: the rest
    // query orders `created_at ASC, id ASC`, so a sibling with a lower id could
    // otherwise sort ahead. Whatever get_next_message selects as head must still
    // lead the batch.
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
    // Nothing left to dispatch.
    let next = db::get_next_message_batch(&pool, &agent.id, None)
        .await
        .unwrap();
    assert!(next.is_empty(), "inbox drained after batch processed");
}

#[tokio::test]
async fn callback_response_is_not_merged_into_standard_batch() {
    let pool = test_pool().await;
    let agent = create_test_agent(&pool, "alpha", None).await;

    // A pending standard plus a pending callback_response. The callback_response
    // outranks the standard in priority ordering, so it is the head — and being
    // a non-batchable class it must be delivered ALONE.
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
async fn priority_messages_batch_together() {
    let pool = test_pool().await;
    let agent = create_test_agent(&pool, "alpha", None).await;

    let p1 = insert_msg(&pool, &agent.id, "p1", MessageType::Priority, None, 100).await;
    let p2 = insert_msg(&pool, &agent.id, "p2", MessageType::Priority, None, 200).await;
    // A standard is present but priority outranks it and standards are a
    // different class — the priority batch must not absorb the standard.
    insert_msg(&pool, &agent.id, "std", MessageType::Standard, None, 50).await;

    let batch = db::get_next_message_batch(&pool, &agent.id, None)
        .await
        .unwrap();
    let ids: Vec<String> = batch.iter().map(|m| m.id.clone()).collect();
    assert_eq!(
        ids,
        vec![p1, p2],
        "priority batches with priority only, FIFO"
    );
}

#[tokio::test]
async fn priority_batch_bypasses_workstream_filter() {
    // Priority is source-agnostic and always delivered, so the batch must pull
    // priority siblings regardless of their workstream tag — even when the agent
    // is focused on a workstream that none of them match.
    let pool = test_pool().await;
    let agent = create_test_agent(&pool, "alpha", None).await;
    db::set_agent_workstream(&pool, &agent.id, Some("ws1"))
        .await
        .unwrap();

    let p1 = insert_msg(&pool, &agent.id, "p1", MessageType::Priority, None, 100).await;
    // Different workstream tag — still batches because priority bypasses the filter.
    let p2 = insert_msg(
        &pool,
        &agent.id,
        "p2",
        MessageType::Priority,
        Some("ws2"),
        200,
    )
    .await;

    let batch = db::get_next_message_batch(&pool, &agent.id, Some("ws1"))
        .await
        .unwrap();
    let ids: Vec<String> = batch.iter().map(|m| m.id.clone()).collect();
    assert_eq!(
        ids,
        vec![p1, p2],
        "priority siblings batch regardless of workstream"
    );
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
    // Batching is user-origin conversational collapse, NOT a generic same-class
    // merge. Agent-to-agent traffic also rides MessageType::Standard, so the
    // batch must filter it out — a user's two standards batch together while a
    // concurrent agent->agent standard stays out of that turn.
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
    // When the priority-ordered head is itself agent-origin, batching does not
    // apply at all — it must be delivered alone even if user-origin standards
    // are also pending (those wait for their own turn).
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
    // mark_messages_processed wraps the whole batch in one transaction so a
    // crash mid-batch leaves ALL siblings re-deliverable. Inject a mid-loop
    // SQL abort via a temporary trigger keyed to the second id; the first id
    // must NOT be left flipped to processed=1.
    let pool = test_pool().await;
    let agent = create_test_agent(&pool, "alpha", None).await;

    let first = insert_msg(&pool, &agent.id, "a", MessageType::Standard, None, 100).await;
    let second = insert_msg(&pool, &agent.id, "b", MessageType::Standard, None, 200).await;

    // RAISE(ABORT) when the second message's row is updated — simulates a
    // failure partway through the loop, which must roll back the whole tx.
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
        .err()
        .expect("mid-batch UPDATE must surface the abort");
    let _ = err;

    sqlx::query("DROP TRIGGER fail_second")
        .execute(&pool)
        .await
        .unwrap();

    // The whole transaction rolled back: BOTH messages remain unprocessed and
    // re-deliverable, not just the one that failed.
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
async fn empty_inbox_yields_empty_batch() {
    let pool = test_pool().await;
    let agent = create_test_agent(&pool, "alpha", None).await;
    let batch = db::get_next_message_batch(&pool, &agent.id, None)
        .await
        .unwrap();
    assert!(batch.is_empty());
}

/// Concatenate the text parts of a history ChatMessage for read-back assertions.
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
    // End-to-end lock on the prompt-assembly append loop's observable contract:
    // each batched message gets its OWN history row, written in FIFO order, and
    // `get_history_messages` reads them back in that same order. The unit tests
    // only cover index selection; this asserts the actual rows land FIFO.
    let pool = test_pool().await;
    let agent = create_test_agent(&pool, "alpha", None).await;

    let m0 = insert_msg(&pool, &agent.id, "first", MessageType::Standard, None, 100).await;
    let m1 = insert_msg(&pool, &agent.id, "second", MessageType::Standard, None, 200).await;
    let m2 = insert_msg(&pool, &agent.id, "third", MessageType::Standard, None, 300).await;

    let batch = db::get_next_message_batch(&pool, &agent.id, None)
        .await
        .unwrap();
    assert_eq!(batch.len(), 3, "all three standards batch together");

    // Mirror the executor append loop: one history row per batched message,
    // keyed on its message_id, in FIFO (batch) order.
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
    // A partial prior attempt already persisted the head's history row. On
    // re-dispatch the append loop must skip it (idempotency filter) so the head
    // keeps exactly one row while the un-persisted sibling still appends — net
    // history is the head once, then the sibling, FIFO.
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
