//! Single-use priority reservations: one delivery under concurrent reuse,
//! bound to user, agent, callback and route, and never published on failure.

use super::support::user_id;
use crate::common::{
    callback_row, create_test_agent, exec, test_app_on_user_store, test_app_with_config_and_state,
    test_config, Api, Reply,
};
use axum::http::StatusCode;
use saturn::api::{self, AppState};
use saturn::db::{self, Callback, CallbackStatus, MessageSender, MessageType, Urgency};
use saturn::events::SystemEvent;
use saturn::interrupt::InterruptCause;
use serde_json::{json, Value};
use tokio::sync::{broadcast, watch};

const RESERVE: &str = "priority/reservations";

struct Fixture {
    state: AppState,
    sender: Api,
    sender_id: String,
    agent: String,
    events: broadcast::Receiver<SystemEvent>,
    interrupt: watch::Receiver<Option<InterruptCause>>,
}

impl Fixture {
    async fn new() -> Self {
        let (app, state) = test_app_with_config_and_state(test_config()).await;
        let sender = Api::login(&app, "sender").await;
        let sender_id = user_id(&state.pool, "sender").await;
        let agent = create_test_agent(&state.pool, "Recipient", None).await.id;
        let (tx, interrupt) = watch::channel(None);
        let interrupts = &state.interrupt_map;
        interrupts.lock().unwrap().insert(agent.clone(), tx.into());
        let events = state.events.subscribe();
        Self {
            state,
            sender,
            sender_id,
            agent,
            events,
            interrupt,
        }
    }

    async fn ask(&self, target_user: Option<&str>, purpose: Option<&str>) -> Callback {
        let asker = MessageSender::Agent(self.agent.clone());
        let ask = db::NewCallback {
            target_user,
            question: Some("Which color?"),
            purpose,
            ..db::NewCallback::new(&asker, None, 300)
        };
        db::create_callback(&self.state.pool, ask).await.unwrap()
    }

    async fn reserve(&self, callback: Option<&str>) -> String {
        let body = callback.map_or_else(|| json!({}), |id| json!({"callback_id": id}));
        let reply = post(&self.sender, &self.agent, RESERVE, body).await;
        let body = reply.is(StatusCode::CREATED);
        let id = body["message_id"].as_str().unwrap();
        assert_eq!(
            uuid::Uuid::parse_str(id).unwrap().get_version(),
            Some(uuid::Version::Random)
        );
        id.to_string()
    }

    async fn send(&self, message_id: &str, callback: Option<&str>) -> Reply {
        let body = send_body(message_id, callback);
        post(&self.sender, &self.agent, "priority", body).await
    }

    async fn inbox(&self) -> Vec<db::Message> {
        db::get_agent_inbox(&self.state.pool, &self.agent, true)
            .await
            .unwrap()
    }

    async fn callback(&self, id: &str) -> Callback {
        callback_row(&self.state.pool, id).await
    }

    fn assert_quiet(&mut self) {
        assert_eq!(*self.interrupt.borrow(), None);
        assert!(matches!(
            self.events.try_recv(),
            Err(broadcast::error::TryRecvError::Empty)
        ));
    }
}

async fn post(as_user: &Api, agent: &str, path: &str, body: Value) -> Reply {
    as_user
        .post(&format!("/api/v1/agents/{agent}/{path}"), body)
        .await
}

fn send_body(message_id: &str, callback: Option<&str>) -> Value {
    let mut body = json!({"reservation_id": message_id, "payload": "blue"});
    if let Some(callback) = callback {
        body["callback_id"] = json!(callback);
    }
    body
}

#[track_caller]
fn assert_invalid(reply: Reply) {
    reply.code(StatusCode::BAD_REQUEST, "reservation_invalid");
}

#[tokio::test]
async fn priority_reservation_publishes_exact_id_once_under_concurrent_reuse() {
    for is_answer in [false, true] {
        let mut f = Fixture::new().await;
        let callback = if is_answer {
            Some(f.ask(Some(&f.sender_id), None).await)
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
        let (accepted, rejected) = if left.status == StatusCode::CREATED {
            (left, right)
        } else {
            (right, left)
        };
        assert_invalid(rejected);
        assert_eq!(accepted.is(StatusCode::CREATED)["id"], message_id);

        let inbox = f.inbox().await;
        assert_eq!(inbox.len(), 1);
        let row = &inbox[0];
        assert_eq!(row.id, message_id);
        assert_eq!(row.sender, MessageSender::User(f.sender_id.clone()));
        assert_eq!(*f.interrupt.borrow(), Some(InterruptCause::PriorityMessage));
        if let Some(callback_id) = callback_id {
            assert_eq!(row.msg_type, MessageType::CallbackResponse);
            assert_eq!(row.urgency, Urgency::Normal);
            assert_eq!(row.callback_id.as_deref(), Some(callback_id));
            assert_eq!(row.payload, "Question:\n\nWhich color?\n\nAnswer: blue");
            let callback = f.callback(callback_id).await;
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
    let other_user = Api::login(&f.sender.app, "other").await;
    let other_agent = create_test_agent(&f.state.pool, "Other Agent", None)
        .await
        .id;
    let callback = f.ask(None, None).await;
    let other_callback = f.ask(None, None).await;
    let id = f.reserve(Some(&callback.id)).await;
    let valid = send_body(&id, Some(&callback.id));
    let anon = Api::anon(&f.sender.app);
    for (path, body) in [(RESERVE, json!({})), ("priority", valid.clone())] {
        let reply = post(&anon, &f.agent, path, body).await;
        assert_eq!(reply.status, StatusCode::UNAUTHORIZED, "{path}");
    }
    assert_invalid(post(&other_user, &f.agent, "priority", valid.clone()).await);
    assert_invalid(post(&f.sender, &other_agent, "priority", valid.clone()).await);
    assert_invalid(post(&f.sender, &f.agent, "inbox", valid).await);
    assert_invalid(f.send(&id, Some(&other_callback.id)).await);
    assert_invalid(f.send(&id, None).await);
    assert_invalid(f.send("unissued", Some(&callback.id)).await);
    assert!(f.inbox().await.is_empty());
    f.assert_quiet();
    f.send(&id, Some(&callback.id))
        .await
        .is(StatusCode::CREATED);
}

#[tokio::test]
async fn priority_reservation_does_not_survive_router_restart_or_agent_termination() {
    let mut f = Fixture::new().await;
    let ask = f.ask(None, None).await;
    let answer_id = f.reserve(Some(&ask.id)).await;
    let standard_id = f.reserve(None).await;
    let restarted = Api::new(&api::router(f.state.clone()), &f.sender.cookie);
    let standard = send_body(&standard_id, None);
    assert_invalid(post(&restarted, &f.agent, "priority", standard).await);
    let terminated = db::force_terminate_agent(&f.state.pool, &f.agent).await;
    assert!(terminated.unwrap());
    assert_invalid(f.send(&standard_id, None).await);
    assert_invalid(f.send(&answer_id, Some(&ask.id)).await);
    assert_invalid(post(&f.sender, &f.agent, RESERVE, json!({})).await);
    assert_eq!(f.callback(&ask.id).await.status, CallbackStatus::Pending);
    assert!(f.inbox().await.is_empty());
    f.assert_quiet();
}

#[tokio::test]
async fn priority_reservation_rechecks_callback_eligibility_and_excludes_protected_purposes() {
    let mut f = Fixture::new().await;
    let other = Api::login(&f.sender.app, "other").await;
    let other_id = user_id(&f.state.pool, "other").await;
    let targeted = f.ask(Some(&other_id), None).await;
    let targeted_body = json!({"callback_id": targeted.id});
    assert_invalid(post(&f.sender, &f.agent, RESERVE, targeted_body.clone()).await);
    let reply = post(&other, &f.agent, RESERVE, targeted_body).await;
    reply.is(StatusCode::CREATED);
    let standard_id = f.reserve(None).await;
    for purpose in [
        "integration_credential",
        "github_repo_grant",
        "private_host_grant",
        "future_purpose",
        "",
    ] {
        let ask = f.ask(None, Some(purpose)).await;
        let reserve = json!({"callback_id": ask.id});
        assert_invalid(post(&f.sender, &f.agent, RESERVE, reserve).await);
        assert_invalid(f.send(&standard_id, Some(&ask.id)).await);
        let decline = format!("callbacks/{}/decline-credential", ask.id);
        let body = json!({"reservation_id": standard_id});
        assert_invalid(post(&f.sender, &f.agent, &decline, body).await);
        let status = f.callback(&ask.id).await.status;
        assert_eq!(status, CallbackStatus::Pending, "{purpose:?}");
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
        let sender = MessageSender::User(f.sender_id.clone());
        let (msg_type, urgency, payload) = if is_answer {
            (
                MessageType::CallbackResponse,
                Urgency::Normal,
                "Question:\n\nWhich color?\n\nAnswer: blue",
            )
        } else {
            (MessageType::Standard, Urgency::Priority, "blue")
        };
        let echo = db::NewMessage {
            msg_type: msg_type.clone(),
            urgency,
            callback_id,
            ..db::NewMessage::new(&sender, &f.agent, payload)
        };
        let existing = db::create_message(&f.state.pool, echo).await.unwrap();
        let sql = "UPDATE messages SET id = ?, processed = 1 WHERE id = ?";
        exec(&f.state.pool, sql, &[&message_id, &existing.id]).await;
        let mut reminder = None;
        if let Some(id) = callback_id {
            let message = db::NewMessage {
                msg_type: MessageType::System,
                callback_id: Some(id),
                ..db::NewMessage::new(&MessageSender::System, &f.agent, "reminder")
            };
            reminder = Some(db::create_message(&f.state.pool, message).await.unwrap());
        }
        let reply = f.send(&message_id, callback_id).await;
        reply.code(StatusCode::CONFLICT, "reservation_collision");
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
            let callback = f.callback(callback_id).await;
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
        exec(&f.state.pool, "CREATE TRIGGER fail_insert BEFORE INSERT ON messages BEGIN SELECT RAISE(ABORT, 'fixture failure'); END", &[]).await;
        let reply = f.send(&message_id, callback_id).await;
        reply.is(StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(*f.interrupt.borrow(), Some(InterruptCause::PriorityMessage));
        assert!(matches!(
            f.events.try_recv(),
            Err(broadcast::error::TryRecvError::Empty)
        ));
        assert!(f.inbox().await.is_empty());
        if let Some(callback_id) = callback_id {
            let callback = f.callback(callback_id).await;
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
    Api::login(&home, "owner").await;
    let sender = Api::login(&home, "sender").await;
    let owner = user_id(&state.pool, "owner").await;
    let user = user_id(&state.pool, "sender").await;
    let canvas = db::create_canvas(&state.pool, "Private", &owner)
        .await
        .unwrap();
    let invite = db::create_canvas_invite(&state.pool, &canvas.id, &owner)
        .await
        .unwrap()
        .unwrap();
    assert!(
        db::accept_canvas_invite(&state.pool, &canvas.id, &invite.token, &user)
            .await
            .unwrap()
    );
    let (app, private) = test_app_on_user_store(config, dir.path(), &store, &canvas.id).await;
    let sender = Api::new(&app, &sender.cookie);
    let agent = create_test_agent(&private.pool, "Recipient", None).await;
    let reservation = post(&sender, &agent.id, RESERVE, json!({})).await;
    let reservation = reservation.is(StatusCode::CREATED);
    assert_eq!(
        db::remove_canvas_member(&state.pool, &canvas.id, &user)
            .await
            .unwrap(),
        db::RemoveMember::Removed
    );
    let id = reservation["message_id"].as_str().unwrap();
    for (path, body) in [(RESERVE, json!({})), ("priority", send_body(id, None))] {
        let reply = post(&sender, &agent.id, path, body).await;
        reply.code(StatusCode::FORBIDDEN, "not_canvas_member");
    }
    assert!(db::get_message(&private.pool, id).await.unwrap().is_none());
}
