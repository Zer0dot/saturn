use crate::common::{
    body_json, create_test_agent, json_req, make_test_cookie, test_app_on_user_store,
    test_app_with_config_and_state, test_config,
};
use axum::{http::Method, http::StatusCode, Router};
use saturn::api::{self, AppState};
use saturn::db::{self, Callback, CallbackStatus, MessageSender, MessageType, Urgency};
use saturn::events::SystemEvent;
use saturn::interrupt::InterruptCause;
use serde_json::{json, Value};
use tokio::sync::{broadcast, watch};
use tower::ServiceExt;

struct Fixture {
    app: Router,
    state: AppState,
    cookie: String,
    agent: String,
    events: broadcast::Receiver<SystemEvent>,
    interrupt: watch::Receiver<Option<InterruptCause>>,
}

impl Fixture {
    async fn new() -> Self {
        let (app, state) = test_app_with_config_and_state(test_config()).await;
        let cookie = make_test_cookie(&app, "sender").await.unwrap();
        let agent = create_test_agent(&state.pool, "Recipient", None).await.id;
        let (tx, interrupt) = watch::channel(None);
        state
            .interrupt_map
            .lock()
            .unwrap()
            .insert(agent.clone(), tx.into());
        let events = state.events.subscribe();
        Self {
            app,
            state,
            cookie,
            agent,
            events,
            interrupt,
        }
    }

    async fn ask(&self, target_user: Option<&str>, purpose: Option<&str>) -> Callback {
        db::create_callback(
            &self.state.pool,
            db::NewCallback {
                target_user,
                question: Some("Which color?"),
                purpose,
                ..db::NewCallback::new(&MessageSender::Agent(self.agent.clone()), None, 300)
            },
        )
        .await
        .unwrap()
    }

    async fn reserve(&self, callback: Option<&str>) -> String {
        let body = callback.map_or_else(|| json!({}), |id| json!({"callback_id": id}));
        let (status, body) = post(
            &self.app,
            &self.cookie,
            &self.agent,
            "priority/reservations",
            body,
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let id = body["message_id"].as_str().unwrap();
        assert_eq!(
            uuid::Uuid::parse_str(id).unwrap().get_version(),
            Some(uuid::Version::Random)
        );
        id.to_string()
    }

    async fn send(&self, message_id: &str, callback: Option<&str>) -> (StatusCode, Value) {
        post(
            &self.app,
            &self.cookie,
            &self.agent,
            "priority",
            send_body(message_id, callback),
        )
        .await
    }

    async fn inbox(&self) -> Vec<db::Message> {
        db::get_agent_inbox(&self.state.pool, &self.agent, true)
            .await
            .unwrap()
    }

    fn assert_quiet(&mut self) {
        assert_eq!(*self.interrupt.borrow(), None);
        assert!(matches!(
            self.events.try_recv(),
            Err(broadcast::error::TryRecvError::Empty)
        ));
    }
}

async fn post(
    app: &Router,
    cookie: &str,
    agent: &str,
    path: &str,
    body: Value,
) -> (StatusCode, Value) {
    let url = format!("/api/v1/agents/{agent}/{path}");
    let result = app
        .clone()
        .oneshot(json_req(Method::POST, &url, cookie, &body))
        .await
        .unwrap();
    (result.status(), body_json(result).await)
}

fn send_body(message_id: &str, callback: Option<&str>) -> Value {
    let mut body = json!({"reservation_id": message_id, "payload": "blue"});
    if let Some(callback) = callback {
        body["callback_id"] = json!(callback);
    }
    body
}

fn assert_invalid(result: (StatusCode, Value)) {
    assert_eq!(result.0, StatusCode::BAD_REQUEST, "{}", result.1);
    assert_eq!(result.1["code"], "reservation_invalid");
}

#[tokio::test]
async fn priority_reservation_publishes_exact_id_once_under_concurrent_reuse() {
    for is_answer in [false, true] {
        let mut f = Fixture::new().await;
        let user = db::get_user_by_name(&f.state.pool, "sender")
            .await
            .unwrap()
            .unwrap();
        let callback = if is_answer {
            Some(f.ask(Some(&user.id), None).await)
        } else {
            None
        };
        let callback_id = callback.as_ref().map(|cb| cb.id.as_str());
        let message_id = f.reserve(callback_id).await;
        f.assert_quiet();
        assert!(f.inbox().await.is_empty());
        let (left, right) = tokio::join!(
            f.send(&message_id, callback_id),
            f.send(&message_id, callback_id)
        );
        let (accepted, rejected) = if left.0 == StatusCode::CREATED {
            (left, right)
        } else {
            (right, left)
        };
        assert_invalid(rejected);
        assert_eq!(accepted.0, StatusCode::CREATED, "{}", accepted.1);
        assert_eq!(accepted.1["id"], message_id);

        let inbox = f.inbox().await;
        assert_eq!(inbox.len(), 1);
        let row = &inbox[0];
        assert_eq!(row.id, message_id);
        assert_eq!(row.sender, MessageSender::User(user.id));
        assert_eq!(*f.interrupt.borrow(), Some(InterruptCause::PriorityMessage));
        if let Some(callback_id) = callback_id {
            assert_eq!(row.msg_type, MessageType::CallbackResponse);
            assert_eq!(row.urgency, Urgency::Normal);
            assert_eq!(row.callback_id.as_deref(), Some(callback_id));
            assert_eq!(row.payload, "Question:\n\nWhich color?\n\nAnswer: blue");
            let callback = db::get_callback(&f.state.pool, callback_id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(callback.status, CallbackStatus::Fulfilled);
            assert_eq!(callback.response_payload.as_deref(), Some("blue"));
            assert!(
                matches!(f.events.try_recv().unwrap(), SystemEvent::CallbackFulfilled { id, response, .. } if id == callback_id && response == "blue")
            );
        } else {
            assert_eq!(row.msg_type, MessageType::Standard);
            assert_eq!(row.urgency, Urgency::Priority);
            assert_eq!(row.payload, "blue");
        }
        assert!(
            matches!(f.events.try_recv().unwrap(), SystemEvent::MessageSent { id, .. } if id == message_id)
        );
        assert!(matches!(
            f.events.try_recv(),
            Err(broadcast::error::TryRecvError::Empty)
        ));
    }
}

#[tokio::test]
async fn priority_reservation_rejects_foreign_user_agent_callback_and_inbox_path() {
    let mut f = Fixture::new().await;
    let other_user = make_test_cookie(&f.app, "other").await.unwrap();
    let other_agent = create_test_agent(&f.state.pool, "Other Agent", None)
        .await
        .id;
    let callback = f.ask(None, None).await;
    let other_callback = f.ask(None, None).await;
    let id = f.reserve(Some(&callback.id)).await;
    let valid = send_body(&id, Some(&callback.id));
    assert_eq!(
        post(&f.app, "", &f.agent, "priority/reservations", json!({}))
            .await
            .0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        post(&f.app, "", &f.agent, "priority", valid.clone())
            .await
            .0,
        StatusCode::UNAUTHORIZED
    );
    assert_invalid(post(&f.app, &other_user, &f.agent, "priority", valid.clone()).await);
    assert_invalid(post(&f.app, &f.cookie, &other_agent, "priority", valid.clone()).await);
    assert_invalid(post(&f.app, &f.cookie, &f.agent, "inbox", valid).await);
    assert_invalid(f.send(&id, Some(&other_callback.id)).await);
    assert_invalid(f.send(&id, None).await);
    assert_invalid(f.send("unissued", Some(&callback.id)).await);
    assert!(f.inbox().await.is_empty());
    f.assert_quiet();
    assert_eq!(f.send(&id, Some(&callback.id)).await.0, StatusCode::CREATED);
}

#[tokio::test]
async fn priority_reservation_does_not_survive_router_restart_or_agent_termination() {
    let mut f = Fixture::new().await;
    let ask = f.ask(None, None).await;
    let answer_id = f.reserve(Some(&ask.id)).await;
    let standard_id = f.reserve(None).await;
    let restarted = api::router(f.state.clone());
    assert_invalid(
        post(
            &restarted,
            &f.cookie,
            &f.agent,
            "priority",
            send_body(&standard_id, None),
        )
        .await,
    );
    assert!(db::force_terminate_agent(&f.state.pool, &f.agent)
        .await
        .unwrap());
    assert_invalid(f.send(&standard_id, None).await);
    assert_invalid(f.send(&answer_id, Some(&ask.id)).await);
    assert_invalid(
        post(
            &f.app,
            &f.cookie,
            &f.agent,
            "priority/reservations",
            json!({}),
        )
        .await,
    );
    assert_eq!(
        db::get_callback(&f.state.pool, &ask.id)
            .await
            .unwrap()
            .unwrap()
            .status,
        CallbackStatus::Pending
    );
    assert!(f.inbox().await.is_empty());
    f.assert_quiet();
}

#[tokio::test]
async fn priority_reservation_rechecks_callback_eligibility_and_excludes_protected_purposes() {
    let mut f = Fixture::new().await;
    let other = make_test_cookie(&f.app, "other").await.unwrap();
    let targeted = f
        .ask(
            Some(
                &db::get_user_by_name(&f.state.pool, "other")
                    .await
                    .unwrap()
                    .unwrap()
                    .id,
            ),
            None,
        )
        .await;
    let targeted_body = json!({"callback_id": targeted.id});
    assert_invalid(
        post(
            &f.app,
            &f.cookie,
            &f.agent,
            "priority/reservations",
            targeted_body.clone(),
        )
        .await,
    );
    assert_eq!(
        post(
            &f.app,
            &other,
            &f.agent,
            "priority/reservations",
            targeted_body
        )
        .await
        .0,
        StatusCode::CREATED
    );
    let standard_id = f.reserve(None).await;
    for purpose in [
        "integration_credential",
        "github_repo_grant",
        "private_host_grant",
        "future_purpose",
        "",
    ] {
        let ask = f.ask(None, Some(purpose)).await;
        assert_invalid(
            post(
                &f.app,
                &f.cookie,
                &f.agent,
                "priority/reservations",
                json!({"callback_id": ask.id}),
            )
            .await,
        );
        assert_invalid(f.send(&standard_id, Some(&ask.id)).await);
        assert_invalid(
            post(
                &f.app,
                &f.cookie,
                &f.agent,
                &format!("callbacks/{}/decline-credential", ask.id),
                json!({"reservation_id": standard_id}),
            )
            .await,
        );
        assert_eq!(
            db::get_callback(&f.state.pool, &ask.id)
                .await
                .unwrap()
                .unwrap()
                .status,
            CallbackStatus::Pending
        );
    }
    let stale = f.ask(None, None).await;
    let stale_id = f.reserve(Some(&stale.id)).await;
    assert!(db::fulfill_callback(&f.state.pool, &stale.id)
        .await
        .unwrap());
    assert_invalid(f.send(&stale_id, Some(&stale.id)).await);
    assert!(f.inbox().await.is_empty());
    f.assert_quiet();
}

#[tokio::test]
async fn priority_reservation_rejects_echo_shaped_collision_without_signal_or_callback_mutation() {
    for is_answer in [false, true] {
        let mut f = Fixture::new().await;
        let callback = if is_answer {
            Some(f.ask(None, None).await)
        } else {
            None
        };
        let callback_id = callback.as_ref().map(|cb| cb.id.as_str());
        let message_id = f.reserve(callback_id).await;
        let user = db::get_user_by_name(&f.state.pool, "sender")
            .await
            .unwrap()
            .unwrap();
        let sender = MessageSender::User(user.id);
        let (msg_type, urgency, payload) = if is_answer {
            (
                MessageType::CallbackResponse,
                Urgency::Normal,
                "Question:\n\nWhich color?\n\nAnswer: blue",
            )
        } else {
            (MessageType::Standard, Urgency::Priority, "blue")
        };
        let existing = db::create_message(
            &f.state.pool,
            db::NewMessage {
                msg_type: msg_type.clone(),
                urgency,
                callback_id,
                ..db::NewMessage::new(&sender, &f.agent, payload)
            },
        )
        .await
        .unwrap();
        sqlx::query("UPDATE messages SET id = ?, processed = 1 WHERE id = ?")
            .bind(&message_id)
            .bind(existing.id)
            .execute(&f.state.pool)
            .await
            .unwrap();
        let reminder = if let Some(id) = callback_id {
            Some(
                db::create_message(
                    &f.state.pool,
                    db::NewMessage {
                        msg_type: MessageType::System,
                        callback_id: Some(id),
                        ..db::NewMessage::new(&MessageSender::System, &f.agent, "reminder")
                    },
                )
                .await
                .unwrap(),
            )
        } else {
            None
        };
        let (status, body) = f.send(&message_id, callback_id).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["code"], "reservation_collision");
        assert_invalid(f.send(&message_id, callback_id).await);
        f.assert_quiet();
        let saved = db::get_message(&f.state.pool, &message_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(saved.to_agent, f.agent);
        assert_eq!(saved.sender, sender);
        assert_eq!(saved.msg_type, msg_type);
        assert_eq!(saved.urgency, urgency);
        assert_eq!(saved.callback_id.as_deref(), callback_id);
        assert_eq!(saved.payload, payload);
        assert!(saved.processed);
        let inbox = f.inbox().await;
        assert_eq!(inbox.len(), 1 + usize::from(is_answer));
        if let (Some(callback_id), Some(reminder)) = (callback_id, reminder) {
            assert!(inbox
                .iter()
                .any(|row| row.id == reminder.id && !row.processed));
            let callback = db::get_callback(&f.state.pool, callback_id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(callback.status, CallbackStatus::Pending);
            assert_eq!(callback.resolved_at, None);
            assert_eq!(callback.response_payload, None);
        }
    }
}

#[tokio::test]
async fn priority_reservation_signals_before_insert_but_does_not_publish_on_insert_failure() {
    for is_answer in [false, true] {
        let mut f = Fixture::new().await;
        let callback = if is_answer {
            Some(f.ask(None, None).await)
        } else {
            None
        };
        let callback_id = callback.as_ref().map(|cb| cb.id.as_str());
        let message_id = f.reserve(callback_id).await;
        sqlx::query("CREATE TRIGGER fail_insert BEFORE INSERT ON messages BEGIN SELECT RAISE(ABORT, 'fixture failure'); END")
            .execute(&f.state.pool).await.unwrap();
        assert_eq!(
            f.send(&message_id, callback_id).await.0,
            StatusCode::INTERNAL_SERVER_ERROR
        );
        assert_eq!(*f.interrupt.borrow(), Some(InterruptCause::PriorityMessage));
        assert!(matches!(
            f.events.try_recv(),
            Err(broadcast::error::TryRecvError::Empty)
        ));
        assert!(f.inbox().await.is_empty());
        if let Some(callback_id) = callback_id {
            let callback = db::get_callback(&f.state.pool, callback_id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(callback.status, CallbackStatus::Pending);
            assert_eq!(callback.response_payload, None);
        }
    }
}

#[tokio::test]
async fn priority_reservation_rechecks_canvas_membership_when_sent() {
    let dir = tempfile::tempdir().unwrap();
    let store = dir.path().join("users.db");
    let config = test_config();
    let (home, state) =
        test_app_on_user_store(config.clone(), dir.path(), &store, db::DEFAULT_CANVAS_ID).await;
    make_test_cookie(&home, "owner").await.unwrap();
    let sender = make_test_cookie(&home, "sender").await.unwrap();
    let owner = db::get_user_by_name(&state.pool, "owner")
        .await
        .unwrap()
        .unwrap();
    let user = db::get_user_by_name(&state.pool, "sender")
        .await
        .unwrap()
        .unwrap();
    let canvas = db::create_canvas(&state.pool, "Private", &owner.id)
        .await
        .unwrap();
    let invite = db::create_canvas_invite(&state.pool, &canvas.id, &owner.id)
        .await
        .unwrap()
        .unwrap();
    assert!(
        db::accept_canvas_invite(&state.pool, &canvas.id, &invite.token, &user.id)
            .await
            .unwrap()
    );
    let (app, private) = test_app_on_user_store(config, dir.path(), &store, &canvas.id).await;
    let agent = create_test_agent(&private.pool, "Recipient", None).await;
    let (status, reservation) =
        post(&app, &sender, &agent.id, "priority/reservations", json!({})).await;
    assert_eq!(status, StatusCode::CREATED, "{reservation}");
    assert_eq!(
        db::remove_canvas_member(&state.pool, &canvas.id, &user.id)
            .await
            .unwrap(),
        db::RemoveMember::Removed
    );
    let id = reservation["message_id"].as_str().unwrap();
    for (path, body) in [
        ("priority/reservations", json!({})),
        ("priority", send_body(id, None)),
    ] {
        let (status, body) = post(&app, &sender, &agent.id, path, body).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["code"], "not_canvas_member");
    }
    assert!(db::get_message(&private.pool, id).await.unwrap().is_none());
}
