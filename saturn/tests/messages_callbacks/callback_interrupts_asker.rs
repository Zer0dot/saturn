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

// The fixture has one connection. Observe the watch during INSERT, before commit.
async fn signal_at_insert(
    pool: &sqlx::SqlitePool,
    rx: &watch::Receiver<Option<InterruptCause>>,
) -> std::sync::mpsc::Receiver<Option<InterruptCause>> {
    let (send, observed) = std::sync::mpsc::channel();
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

fn assert_priority_signal(
    rx: &mut watch::Receiver<Option<InterruptCause>>,
    observed: std::sync::mpsc::Receiver<Option<InterruptCause>>,
    ctx: &str,
) {
    assert_eq!(
        observed.try_recv(),
        Ok(Some(InterruptCause::PriorityMessage)),
        "{ctx}: missing interrupt at INSERT"
    );
    assert!(rx.has_changed().unwrap(), "{ctx}: channel must be signaled");
    assert_eq!(
        *rx.borrow_and_update(),
        Some(InterruptCause::PriorityMessage),
        "{ctx}: cause must be PriorityMessage"
    );
}

#[tokio::test]
async fn priority_posts_and_callback_answers_interrupt_before_insertion() {
    let (app, state) = crate::common::test_app_with_config_and_state(Config::default()).await;
    let cookie = crate::common::make_test_cookie(&app, "answerer")
        .await
        .unwrap();
    let agent = crate::common::create_test_agent(&state.pool, "Asker", None).await;
    let plain = crate::common::create_test_callback(&state.pool, &agent.id, None, 3600).await;
    // Purpose-specific answers use a different publication path from plain asks.
    let grant = db::create_callback(
        &state.pool,
        db::NewCallback {
            question: Some("Allow?"),
            purpose: Some("private_host_grant"),
            ..db::NewCallback::new(&MessageSender::Agent(agent.id.clone()), None, 3600)
        },
    )
    .await
    .unwrap();
    for (route, body, expected_type) in [
        (
            "priority",
            serde_json::json!({"payload": "urgent"}),
            "standard",
        ),
        (
            "inbox",
            serde_json::json!({"payload": "Option A", "callback_id": plain.id}),
            "callback_response",
        ),
        (
            "inbox",
            serde_json::json!({"payload": "Deny", "callback_id": grant.id}),
            "callback_response",
        ),
    ] {
        let mut rx = install_channel(&state, &agent.id);
        let observed = signal_at_insert(&state.pool, &rx).await;
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .header("Cookie", &cookie)
                    .method(Method::POST)
                    .uri(format!("/api/v1/agents/{}/{route}", agent.id))
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::CREATED);
        let msg = crate::common::body_json(resp).await;
        assert_eq!(msg["msg_type"], expected_type);
        assert_priority_signal(&mut rx, observed, body["payload"].as_str().unwrap());
    }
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

    let observed = signal_at_insert(&pool, &rx).await;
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

    assert_priority_signal(&mut rx, observed, "responder terminated");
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
        db::NewMessage {
            msg_type: MessageType::CallbackRequest,
            callback_id: Some(&cb.id),
            ..db::NewMessage::new(
                &MessageSender::Agent(asker.id.clone()),
                &responder.id,
                "please answer",
            )
        },
    )
    .await
    .unwrap();
    let mut rx = install_channel(&state, &asker.id);
    let observed = signal_at_insert(&state.pool, &rx).await;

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
    assert_priority_signal(&mut rx, observed, "callback request deleted");
}
