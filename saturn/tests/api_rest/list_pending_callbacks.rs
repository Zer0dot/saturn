//! The `list_outbound_pending_callbacks` and `list_inbound_pending_obligations`
//! DB ops that back the `list_pending_callbacks` tool.

use crate::common::{create_test_agent, create_test_callback, test_pool};
use saturn::db::{self, AgentStatus, MessageSender, MessageType, SubQuestion};

#[tokio::test]
async fn both_views_empty_without_callbacks() {
    let pool = test_pool().await;
    let a = create_test_agent(&pool, "alone", None).await;
    let outbound = db::list_outbound_pending_callbacks(&pool, &a.id).await;
    assert!(outbound.unwrap().is_empty());
    let inbound = db::list_inbound_pending_obligations(&pool, &a.id).await;
    assert!(inbound.unwrap().is_empty());
}

/// A pending agent callback is waiting on the asker's side, an obligation on
/// the answerer's, and tracks the target's status.
#[tokio::test]
async fn a_pending_callback_shows_on_both_sides() {
    let pool = test_pool().await;
    let a = create_test_agent(&pool, "asker", None).await;
    let b = create_test_agent(&pool, "answerer", Some("worker")).await;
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
    assert!(!row.response_queued);

    let rows = db::list_inbound_pending_obligations(&pool, &b.id)
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert_eq!(row.from_agent_id.as_deref(), Some(a.id.as_str()));
    assert_eq!(row.from_agent_title.as_deref(), Some("asker"));
    assert_eq!(row.expected_wait_secs, 60);
    assert!(row.last_pinged_at.is_none());
    assert!(row.question.is_none());

    db::transition_agent_status(&pool, &b.id, AgentStatus::Idle, AgentStatus::Terminated)
        .await
        .unwrap();
    let rows = db::list_outbound_pending_callbacks(&pool, &a.id)
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].to_agent_status.as_deref(), Some("terminated"));
}

#[tokio::test]
async fn list_outbound_handles_user_facing_callback() {
    let pool = test_pool().await;
    let a = create_test_agent(&pool, "asker", None).await;
    let options = ["red".to_string(), "blue".to_string()];
    let asker = MessageSender::Agent(a.id.clone());
    let ask_user = db::NewCallback {
        question: Some("What color?"),
        options: Some(&options),
        ..db::NewCallback::new(&asker, None, 120)
    };
    db::create_callback(&pool, ask_user).await.unwrap();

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

/// A batched ask_user leaves the scalar `question` NULL; the outbound view
/// must surface its `sub_questions` instead.
#[tokio::test]
async fn list_outbound_surfaces_batched_sub_questions() {
    let pool = test_pool().await;
    let a = create_test_agent(&pool, "asker", None).await;
    let subs = vec![
        SubQuestion {
            question: "What color?".to_string(),
            options: vec!["red".to_string(), "blue".to_string()],
        },
        SubQuestion {
            question: "What size?".to_string(),
            options: vec![],
        },
    ];
    let asker = MessageSender::Agent(a.id.clone());
    let batch = db::NewCallback {
        question: None,
        sub_questions: Some(&subs),
        ..db::NewCallback::new(&asker, None, 120)
    };
    db::create_callback(&pool, batch).await.unwrap();

    let rows = db::list_outbound_pending_callbacks(&pool, &a.id)
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert!(rows[0].question.is_none(), "no scalar question");
    let got = rows[0].sub_questions.as_ref().expect("sub_questions");
    assert_eq!(got, &subs);
}

/// A fulfilled callback leaves both views, but comes back on the asker's
/// (`response_queued`) while the reply waits unprocessed in its inbox, so a
/// near-simultaneous reply does not make the asker respawn.
#[tokio::test]
async fn outbound_follows_the_callback_lifecycle() {
    let pool = test_pool().await;
    let asker = create_test_agent(&pool, "asker", None).await;
    let answerer = create_test_agent(&pool, "answerer", None).await;
    let cb = create_test_callback(&pool, &asker.id, Some(&answerer.id), 60).await;
    let outbound = || db::list_outbound_pending_callbacks(&pool, &asker.id);

    db::fulfill_callback(&pool, &cb.id).await.unwrap();
    assert!(outbound().await.unwrap().is_empty());
    let inbound = db::list_inbound_pending_obligations(&pool, &answerer.id).await;
    assert!(inbound.unwrap().is_empty());

    let from = MessageSender::Agent(answerer.id.clone());
    let response = db::NewMessage {
        msg_type: MessageType::CallbackResponse,
        callback_id: Some(&cb.id),
        ..db::NewMessage::new(&from, &asker.id, "answer payload")
    };
    let msg = db::create_message(&pool, response).await.unwrap();
    let rows = outbound().await.unwrap();
    assert_eq!(rows.len(), 1);
    assert!(rows[0].response_queued, "unprocessed response surfaces");
    assert_eq!(rows[0].id, cb.id);

    db::mark_message_processed(&pool, &msg.id).await.unwrap();
    let rows = outbound().await.unwrap();
    assert!(
        rows.is_empty(),
        "a processed response drops it off the list"
    );
}
