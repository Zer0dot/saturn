//! Tool runs against a watchable interrupt map, shared by this binary's tests.

use crate::common::{agent_row, Api, Reply, ToolRig};
use saturn::db::{self, Callback, Integration, Message};
use saturn::interrupt::InterruptCause;
use saturn::tools::{execute_tool, ToolContext, ToolResult};
use serde_json::Value;
use sqlx::SqlitePool;
use tokio::sync::watch;

pub struct Tools {
    pub rig: ToolRig,
    pub interrupts: saturn::InterruptMap,
}

impl Tools {
    pub fn new(pool: &SqlitePool) -> Self {
        Self {
            rig: ToolRig::new(pool),
            interrupts: Default::default(),
        }
    }

    /// Runs `tool` as `agent_id`; a fork gets its parent as
    /// `ephemeral_parent_id`, as the executor sets it.
    pub async fn run(&self, agent_id: &str, tool: &str, args: Value) -> ToolResult {
        let parent = agent_row(&self.rig.pool, agent_id)
            .await
            .ephemeral_parent_id;
        let ctx = ToolContext {
            ephemeral_parent_id: parent.as_deref(),
            interrupt_map: &self.interrupts,
            ..self.rig.ctx(agent_id)
        };
        execute_tool(&ctx, tool, &args).await
    }

    pub fn watch(&self, agent_id: &str) -> watch::Receiver<Option<InterruptCause>> {
        watch_interrupt(&self.interrupts, agent_id)
    }
}

/// Registers `agent_id` as executing, as the dispatcher does mid-turn.
pub fn watch_interrupt(
    interrupts: &saturn::InterruptMap,
    agent_id: &str,
) -> watch::Receiver<Option<InterruptCause>> {
    let (tx, rx) = watch::channel(None);
    interrupts
        .lock()
        .unwrap()
        .insert(agent_id.to_string(), tx.into());
    rx
}

#[track_caller]
pub fn assert_priority_signal(rx: &mut watch::Receiver<Option<InterruptCause>>, why: &str) {
    assert!(rx.has_changed().unwrap(), "{why}: channel must be signaled");
    assert_eq!(
        *rx.borrow_and_update(),
        Some(InterruptCause::PriorityMessage),
        "{why}: cause must be PriorityMessage"
    );
}

/// Every message addressed to `agent_id`, processed or not.
pub async fn inbox(pool: &SqlitePool, agent_id: &str) -> Vec<Message> {
    db::get_agent_inbox(pool, agent_id, true).await.unwrap()
}

/// Enabled `self_only` integration created by agent `creator`.
pub async fn integration(
    pool: &SqlitePool,
    kind: &str,
    title: &str,
    config: &Value,
    creator: &str,
) -> Integration {
    let config = config.to_string();
    db::create_integration(
        pool,
        kind,
        kind,
        title,
        &config,
        true,
        "self_only",
        "agent",
        creator,
    )
    .await
    .unwrap()
}

/// `agent` asks `target_user` (or anyone) for a `purpose` credential.
pub async fn credential_ask(
    pool: &SqlitePool,
    agent: &str,
    target_user: Option<&str>,
    question: &str,
    purpose: Option<&str>,
    purpose_ref: Option<&str>,
) -> Callback {
    let asker = db::MessageSender::Agent(agent.to_string());
    let ask = db::NewCallback {
        target_user,
        question: Some(question),
        purpose,
        purpose_ref,
        ..db::NewCallback::new(&asker, None, 300)
    };
    db::create_callback(pool, ask).await.unwrap()
}

/// Approve/Deny prompt raised by `agent` for `purpose`, aimed at `user`.
pub async fn grant_ask(
    pool: &SqlitePool,
    agent: &str,
    user: Option<&str>,
    question: &str,
    purpose: &str,
    purpose_ref: &str,
) -> Callback {
    let options = ["Approve".to_string(), "Deny".to_string()];
    let asker = db::MessageSender::Agent(agent.to_string());
    let ask = db::NewCallback {
        target_user: user,
        question: Some(question),
        options: Some(&options),
        purpose: Some(purpose),
        purpose_ref: Some(purpose_ref),
        ..db::NewCallback::new(&asker, None, 300)
    };
    db::create_callback(pool, ask).await.unwrap()
}

/// The logged-in user answers `callback_id` through the inbox route.
pub async fn post_answer(api: &Api, agent: &str, callback_id: &str, payload: &str) -> Reply {
    let uri = format!("/api/v1/agents/{agent}/inbox");
    let body = serde_json::json!({ "payload": payload, "callback_id": callback_id });
    api.post(&uri, body).await
}

/// [`post_answer`] that must succeed.
pub async fn answer(api: &Api, agent: &str, callback_id: &str, payload: &str) {
    let reply = post_answer(api, agent, callback_id, payload).await;
    assert!(
        reply.status.is_success(),
        "{payload}: {}: {}",
        reply.status,
        reply.text
    );
}

pub async fn user_id(pool: &SqlitePool, name: &str) -> String {
    db::get_user_by_name(pool, name).await.unwrap().unwrap().id
}
