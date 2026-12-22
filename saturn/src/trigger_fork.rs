//! Ephemeral trigger forks: a one-turn responder of the target that answers
//! through its spawn callback, leaving the target's history untouched. Also
//! publishes the events of a committed side-Ask round.

use tokio::sync::broadcast;
use tracing::warn;

use crate::config::WorkspaceConfig;
use crate::db::{self, MessageSender, MessageType, SqlitePool};
use crate::events::{self, SystemEvent};
use crate::fork_guidance::{SCHEDULE_FORK_GUIDANCE, WATCHER_FORK_GUIDANCE};
use genai::chat::{ChatMessage, ChatRole, MessageContent};

pub struct TriggerForkContext<'a> {
    pub pool: &'a SqlitePool,
    pub events: &'a broadcast::Sender<SystemEvent>,
    pub interrupt_map: &'a crate::InterruptMap,
    pub workspace: &'a WorkspaceConfig,
}

/// Spawn an ephemeral fork of `target` for one trigger fire; returns its id.
pub async fn spawn_trigger_fork(
    ctx: TriggerForkContext<'_>,
    integration: &db::Integration,
    message_payload: &str,
    event_message_payload: &str,
    target: &db::Agent,
) -> Result<String, String> {
    let snapshot_rowid = db::get_latest_history_rowid(ctx.pool, &target.id)
        .await
        .map_err(|e| format!("snapshot rowid read failed: {}", e))?;

    let guidance = match integration.kind.as_str() {
        "watcher" => WATCHER_FORK_GUIDANCE,
        _ => SCHEDULE_FORK_GUIDANCE,
    };

    let mut payload = events::build_trigger_prefix(&integration.kind, &integration.id);
    payload.push_str(message_payload);
    let mut event_payload = events::build_trigger_prefix(&integration.kind, &integration.id);
    event_payload.push_str(event_message_payload);

    let params = AskForkParams {
        asker: MessageSender::System,
        caller_label: "system".to_string(),
        guidance,
        expected_wait_secs: 60,
        question: None,
        options: None,
        workstream: None,
        payload: &payload,
        event_payload: Some(&event_payload),
        snapshot_rowid,
    };
    let (fork, callback) = spawn_ask_fork(
        ctx.pool,
        ctx.events,
        ctx.interrupt_map,
        ctx.workspace,
        target,
        params,
    )
    .await
    .map_err(|e| e.source)?;

    let forked = match integration.kind.as_str() {
        "watcher" => SystemEvent::WatcherFireForked {
            watcher_id: integration.id.clone(),
            target_id: target.id.clone(),
            fork_id: fork.id.clone(),
            callback_id: callback.id.clone(),
            message: event_message_payload.to_string(),
        },
        _ => SystemEvent::ScheduleFireForked {
            schedule_id: integration.id.clone(),
            target_id: target.id.clone(),
            fork_id: fork.id.clone(),
            callback_id: callback.id.clone(),
            message: message_payload.to_string(),
        },
    };
    events::emit(ctx.events, forked);

    Ok(fork.id)
}

pub struct AskForkParams<'a> {
    /// Callback asker and message sender.
    pub asker: MessageSender,
    /// `CallbackCreated.from` on the wire.
    pub caller_label: String,
    /// Seeded as the fork's `system` guidance row.
    pub guidance: &'a str,
    pub expected_wait_secs: u64,
    pub question: Option<&'a str>,
    pub options: Option<&'a [String]>,
    pub workstream: Option<&'a str>,
    /// CallbackRequest body queued to the fork.
    pub payload: &'a str,
    /// Canvas-visible replacement for `payload` on `MessageSent`.
    pub event_payload: Option<&'a str>,
    pub snapshot_rowid: Option<i64>,
}

/// The failed setup step and its error, e.g. `create_callback failed: ..`.
pub struct ForkSetupError {
    pub source: String,
}

fn failed(step: &'static str) -> impl Fn(sqlx::Error) -> ForkSetupError {
    move |e| ForkSetupError {
        source: format!("{step} failed: {e}"),
    }
}

/// Create and wire an ephemeral fork of `target`, then emit AgentSpawned,
/// CallbackCreated and MessageSent. The steps share no transaction, so a
/// failure after creation terminates the partial fork: it would never expire.
pub async fn spawn_ask_fork(
    pool: &SqlitePool,
    events: &broadcast::Sender<SystemEvent>,
    interrupt_map: &crate::InterruptMap,
    workspace: &WorkspaceConfig,
    target: &db::Agent,
    p: AskForkParams<'_>,
) -> Result<(db::Agent, db::Callback), ForkSetupError> {
    // The target's identity verbatim keeps the system prompt cache-stable.
    let fork = db::create_ephemeral_agent_with_model_tier(
        pool,
        &target.title,
        target.role.as_deref(),
        target.parent_id.as_deref(),
        target.system_prompt.as_deref(),
        target.model.as_deref(),
        target.model_tier.as_deref(),
        target.reasoning_effort.as_deref(),
        target.workstream.as_deref(),
        &target.id,
        p.snapshot_rowid,
    )
    .await
    .map_err(failed("create_ephemeral_agent"))?;

    let (callback, msg) = match setup_fork(pool, &fork, &p).await {
        Ok(t) => t,
        Err(err) => {
            if let Err(e) = crate::lifecycle::terminate(
                pool,
                events,
                workspace,
                interrupt_map,
                &fork.id,
                "ephemeral_setup_failed",
            )
            .await
            {
                warn!(
                    fork_id = %fork.id,
                    cleanup_error = %e,
                    "Failed to clean up partially-created ephemeral fork after setup error"
                );
            }
            return Err(err);
        }
    };

    events::emit(events, SystemEvent::agent_spawned(&fork));
    events::emit(
        events,
        SystemEvent::CallbackCreated {
            id: callback.id.clone(),
            from: p.caller_label,
            to: fork.id.clone(),
        },
    );
    events::emit_message_sent_with_payload(
        events,
        &msg,
        p.event_payload.unwrap_or(p.payload).to_string(),
    );

    Ok((fork, callback))
}

async fn setup_fork(
    pool: &SqlitePool,
    fork: &db::Agent,
    p: &AskForkParams<'_>,
) -> Result<(db::Callback, db::Message), ForkSetupError> {
    // A `system` row survives the trailing-non-self trim.
    let marker = ChatMessage {
        role: ChatRole::System,
        content: MessageContent::from_text(p.guidance),
        options: None,
    };
    db::append_history_message(pool, &fork.id, &marker, None, Some("system"))
        .await
        .map_err(failed("system marker insert"))?;

    // Resolving the spawn callback either way auto-terminates the fork.
    let callback = db::create_callback(
        pool,
        db::NewCallback {
            question: p.question,
            options: p.options,
            ..db::NewCallback::new(&p.asker, Some(&fork.id), p.expected_wait_secs)
        },
    )
    .await
    .map_err(failed("create_callback"))?;

    db::set_agent_spawn_callback_id(pool, &fork.id, &callback.id)
        .await
        .map_err(failed("set_agent_spawn_callback_id"))?;

    let msg = db::create_message(
        pool,
        db::NewMessage {
            msg_type: MessageType::CallbackRequest,
            workstream: p.workstream,
            callback_id: Some(&callback.id),
            ..db::NewMessage::new(&p.asker, &fork.id, p.payload)
        },
    )
    .await
    .map_err(failed("create_message"))?;

    Ok((callback, msg))
}

/// Publish a newly committed side-Ask round; a replayed round has no events.
/// The target stays the original agent although each round runs in a new fork.
pub(crate) fn emit_question_round(
    events: &broadcast::Sender<SystemEvent>,
    round: &db::CreatedAskRound,
    target_id: &str,
    asker: &MessageSender,
    question: &str,
    options: &[String],
) {
    let Some(message) = &round.message else {
        return;
    };
    events::emit(events, SystemEvent::agent_spawned(&round.fork));
    events::emit(events, SystemEvent::callback_created(&round.callback));
    events::emit_message_sent(events, message);
    let event = match asker {
        MessageSender::User(id) => SystemEvent::UserAskAgent {
            user_id: id.clone(),
            target_id: target_id.into(),
            fork_id: round.fork.id.clone(),
            callback_id: round.callback.id.clone(),
            question: question.into(),
            options: options.to_vec(),
            exchange_id: Some(round.exchange_id.clone()),
        },
        MessageSender::Agent(id) => SystemEvent::AgentAskAgent {
            asker_id: id.clone(),
            target_id: target_id.into(),
            fork_id: round.fork.id.clone(),
            callback_id: round.callback.id.clone(),
            question: question.into(),
            options: options.to_vec(),
            exchange_id: Some(round.exchange_id.clone()),
        },
        MessageSender::System => return,
    };
    events::emit(events, event);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support;
    use serde_json::{json, Value};

    const PARAMS: AskForkParams<'static> = AskForkParams {
        asker: MessageSender::System,
        caller_label: String::new(),
        guidance: "guidance",
        expected_wait_secs: 60,
        question: None,
        options: None,
        workstream: None,
        payload: "payload",
        event_payload: None,
        snapshot_rowid: None,
    };

    async fn spawn(
        pool: &SqlitePool,
        tx: &broadcast::Sender<SystemEvent>,
        target: &db::Agent,
    ) -> Result<db::Agent, String> {
        let workspace = WorkspaceConfig {
            enabled: false,
            ..Default::default()
        };
        spawn_ask_fork(pool, tx, &Default::default(), &workspace, target, PARAMS)
            .await
            .map(|(fork, _)| fork)
            .map_err(|e| e.source)
    }

    fn next_wire(rx: &mut broadcast::Receiver<SystemEvent>) -> Value {
        serde_json::to_value(rx.try_recv().unwrap()).unwrap()
    }

    #[tokio::test]
    async fn fork_events_inherit_role_and_parent_but_not_the_avatar() {
        let pool = test_support::pool().await;
        let parent = test_support::agent(&pool, "parent").await;
        let agent = test_support::agent(&pool, "asker").await;
        let new_target = db::NewAgent {
            role: Some("analyst"),
            parent_id: Some(&parent.id),
            ..db::NewAgent::new("target")
        };
        let target = db::Agent {
            avatar_path: Some("face.png".into()),
            ..db::create_agent(&pool, new_target).await.unwrap()
        };
        sqlx::query("UPDATE agents SET avatar_path = 'face.png' WHERE id = ?")
            .bind(&target.id)
            .execute(&pool)
            .await
            .unwrap();
        let spawned = |fork: &db::Agent| {
            json!({"type": "agent_spawned", "id": fork.id,
                "ephemeral_parent_id": target.id, "parent_id": parent.id,
                "title": "target", "role": "analyst", "avatar_path": Value::Null})
        };
        let (tx, mut rx) = broadcast::channel(16);
        let fork = spawn(&pool, &tx, &target).await.unwrap();
        assert_eq!(next_wire(&mut rx), spawned(&fork));

        let user = db::create_or_get_user_by_name(&pool, "alice")
            .await
            .unwrap();
        let askers = [
            (
                MessageSender::User(user.id.clone()),
                format!("user:{}", user.id),
            ),
            (MessageSender::Agent(agent.id.clone()), agent.id.clone()),
        ];
        for (asker, from) in askers {
            let round = db::create_initial_ask(&pool, &target, &asker, "q", &[], 60, None)
                .await
                .unwrap();
            let (tx, mut rx) = broadcast::channel(16);
            emit_question_round(&tx, &round, &target.id, &asker, "q", &[]);
            assert_eq!(next_wire(&mut rx), spawned(&round.fork));
            assert_eq!(
                next_wire(&mut rx),
                json!({"type": "callback_created", "id": round.callback.id,
                    "from": from, "to": round.fork.id})
            );
        }
    }

    #[tokio::test]
    async fn a_failed_setup_step_is_named_and_leaves_no_live_fork() {
        for (step, write, partial_forks) in [
            ("create_ephemeral_agent", "INSERT ON agents", 0),
            ("system marker insert", "INSERT ON agent_history", 1),
            ("create_callback", "INSERT ON callbacks", 1),
            (
                "set_agent_spawn_callback_id",
                "UPDATE OF spawn_callback_id ON agents",
                1,
            ),
            ("create_message", "INSERT ON messages", 1),
        ] {
            let pool = test_support::pool().await;
            let target = test_support::agent(&pool, "target").await;
            sqlx::query(&format!(
                "CREATE TRIGGER fail_step BEFORE {write} BEGIN SELECT RAISE(ABORT, 'boom'); END"
            ))
            .execute(&pool)
            .await
            .unwrap();
            let (tx, mut rx) = broadcast::channel(16);

            let error = spawn(&pool, &tx, &target).await.unwrap_err();

            assert!(error.starts_with(&format!("{step} failed: ")), "{error}");
            assert!(error.contains("boom"), "{error}");
            let statuses: Vec<String> =
                sqlx::query_scalar("SELECT status FROM agents WHERE ephemeral_parent_id = ?")
                    .bind(&target.id)
                    .fetch_all(&pool)
                    .await
                    .unwrap();
            assert_eq!(statuses, vec!["terminated"; partial_forks], "{step}");
            while let Ok(event) = rx.try_recv() {
                assert!(
                    !matches!(event, SystemEvent::AgentSpawned { .. }),
                    "{step} announced a failed fork"
                );
            }
        }
    }
}
