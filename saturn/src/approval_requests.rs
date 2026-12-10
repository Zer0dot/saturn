//! Volatile, one-shot transport for a blocked call's redacted human question.

use crate::db::{self, Agent, Callback, CallbackKind, CallbackStatus, MessageSender};
use crate::events::{emit, SystemEvent};
use sqlx::SqlitePool;
use std::collections::{hash_map::Entry, HashMap};
use std::sync::{LazyLock, Mutex};
use tokio::sync::{broadcast, oneshot};
use tokio::time::{sleep_until, Instant};

pub(crate) const PURPOSE: &str = "tool_approval";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    AllowOnce,
    Deny,
}

#[derive(Debug, thiserror::Error)]
pub enum RequestError {
    #[error("the approval request expired")]
    Expired,
    #[error("the approval request has no available recipient")]
    Unavailable,
    #[error("could not look up the approval recipient")]
    Database(#[from] sqlx::Error),
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum DecisionError {
    Missing,
    Expired,
}

struct Pending {
    pool: SqlitePool,
    events: broadcast::Sender<SystemEvent>,
    agent_id: String,
    user_id: String,
    preview: String,
    created_at: i64,
    expires_at: Instant,
    expected_wait_secs: i64,
    answer: oneshot::Sender<Decision>,
}

impl Pending {
    fn belongs_to(
        &self,
        pool: &SqlitePool,
        events: &broadcast::Sender<SystemEvent>,
        user_id: &str,
    ) -> bool {
        // Pool options live in the shared PoolInner, not in its cloned handle.
        std::ptr::eq(self.pool.options(), pool.options())
            && self.events.same_channel(events)
            && self.user_id == user_id
    }

    fn project(&self, id: &str) -> Callback {
        Callback {
            id: id.to_owned(),
            asker: MessageSender::Agent(self.agent_id.clone()),
            to_agent: None,
            status: CallbackStatus::Pending,
            created_at: self.created_at,
            expected_wait_secs: self.expected_wait_secs,
            last_pinged_at: None,
            target_user_id: Some(self.user_id.clone()),
            skill_name: None,
            question: Some(self.preview.clone()),
            options: Some(Vec::new()),
            sub_questions: None,
            purpose: Some(PURPOSE.to_owned()),
            purpose_ref: None,
            response_payload: None,
            resolved_at: None,
            fail_reason: None,
            target_id: None,
            kind: CallbackKind::Ask,
        }
    }
}

fn emit_to(events: &broadcast::Sender<SystemEvent>, viewer_id: String, event: SystemEvent) {
    emit(
        events,
        SystemEvent::ForViewer {
            viewer_id,
            event: Box::new(event),
        },
    );
}

static PENDING: LazyLock<Mutex<HashMap<String, Pending>>> = LazyLock::new(Mutex::default);

struct RequestGuard {
    id: String,
    failure: &'static str,
}

impl Drop for RequestGuard {
    fn drop(&mut self) {
        let pending = PENDING.lock().unwrap().remove(&self.id);
        if let Some(pending) = pending {
            emit_to(
                &pending.events,
                pending.user_id,
                SystemEvent::CallbackFailed {
                    id: self.id.clone(),
                    reason: self.failure.to_owned(),
                },
            );
        }
    }
}

async fn known_recipient(pool: &SqlitePool, user_id: &str) -> Result<bool, sqlx::Error> {
    if user_id.is_empty() || user_id.eq_ignore_ascii_case(db::SYSTEM_USER_ID) {
        return Ok(false);
    }
    Ok(db::get_user(pool, user_id).await?.is_some())
}

/// Rechecks the exact recipient without substituting another person.
pub async fn recipient_is_current(
    pool: &SqlitePool,
    canvas_id: &str,
    user_id: &str,
) -> Result<bool, sqlx::Error> {
    if !known_recipient(pool, user_id).await? {
        return Ok(false);
    }
    if db::user_store::is_attached(pool).await? {
        return db::may_use_canvas(pool, canvas_id, user_id).await;
    }
    Ok(true)
}

/// Waits for a typed decision. Dropping the future discards its request.
/// The caller supplies a redacted preview; invocation data cannot enter the broker.
pub async fn request(
    pool: &SqlitePool,
    events: &broadcast::Sender<SystemEvent>,
    agent: &Agent,
    user_id: &str,
    preview: String,
    expires_at: Instant,
) -> Result<Decision, RequestError> {
    let known = tokio::time::timeout_at(expires_at, known_recipient(pool, user_id))
        .await
        .map_err(|_| RequestError::Expired)??;
    if !known {
        return Err(RequestError::Unavailable);
    }
    let (mut guard, mut receiver) = {
        let mut requests = PENDING.lock().unwrap();
        let now = Instant::now();
        if now >= expires_at {
            return Err(RequestError::Expired);
        }
        let (answer, receiver) = oneshot::channel();
        let pending = Pending {
            pool: pool.clone(),
            events: events.clone(),
            agent_id: agent.id.clone(),
            user_id: user_id.to_owned(),
            preview,
            created_at: chrono::Utc::now().timestamp(),
            expires_at,
            expected_wait_secs: i64::try_from((expires_at - now).as_secs()).unwrap_or(i64::MAX),
            answer,
        };
        let id = loop {
            let id = uuid::Uuid::new_v4().to_string();
            if let Entry::Vacant(entry) = requests.entry(id.clone()) {
                // Publish before a pending poll can observe and close this id.
                emit_to(
                    events,
                    user_id.to_owned(),
                    SystemEvent::AgentAskUser {
                        agent_id: agent.id.clone(),
                        agent_title: agent.title.clone(),
                        callback_id: id.clone(),
                        question: pending.preview.clone(),
                        options: Vec::new(),
                        sub_questions: Vec::new(),
                        target_user: Some(user_id.to_owned()),
                        purpose: Some(PURPOSE.to_owned()),
                    },
                );
                entry.insert(pending);
                break id;
            }
        };
        (
            RequestGuard {
                id,
                failure: "tool_approval_cancelled",
            },
            receiver,
        )
    };
    tokio::select! {
        biased;
        decision = &mut receiver => decision.map_err(|_| RequestError::Unavailable),
        _ = sleep_until(expires_at) => {
            guard.failure = "tool_approval_expired";
            Err(RequestError::Expired)
        }
    }
}

pub(crate) fn pending_for(
    pool: &SqlitePool,
    events: &broadcast::Sender<SystemEvent>,
    user_id: &str,
) -> Vec<Callback> {
    let requests = PENDING.lock().unwrap();
    let now = Instant::now();
    requests
        .iter()
        .filter(|(_, request)| {
            request.belongs_to(pool, events, user_id) && now < request.expires_at
        })
        .map(|(id, request)| request.project(id))
        .collect()
}

pub(crate) fn decide(
    pool: &SqlitePool,
    events: &broadcast::Sender<SystemEvent>,
    agent_id: &str,
    user_id: &str,
    id: &str,
    decision: Decision,
) -> Result<(), DecisionError> {
    let mut requests = PENDING.lock().unwrap();
    let Entry::Occupied(entry) = requests.entry(id.to_owned()) else {
        return Err(DecisionError::Missing);
    };
    let pending = entry.get();
    if !pending.belongs_to(pool, events, user_id) || pending.agent_id != agent_id {
        return Err(DecisionError::Missing);
    }
    if Instant::now() >= pending.expires_at {
        return Err(DecisionError::Expired);
    }
    let Pending {
        answer,
        events,
        user_id,
        ..
    } = entry.remove();
    drop(requests);
    let (event, result) = if answer.send(decision).is_ok() {
        (
            SystemEvent::CallbackFulfilled {
                id: id.to_owned(),
                response: String::new(),
                options: Vec::new(),
            },
            Ok(()),
        )
    } else {
        (
            SystemEvent::CallbackFailed {
                id: id.to_owned(),
                reason: "tool_approval_cancelled".to_owned(),
            },
            Err(DecisionError::Missing),
        )
    };
    emit_to(&events, user_id, event);
    result
}
