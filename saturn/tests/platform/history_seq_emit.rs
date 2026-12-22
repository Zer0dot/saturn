//! `db::append_history_message` + `events::history_entry_json` (the executor's
//! `agent.history_updated` path): the SSE entry carries the persisted rowid as
//! `seq` and the same identity fields as a REST fetch (clients dedup on `seq`).

use genai::chat::ChatMessage;
use saturn::{db, events};

use crate::common::{create_test_agent, scalar, test_pool};

#[tokio::test]
async fn executor_emit_carries_persisted_seq_for_a_normal_turn() {
    let pool = test_pool().await;
    let agent = create_test_agent(&pool, "alpha", None).await;
    let msg = ChatMessage::assistant("done");
    let row = db::append_history_message(&pool, &agent.id, &msg, None, Some("self"))
        .await
        .expect("append history row");
    let entry = events::history_entry_json(&msg, "self", &row).expect("object entry");
    let sql = "SELECT rowid FROM agent_history WHERE agent_id = ? AND from_label = 'self'";
    let persisted_rowid: i64 = scalar(&pool, sql, &[&agent.id]).await;

    assert_eq!(
        row.seq, persisted_rowid,
        "returned seq is the persisted rowid"
    );
    assert_eq!(
        entry.get("seq").and_then(|s| s.as_i64()),
        Some(persisted_rowid),
        "SSE seq must be the persisted rowid"
    );
    assert_eq!(entry.get("from").and_then(|f| f.as_str()), Some("self"));
}

#[tokio::test]
async fn history_rest_and_sse_keep_equal_text_message_identities_distinct() {
    let pool = test_pool().await;
    let agent = create_test_agent(&pool, "identity", None).await;
    let msg = ChatMessage::user("identical payload");
    for id in ["first-message", "second-message"] {
        let row = db::append_history_message(&pool, &agent.id, &msg, Some(id), Some("user:u"))
            .await
            .unwrap();
        let entry = events::history_entry_json(&msg, "user:u", &row).unwrap();
        assert_eq!(entry["message_id"], id);
    }
    let legacy = db::append_history_message(&pool, &agent.id, &msg, None, Some("user:u"))
        .await
        .unwrap();
    assert!(events::history_entry_json(&msg, "user:u", &legacy)
        .unwrap()
        .get("message_id")
        .is_none());
    let rows = db::get_history_entries(&pool, &agent.id, 10, 0, db::HistoryOrder::Asc)
        .await
        .unwrap();
    assert_eq!(rows[0]["message_id"], "first-message");
    assert_eq!(rows[1]["message_id"], "second-message");
    assert!(rows[2].get("message_id").is_none());
    assert_ne!(rows[0]["seq"], rows[1]["seq"]);
}

#[tokio::test]
async fn source_message_type_matches_rest_and_sse_for_standard_and_callback_rows() {
    let pool = test_pool().await;
    let agent = create_test_agent(&pool, "source-type", None).await;
    for kind in [db::MessageType::Standard, db::MessageType::CallbackResponse] {
        let message = db::create_message(
            &pool,
            db::NewMessage {
                msg_type: kind.clone(),
                ..db::NewMessage::new(
                    &db::MessageSender::User("u".into()),
                    &agent.id,
                    "same human text",
                )
            },
        )
        .await
        .unwrap();
        let chat = ChatMessage::user("same human text");
        let row =
            db::append_history_message(&pool, &agent.id, &chat, Some(&message.id), Some("user:u"))
                .await
                .unwrap();
        let sse = events::history_entry_json(&chat, "user:u", &row).unwrap();
        let rest = db::get_history_entries(&pool, &agent.id, 1, 0, db::HistoryOrder::Desc)
            .await
            .unwrap();
        assert_eq!(sse["msg_type"], kind.as_str());
        for field in ["message_id", "msg_type", "seq", "from", "created_at"] {
            assert_eq!(sse[field], rest[0][field], "{field}");
        }
    }
}
