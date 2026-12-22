//! Regression: `send_message`'s callback-fulfill claims the callback (CAS)
//! before persisting the response payload. If that write faults after a
//! winning claim, the row must revert to `pending` (via `reopen_callback`) so
//! the answer is retryable, not lost behind the CAS reject — mirrors the REST
//! `handle_callback_response` guard.

use crate::common::{create_test_agent, exec, scalar, test_pool, ToolResultExt, ToolRig};
use saturn::db::{self, MessageSender};
use serde_json::json;

#[tokio::test]
async fn agent_fulfill_reopens_callback_when_payload_write_faults() {
    let pool = test_pool().await;
    let rig = ToolRig::new(&pool);
    let asker = create_test_agent(&pool, "asker", None).await;
    let responder = create_test_agent(&pool, "responder", None).await;
    let options = ["a".to_string(), "b".to_string()];
    let asker = MessageSender::Agent(asker.id);
    let cb = db::NewCallback {
        question: Some("pick one"),
        options: Some(&options),
        ..db::NewCallback::new(&asker, Some(&responder.id), 60)
    };
    let cb = db::create_callback(&pool, cb).await.unwrap();
    // Reads the raw status, independent of the payload-write machinery.
    let status = || async {
        let sql = "SELECT status FROM callbacks WHERE id = ?";
        scalar::<String>(&pool, sql, &[&cb.id]).await
    };
    // Aborts response_payload UPDATEs; status-only UPDATEs pass through.
    exec(
        &pool,
        "CREATE TRIGGER block_payload_write BEFORE UPDATE OF response_payload ON callbacks \
         BEGIN SELECT RAISE(ABORT, 'blocked'); END",
        &[],
    )
    .await;
    let answer = json!({ "callback_id": cb.id, "payload": "a" });

    rig.run(&responder.id, "send_message", answer.clone())
        .await
        .err();
    assert_eq!(
        status().await,
        "pending",
        "the claim must be reverted to pending so the lost response is retryable"
    );

    exec(&pool, "DROP TRIGGER block_payload_write", &[]).await;
    rig.run(&responder.id, "send_message", answer).await.ok();
    assert_eq!(status().await, "fulfilled");
}
