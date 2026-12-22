//! A response to a terminated asker must never land in its inbox. The
//! terminate sweep fails the pending ask (respond then errors on the CAS);
//! the residual race — asker terminated after the fulfill CAS — is closed by
//! the liveness-conditional CallbackResponse insert.

use crate::common::{
    callback_row, create_test_agent, create_test_callback, terminate, test_pool, ToolResultExt,
    ToolRig,
};
use crate::support::inbox;
use saturn::db::{self, Agent, Callback, CallbackStatus, MessageType};
use serde_json::json;
use sqlx::SqlitePool;

/// Asker with a pending ask to a responder.
async fn ask() -> (SqlitePool, ToolRig, Agent, Agent, Callback) {
    let pool = test_pool().await;
    let rig = ToolRig::new(&pool);
    let asker = create_test_agent(&pool, "asker", None).await;
    let responder = create_test_agent(&pool, "responder", None).await;
    let cb = create_test_callback(&pool, &asker.id, Some(&responder.id), 60).await;
    (pool, rig, asker, responder, cb)
}

async fn assert_no_response_delivered(pool: &SqlitePool, asker: &Agent) {
    let delivered = inbox(pool, &asker.id).await;
    assert!(
        !delivered
            .iter()
            .any(|m| m.msg_type == MessageType::CallbackResponse),
        "no CallbackResponse may reach the terminated asker's inbox"
    );
}

#[tokio::test]
async fn respond_after_asker_terminated_errors_and_delivers_nothing() {
    let (pool, rig, asker, responder, cb) = ask().await;
    terminate(&pool, &rig.events, &asker.id, "forced").await;

    let args = json!({ "callback_id": cb.id, "payload": "answer" });
    rig.run(&responder.id, "send_message", args).await.err();

    assert_no_response_delivered(&pool, &asker).await;
}

/// The asker flips to terminated without the fail sweep (as when respond's
/// fulfill CAS wins), so the conditional insert is the only guard left.
#[tokio::test]
async fn callback_response_skips_recipient_terminated_after_cas() {
    let (pool, rig, asker, responder, cb) = ask().await;
    db::force_terminate_agent(&pool, &asker.id).await.unwrap();

    let args = json!({ "callback_id": cb.id, "payload": "answer" });
    let error = rig.run(&responder.id, "send_message", args).await.err();

    assert!(
        error.contains("not delivered"),
        "error must say the response was recorded but not delivered: {error}"
    );
    assert_eq!(
        callback_row(&pool, &cb.id).await.status,
        CallbackStatus::Fulfilled,
        "the response payload stays recorded on the fulfilled callback"
    );
    assert_no_response_delivered(&pool, &asker).await;
}
