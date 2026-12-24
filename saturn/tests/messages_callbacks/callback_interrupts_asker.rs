//! Callback deliveries get priority treatment: an ask_user answer and any
//! callback_failed notice to an agent asker signal its interrupt channel
//! (PriorityMessage), while the message keeps its callback_* type.

use crate::common::{
    create_test_agent, create_test_callback, test_app_with_config_and_state, test_pool, Api,
};
use crate::support::{assert_priority_signal, inbox, watch_interrupt};
use axum::http::StatusCode;
use saturn::config::Config;
use saturn::db::{self, MessageSender, MessageType};
use saturn::events::EventBus;
use saturn::interrupt::InterruptCause;
use serde_json::json;
use std::sync::mpsc;
use tokio::sync::watch;

/// The fixture has one connection: observes the watch during the INSERT of
/// a message, before its commit.
async fn signal_at_insert(
    pool: &sqlx::SqlitePool,
    rx: &watch::Receiver<Option<InterruptCause>>,
) -> mpsc::Receiver<Option<InterruptCause>> {
    let (send, observed) = mpsc::channel();
    let signal = rx.clone();
    pool.acquire()
        .await
        .unwrap()
        .lock_handle()
        .await
        .unwrap()
        .set_update_hook(move |row| {
            if row.table == "messages" && row.operation == sqlx::sqlite::SqliteOperation::Insert {
                let _ = send.send(*signal.borrow());
            }
        });
    observed
}

#[track_caller]
fn assert_signaled_before_insert(
    rx: &mut watch::Receiver<Option<InterruptCause>>,
    observed: mpsc::Receiver<Option<InterruptCause>>,
    why: &str,
) {
    assert_eq!(
        observed.try_recv(),
        Ok(Some(InterruptCause::PriorityMessage)),
        "{why}: missing interrupt at INSERT"
    );
    assert_priority_signal(rx, why);
}

async fn app(user: &str) -> (Api, saturn::api::AppState) {
    let (app, state) = test_app_with_config_and_state(Config::default()).await;
    (Api::login(&app, user).await, state)
}

#[tokio::test]
async fn priority_posts_and_callback_answers_interrupt_before_insertion() {
    let (api, state) = app("answerer").await;
    let agent = create_test_agent(&state.pool, "Asker", None).await;
    let plain = create_test_callback(&state.pool, &agent.id, None, 3600).await;
    // Purpose-specific answers use a different publication path from plain asks.
    let asker = MessageSender::Agent(agent.id.clone());
    let grant = db::NewCallback {
        question: Some("Allow?"),
        purpose: Some("private_host_grant"),
        ..db::NewCallback::new(&asker, None, 3600)
    };
    let grant = db::create_callback(&state.pool, grant).await.unwrap();
    for (route, body, expected_type) in [
        ("priority", json!({"payload": "urgent"}), "standard"),
        (
            "inbox",
            json!({"payload": "Option A", "callback_id": plain.id}),
            "callback_response",
        ),
        (
            "inbox",
            json!({"payload": "Deny", "callback_id": grant.id}),
            "callback_response",
        ),
    ] {
        let why = body["payload"].as_str().unwrap().to_string();
        let mut rx = watch_interrupt(&state.interrupt_map, &agent.id);
        let observed = signal_at_insert(&state.pool, &rx).await;

        let uri = format!("/api/v1/agents/{}/{route}", agent.id);
        let msg = api.post(&uri, body).await.is(StatusCode::CREATED);

        assert_eq!(msg["msg_type"], expected_type, "{why}");
        assert_signaled_before_insert(&mut rx, observed, &why);
    }
}

#[tokio::test]
async fn rejected_answer_does_not_signal_interrupt() {
    let (api, state) = app("answerer").await;
    let agent = create_test_agent(&state.pool, "Asker", None).await;
    let callback = create_test_callback(&state.pool, &agent.id, None, 3600).await;
    db::fulfill_callback(&state.pool, &callback.id)
        .await
        .unwrap();
    let rx = watch_interrupt(&state.interrupt_map, &agent.id);

    let uri = format!("/api/v1/agents/{}/inbox", agent.id);
    let body = json!({ "payload": "late", "callback_id": callback.id });
    api.post(&uri, body).await.is(StatusCode::CONFLICT);

    assert!(
        !rx.has_changed().unwrap(),
        "a rejected answer must not interrupt the asker"
    );
}

#[tokio::test]
async fn responder_termination_signals_asker_interrupt() {
    let pool = test_pool().await;
    let asker = create_test_agent(&pool, "asker", None).await;
    let responder = create_test_agent(&pool, "responder", None).await;
    create_test_callback(&pool, &asker.id, Some(&responder.id), 30).await;
    let interrupts = saturn::InterruptMap::default();
    let mut rx = watch_interrupt(&interrupts, &asker.id);
    let observed = signal_at_insert(&pool, &rx).await;

    saturn::lifecycle::terminate(
        &pool,
        &EventBus::channel(64).0,
        &Default::default(),
        &interrupts,
        &responder.id,
        "forced",
    )
    .await
    .unwrap();

    assert_signaled_before_insert(&mut rx, observed, "responder terminated");
    let failure_landed = inbox(&pool, &asker.id)
        .await
        .iter()
        .any(|m| m.msg_type == MessageType::CallbackFailed);
    assert!(
        failure_landed,
        "the failure notice lands in the asker's inbox"
    );
}

#[tokio::test]
async fn deleting_queued_callback_request_signals_asker_interrupt() {
    let (api, state) = app("operator").await;
    let asker = create_test_agent(&state.pool, "asker", None).await;
    let responder = create_test_agent(&state.pool, "responder", None).await;
    let cb = create_test_callback(&state.pool, &asker.id, Some(&responder.id), 30).await;
    let sender = MessageSender::Agent(asker.id.clone());
    let request = db::NewMessage {
        msg_type: MessageType::CallbackRequest,
        callback_id: Some(&cb.id),
        ..db::NewMessage::new(&sender, &responder.id, "please answer")
    };
    let msg = db::create_message(&state.pool, request).await.unwrap();
    let mut rx = watch_interrupt(&state.interrupt_map, &asker.id);
    let observed = signal_at_insert(&state.pool, &rx).await;

    let uri = format!("/api/v1/agents/{}/inbox/{}", responder.id, msg.id);
    api.delete(&uri).await.ok();

    assert_signaled_before_insert(&mut rx, observed, "callback request deleted");
}
