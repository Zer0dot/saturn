//! The executor's history append+emit path (`history_append_and_emit`) is the
//! highest-volume `agent.history_updated` source. It funnels through
//! `db::append_history_message` + `events::history_entry_json`; this asserts
//! end-to-end that the emitted SSE entry carries the actual persisted rowid as
//! `seq`, so it matches a later REST fetch (clients dedup on `seq`).

use genai::chat::ChatMessage;
use saturn::{db, events};

#[tokio::test]
async fn executor_emit_carries_persisted_seq_for_a_normal_turn() {
    let (_app, pool, _events_tx) = crate::common::test_app_with_events().await;
    let agent = crate::common::create_test_agent(&pool, "alpha", None).await;

    // Mirror the executor: persist the turn's assistant message (from_label
    // "self"), then serialize the SSE entry from the returned row identity.
    let msg = ChatMessage::assistant("done");
    let row = db::append_history_message(&pool, &agent.id, &msg, None, Some("self"))
        .await
        .expect("append history row");
    let entry = events::history_entry_json(&msg, "self", &row).expect("object entry");

    // The emitted seq must equal the row's real SQLite rowid, not a guess.
    let persisted_rowid: i64 =
        sqlx::query_scalar("SELECT rowid FROM agent_history WHERE agent_id = ? AND from_label = ?")
            .bind(&agent.id)
            .bind("self")
            .fetch_one(&pool)
            .await
            .unwrap();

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
