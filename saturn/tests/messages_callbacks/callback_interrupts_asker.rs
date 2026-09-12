//! Callback deliveries get priority treatment: an ask_user answer and any
//! callback_failed notice to an agent asker signal its interrupt channel
//! (PriorityMessage), while the message keeps its callback_* type.

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use saturn::config::{Config, WorkspaceConfig};
use saturn::db::{self, MessageSender, MessageType};
use saturn::events::SystemEvent;
use saturn::interrupt::InterruptCause;
use saturn::lifecycle;
use tokio::sync::{broadcast, watch};
use tower::ServiceExt;

fn install_channel(
    state: &saturn::api::AppState,
    agent_id: &str,
) -> watch::Receiver<Option<InterruptCause>> {
    let (tx, rx) = watch::channel::<Option<InterruptCause>>(None);
    state
        .interrupt_map
        .lock()
        .unwrap()
        .insert(agent_id.to_string(), tx.into());
    rx
}

fn assert_priority_signal(rx: &mut watch::Receiver<Option<InterruptCause>>, ctx: &str) {
    assert!(rx.has_changed().unwrap(), "{ctx}: channel must be signaled");
    assert_eq!(
        *rx.borrow_and_update(),
        Some(InterruptCause::PriorityMessage),
        "{ctx}: cause must be PriorityMessage"
    );
}

#[tokio::test]
async fn ask_user_answer_signals_asker_interrupt_and_keeps_type() {
    let (app, state) = crate::common::test_app_with_config_and_state(Config::default()).await;
    let cookie = crate::common::make_test_cookie(&app, "answerer")
        .await
        .unwrap();
    let agent = crate::common::create_test_agent(&state.pool, "Asker", None).await;
    let callback = crate::common::create_test_callback(&state.pool, &agent.id, None, 3600).await;
    let mut rx = install_channel(&state, &agent.id);

    let body = serde_json::json!({ "payload": "Option A", "callback_id": callback.id });
    let resp = app
        .oneshot(
            Request::builder()
                .header("Cookie", &cookie)
                .method(Method::POST)
                .uri(format!("/api/v1/agents/{}/inbox", agent.id))
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::CREATED);
    let msg = crate::common::body_json(resp).await;
    // Priority treatment must not change the wire type — pairing survives.
    assert_eq!(msg["msg_type"], "callback_response");
    assert_priority_signal(&mut rx, "ask_user answer");
}

#[tokio::test]
async fn rejected_answer_does_not_signal_interrupt() {
    let (app, state) = crate::common::test_app_with_config_and_state(Config::default()).await;
    let cookie = crate::common::make_test_cookie(&app, "answerer")
        .await
        .unwrap();
    let agent = crate::common::create_test_agent(&state.pool, "Asker", None).await;
    let callback = crate::common::create_test_callback(&state.pool, &agent.id, None, 3600).await;
    db::fulfill_callback(&state.pool, &callback.id)
        .await
        .unwrap();
    let rx = install_channel(&state, &agent.id);

    let body = serde_json::json!({ "payload": "late", "callback_id": callback.id });
    let resp = app
        .oneshot(
            Request::builder()
                .header("Cookie", &cookie)
                .method(Method::POST)
                .uri(format!("/api/v1/agents/{}/inbox", agent.id))
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::CONFLICT);
    assert!(
        !rx.has_changed().unwrap(),
        "a rejected answer must not interrupt the asker"
    );
}

#[tokio::test]
async fn responder_termination_signals_asker_interrupt() {
    let pool = crate::common::test_pool().await;
    let asker = crate::common::create_test_agent(&pool, "asker", None).await;
    let responder = crate::common::create_test_agent(&pool, "responder", None).await;
    let _cb = crate::common::create_test_callback(&pool, &asker.id, Some(&responder.id), 30).await;

    let (events_tx, _events_rx) = broadcast::channel::<SystemEvent>(64);
    let imap = crate::common::empty_interrupt_map();
    let (tx, mut rx) = watch::channel::<Option<InterruptCause>>(None);
    imap.lock().unwrap().insert(asker.id.clone(), tx.into());

    lifecycle::terminate(
        &pool,
        &events_tx,
        &WorkspaceConfig::default(),
        &imap,
        &responder.id,
        "forced",
    )
    .await
    .unwrap();

    assert_priority_signal(&mut rx, "responder terminated");
    // The failure notice itself still lands in the asker's inbox.
    let inbox = db::get_agent_inbox(&pool, &asker.id, true).await.unwrap();
    assert!(inbox
        .iter()
        .any(|m| m.msg_type == MessageType::CallbackFailed));
}

#[tokio::test]
async fn deleting_queued_callback_request_signals_asker_interrupt() {
    let (app, state) = crate::common::test_app_with_config_and_state(Config::default()).await;
    let cookie = crate::common::make_test_cookie(&app, "operator")
        .await
        .unwrap();
    let asker = crate::common::create_test_agent(&state.pool, "asker", None).await;
    let responder = crate::common::create_test_agent(&state.pool, "responder", None).await;
    let cb =
        crate::common::create_test_callback(&state.pool, &asker.id, Some(&responder.id), 30).await;
    let msg = db::create_message(
        &state.pool,
        &MessageSender::Agent(asker.id.clone()),
        &responder.id,
        MessageType::CallbackRequest,
        saturn::db::Urgency::Normal,
        None,
        "please answer",
        Some(&cb.id),
        None,
    )
    .await
    .unwrap();
    let mut rx = install_channel(&state, &asker.id);

    let resp = app
        .oneshot(
            Request::builder()
                .header("Cookie", &cookie)
                .method(Method::DELETE)
                .uri(format!("/api/v1/agents/{}/inbox/{}", responder.id, msg.id))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::OK);
    assert_priority_signal(&mut rx, "callback request deleted");
}
