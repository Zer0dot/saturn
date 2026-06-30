//! Tests for the `list_outbound_pending_callbacks` and
//! `list_inbound_pending_obligations` DB ops (which together back the
//! `list_pending_callbacks` tool) and for the repo-aware system prompt.

use saturn::db::{self, AgentStatus, MessageSender, MessageType};

use crate::common::{create_test_callback, test_pool};

#[tokio::test]
async fn list_outbound_returns_entry_with_target_status() {
    let pool = test_pool().await;
    let a = db::create_agent(&pool, "asker", None, None, None, None, None, None, false)
        .await
        .unwrap();
    let b = db::create_agent(
        &pool,
        "answerer",
        Some("worker"),
        None,
        None,
        None,
        None,
        None,
        false,
    )
    .await
    .unwrap();

    create_test_callback(&pool, &a.id, Some(&b.id), 60).await;

    let rows = db::list_outbound_pending_callbacks(&pool, &a.id)
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert_eq!(row.to_agent_id.as_deref(), Some(b.id.as_str()));
    assert_eq!(row.to_agent_title.as_deref(), Some("answerer"));
    assert_eq!(row.to_agent_status.as_deref(), Some("idle"));
    assert_eq!(row.expected_wait_secs, 60);
    assert!(row.last_pinged_at.is_none());
    assert!(row.question.is_none());
}

#[tokio::test]
async fn list_outbound_empty_when_no_pending() {
    let pool = test_pool().await;
    let a = db::create_agent(&pool, "alone", None, None, None, None, None, None, false)
        .await
        .unwrap();
    let rows = db::list_outbound_pending_callbacks(&pool, &a.id)
        .await
        .unwrap();
    assert!(rows.is_empty());
}

#[tokio::test]
async fn list_outbound_handles_user_facing_callback() {
    let pool = test_pool().await;
    let a = db::create_agent(&pool, "asker", None, None, None, None, None, None, false)
        .await
        .unwrap();
    db::create_callback(
        &pool,
        &saturn::db::MessageSender::Agent(a.id.clone()),
        None, // user-facing (ask_user)
        120,
        None,
        Some("What color?"),
        Some(&["red".to_string(), "blue".to_string()]),
        None,
        None,
        None,
    )
    .await
    .unwrap();

    let rows = db::list_outbound_pending_callbacks(&pool, &a.id)
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert!(row.to_agent_id.is_none());
    assert!(row.to_agent_title.is_none());
    assert!(row.to_agent_status.is_none());
    assert_eq!(row.question.as_deref(), Some("What color?"));
}

#[tokio::test]
async fn list_outbound_surfaces_batched_sub_questions() {
    // A batched ask_user stores its questions in `sub_questions` with the scalar
    // `question` NULL. The asker's outbound view must carry the sub_questions so
    // it sees its own batch instead of `question: null`.
    let pool = test_pool().await;
    let a = db::create_agent(&pool, "asker", None, None, None, None, None, None, false)
        .await
        .unwrap();
    let subs = vec![
        saturn::db::SubQuestion {
            question: "What color?".to_string(),
            options: vec!["red".to_string(), "blue".to_string()],
        },
        saturn::db::SubQuestion {
            question: "What size?".to_string(),
            options: vec![],
        },
    ];
    db::create_callback(
        &pool,
        &saturn::db::MessageSender::Agent(a.id.clone()),
        None, // user-facing (ask_user)
        120,
        None,
        None, // batch leaves scalar question NULL
        None,
        Some(&subs),
        None,
        None,
    )
    .await
    .unwrap();

    let rows = db::list_outbound_pending_callbacks(&pool, &a.id)
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert!(row.question.is_none(), "batched ask has no scalar question");
    let got = row
        .sub_questions
        .as_ref()
        .expect("batched ask must surface sub_questions to the asker");
    assert_eq!(got, &subs);
}

#[tokio::test]
async fn list_outbound_excludes_fulfilled() {
    let pool = test_pool().await;
    let a = db::create_agent(&pool, "asker", None, None, None, None, None, None, false)
        .await
        .unwrap();
    let b = db::create_agent(&pool, "answerer", None, None, None, None, None, None, false)
        .await
        .unwrap();
    let cb = create_test_callback(&pool, &a.id, Some(&b.id), 60).await;

    db::fulfill_callback(&pool, &cb.id).await.unwrap();

    let rows = db::list_outbound_pending_callbacks(&pool, &a.id)
        .await
        .unwrap();
    assert!(rows.is_empty());
}

#[tokio::test]
async fn list_outbound_includes_fulfilled_with_unprocessed_response() {
    // Regression: when sibling responders reply near-simultaneously, callbacks
    // are fulfilled before the asker processes their inboxes (one msg/turn).
    // The asker must still see those callbacks — flagged response_queued — so
    // they don't respawn agents whose answers are already on the way.
    let pool = test_pool().await;
    let asker = db::create_agent(&pool, "asker", None, None, None, None, None, None, false)
        .await
        .unwrap();
    let answerer = db::create_agent(&pool, "answerer", None, None, None, None, None, None, false)
        .await
        .unwrap();

    let cb = create_test_callback(&pool, &asker.id, Some(&answerer.id), 60).await;

    db::fulfill_callback(&pool, &cb.id).await.unwrap();
    db::create_message(
        &pool,
        &MessageSender::Agent(answerer.id.clone()),
        &asker.id,
        MessageType::CallbackResponse,
        None,
        "answer payload",
        Some(&cb.id),
        None,
    )
    .await
    .unwrap();

    let rows = db::list_outbound_pending_callbacks(&pool, &asker.id)
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert!(
        rows[0].response_queued,
        "fulfilled callback with unprocessed response message must surface"
    );
    assert_eq!(rows[0].id, cb.id);
}

#[tokio::test]
async fn list_outbound_drops_fulfilled_after_response_processed() {
    let pool = test_pool().await;
    let asker = db::create_agent(&pool, "asker", None, None, None, None, None, None, false)
        .await
        .unwrap();
    let answerer = db::create_agent(&pool, "answerer", None, None, None, None, None, None, false)
        .await
        .unwrap();

    let cb = create_test_callback(&pool, &asker.id, Some(&answerer.id), 60).await;

    db::fulfill_callback(&pool, &cb.id).await.unwrap();
    let msg = db::create_message(
        &pool,
        &MessageSender::Agent(answerer.id.clone()),
        &asker.id,
        MessageType::CallbackResponse,
        None,
        "answer payload",
        Some(&cb.id),
        None,
    )
    .await
    .unwrap();
    db::mark_message_processed(&pool, &msg.id).await.unwrap();

    let rows = db::list_outbound_pending_callbacks(&pool, &asker.id)
        .await
        .unwrap();
    assert!(
        rows.is_empty(),
        "once response is processed the callback drops off the list"
    );
}

#[tokio::test]
async fn list_outbound_marks_pending_as_waiting() {
    let pool = test_pool().await;
    let asker = db::create_agent(&pool, "asker", None, None, None, None, None, None, false)
        .await
        .unwrap();
    let answerer = db::create_agent(&pool, "answerer", None, None, None, None, None, None, false)
        .await
        .unwrap();

    create_test_callback(&pool, &asker.id, Some(&answerer.id), 60).await;

    let rows = db::list_outbound_pending_callbacks(&pool, &asker.id)
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert!(!rows[0].response_queued);
}

#[tokio::test]
async fn list_inbound_returns_obligations_with_requester_title() {
    let pool = test_pool().await;
    let asker = db::create_agent(&pool, "asker", None, None, None, None, None, None, false)
        .await
        .unwrap();
    let answerer = db::create_agent(&pool, "answerer", None, None, None, None, None, None, false)
        .await
        .unwrap();

    create_test_callback(&pool, &asker.id, Some(&answerer.id), 60).await;

    let rows = db::list_inbound_pending_obligations(&pool, &answerer.id)
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert_eq!(row.from_agent_id.as_deref(), Some(asker.id.as_str()));
    assert_eq!(row.from_agent_title.as_deref(), Some("asker"));
    assert_eq!(row.expected_wait_secs, 60);
    assert!(row.last_pinged_at.is_none());
    assert!(row.question.is_none());
}

#[tokio::test]
async fn list_inbound_excludes_fulfilled() {
    let pool = test_pool().await;
    let asker = db::create_agent(&pool, "asker", None, None, None, None, None, None, false)
        .await
        .unwrap();
    let answerer = db::create_agent(&pool, "answerer", None, None, None, None, None, None, false)
        .await
        .unwrap();
    let cb = create_test_callback(&pool, &asker.id, Some(&answerer.id), 60).await;
    db::fulfill_callback(&pool, &cb.id).await.unwrap();

    let rows = db::list_inbound_pending_obligations(&pool, &answerer.id)
        .await
        .unwrap();
    assert!(rows.is_empty());
}

#[tokio::test]
async fn list_inbound_empty_when_no_obligations() {
    let pool = test_pool().await;
    let a = db::create_agent(&pool, "alone", None, None, None, None, None, None, false)
        .await
        .unwrap();
    let rows = db::list_inbound_pending_obligations(&pool, &a.id)
        .await
        .unwrap();
    assert!(rows.is_empty());
}

#[tokio::test]
async fn list_outbound_reflects_terminated_target() {
    let pool = test_pool().await;
    let a = db::create_agent(&pool, "asker", None, None, None, None, None, None, false)
        .await
        .unwrap();
    let b = db::create_agent(&pool, "doomed", None, None, None, None, None, None, false)
        .await
        .unwrap();

    create_test_callback(&pool, &a.id, Some(&b.id), 60).await;
    db::transition_agent_status(&pool, &b.id, AgentStatus::Idle, AgentStatus::Terminated)
        .await
        .unwrap();

    let rows = db::list_outbound_pending_callbacks(&pool, &a.id)
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].to_agent_status.as_deref(), Some("terminated"));
}
