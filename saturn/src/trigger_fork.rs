//! Ephemeral ask-fork spine: fork a target into a one-turn responder that
//! answers via spawn callback — target history untouched, no interrupt.
//! Shared by the scheduler/watcher trigger-fire path (`spawn_trigger_fork`,
//! asker = System) and `ask_agent` (asker = Agent).

use tokio::sync::broadcast;
use tracing::warn;

use crate::config::WorkspaceConfig;
use crate::db::{self, MessageSender, MessageType, SqlitePool};
use crate::events::{self, SystemEvent};
use crate::fork_guidance::{SCHEDULE_FORK_GUIDANCE, WATCHER_FORK_GUIDANCE};
use genai::chat::{ChatMessage, ChatRole, MessageContent};

/// Spawn an ephemeral fork of `target` for one trigger fire; returns the fork
/// id. Any post-creation failure terminates the partial fork to prevent an
/// immortal orphan.
pub struct TriggerForkContext<'a> {
    pub pool: &'a SqlitePool,
    pub events: &'a broadcast::Sender<SystemEvent>,
    pub interrupt_map: &'a crate::InterruptMap,
    pub workspace: &'a WorkspaceConfig,
}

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

    // Guidance signals trigger, not question — distinct from ASK_FORK_GUIDANCE.
    let guidance = match integration.kind.as_str() {
        "watcher" => WATCHER_FORK_GUIDANCE,
        _ => SCHEDULE_FORK_GUIDANCE,
    };

    // Same build_trigger_prefix shape as the persistent paths — routing sees
    // identical markers.
    let mut payload = events::build_trigger_prefix(&integration.kind, &integration.id);
    payload.push_str(message_payload);
    let mut event_payload = events::build_trigger_prefix(&integration.kind, &integration.id);
    event_payload.push_str(event_message_payload);

    let params = AskForkParams {
        asker: MessageSender::System,
        caller_label: "system".to_string(),
        guidance,
        expected_wait_secs: 60, // surfaces in list_pending_callbacks for visibility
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
    .map_err(trigger_error_message)?;

    // Mirrors AgentAskAgent/UserAskAgent so forked work agglomerates under the
    // visualizer's "asked" tab; CallbackFulfilled carries response keyed by callback_id.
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

/// Maps spine failures to the trigger path's log-facing error strings.
fn trigger_error_message(e: ForkSetupError) -> String {
    match e.step {
        ForkSetupStep::CreateAgent => format!("create_ephemeral_agent failed: {}", e.source),
        ForkSetupStep::Marker => format!("system marker insert failed: {}", e.source),
        ForkSetupStep::CreateCallback => format!("create_callback failed: {}", e.source),
        ForkSetupStep::PinCallback => format!("set_agent_spawn_callback_id failed: {}", e.source),
        ForkSetupStep::EnqueueMessage => format!("create_message failed: {}", e.source),
    }
}

/// Variation points between the trigger-fire and ask_agent fork paths.
pub struct AskForkParams<'a> {
    /// Callback asker, message sender, and `MessageSent.sender`.
    pub asker: MessageSender,
    /// Display id for SSE `CallbackCreated.from` — the asker's id.
    pub caller_label: String,
    /// Seeded as the fork's `from_label='system'` guidance row.
    pub guidance: &'a str,
    pub expected_wait_secs: u64,
    /// Ask-shaped callbacks carry these; trigger fires leave them empty.
    pub question: Option<&'a str>,
    pub options: Option<&'a [String]>,
    pub workstream: Option<&'a str>,
    /// CallbackRequest body queued to the fork.
    pub payload: &'a str,
    /// Optional canvas-visible replacement; private delivery keeps `payload`.
    pub event_payload: Option<&'a str>,
    /// Bounds inherited history; each caller picks its snapshot policy.
    pub snapshot_rowid: Option<i64>,
}

/// Which spine step failed; callers map steps to their own error strings.
pub enum ForkSetupStep {
    CreateAgent,
    Marker,
    CreateCallback,
    PinCallback,
    EnqueueMessage,
}

pub struct ForkSetupError {
    pub step: ForkSetupStep,
    pub source: String,
}

/// Create + wire an ephemeral fork of `target`: guidance marker, spawn
/// callback, CallbackRequest, then the AgentSpawned/CallbackCreated/
/// MessageSent triple. No unified transaction (ops take `&SqlitePool`), so any
/// post-creation failure terminates the partial fork before surfacing — else
/// an immortal orphan (idle_timeout=0) survives with partial state.
pub async fn spawn_ask_fork(
    pool: &SqlitePool,
    events: &broadcast::Sender<SystemEvent>,
    interrupt_map: &crate::InterruptMap,
    workspace: &WorkspaceConfig,
    target: &db::Agent,
    p: AskForkParams<'_>,
) -> Result<(db::Agent, db::Callback), ForkSetupError> {
    // Fork inherits target's identity verbatim (title/role/workstream/
    // system_prompt/model) so build_system_prompt stays cache-stable; parent_id
    // mirrors target's (not asker's); fork/target link is ephemeral_parent_id.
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
    .map_err(|e| ForkSetupError {
        step: ForkSetupStep::CreateAgent,
        source: e.to_string(),
    })?;

    let (callback, msg) = match setup_fork(pool, &fork, &p).await {
        Ok(t) => t,
        Err(err) => {
            // Rollback via terminate; cleanup errors are logged, not surfaced.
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

    events::emit(
        events,
        SystemEvent::AgentSpawned {
            id: fork.id.clone(),
            // parent_id inherited from target (not asker) — keeps prompt cache-stable.
            parent_id: fork.parent_id.clone(),
            title: fork.title.clone(),
            role: fork.role.clone(),
            ephemeral_parent_id: fork.ephemeral_parent_id.clone(),
            avatar_path: None,
        },
    );
    events::emit(
        events,
        SystemEvent::CallbackCreated {
            id: callback.id.clone(),
            from: p.caller_label,
            to: fork.id.clone(),
        },
    );
    events::emit(
        events,
        SystemEvent::MessageSent {
            id: msg.id.clone(),
            sender: p.asker,
            to: fork.id.clone(),
            workstream: p.workstream.map(|s| s.to_string()),
            msg_type: MessageType::CallbackRequest.as_str().to_string(),
            urgency: "normal".to_string(),
            payload: p.event_payload.unwrap_or(p.payload).to_string(),
            created_at: msg.created_at,
            attachments: Vec::new(),
        },
    );

    Ok((fork, callback))
}

async fn setup_fork(
    pool: &SqlitePool,
    fork: &db::Agent,
    p: &AskForkParams<'_>,
) -> Result<(db::Callback, db::Message), ForkSetupError> {
    // System marker row (from_label='system') survives the trailing-non-self
    // trim; sorts after inherited rows, before the incoming request.
    let marker = ChatMessage {
        role: ChatRole::System,
        content: MessageContent::from_text(p.guidance),
        options: None,
    };
    db::append_history_message(pool, &fork.id, &marker, None, Some("system"))
        .await
        .map_err(|e| ForkSetupError {
            step: ForkSetupStep::Marker,
            source: e.to_string(),
        })?;

    // Spawn callback asker→fork; resolving it (either way) auto-terminates the fork.
    let callback = db::create_callback(
        pool,
        &p.asker,
        Some(&fork.id),
        p.expected_wait_secs,
        None,
        p.question,
        p.options,
        None,
        None,
        None,
    )
    .await
    .map_err(|e| ForkSetupError {
        step: ForkSetupStep::CreateCallback,
        source: e.to_string(),
    })?;

    db::set_agent_spawn_callback_id(pool, &fork.id, &callback.id)
        .await
        .map_err(|e| ForkSetupError {
            step: ForkSetupStep::PinCallback,
            source: e.to_string(),
        })?;

    // Queue as CallbackRequest; dispatcher picks it up next tick (no interrupt).
    let msg = db::create_message(
        pool,
        &p.asker,
        &fork.id,
        MessageType::CallbackRequest,
        db::Urgency::Normal,
        p.workstream,
        p.payload,
        Some(&callback.id),
        None,
    )
    .await
    .map_err(|e| ForkSetupError {
        step: ForkSetupStep::EnqueueMessage,
        source: e.to_string(),
    })?;

    Ok((callback, msg))
}

/// Publish a newly committed side-Ask round. Replayed admission has no new
/// events, work, or callback delivery. The target remains the original agent
/// even though every round uses a different invisible execution identity.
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
    events::emit(
        events,
        SystemEvent::AgentSpawned {
            id: round.fork.id.clone(),
            parent_id: round.fork.parent_id.clone(),
            title: round.fork.title.clone(),
            role: round.fork.role.clone(),
            ephemeral_parent_id: round.fork.ephemeral_parent_id.clone(),
            avatar_path: None,
        },
    );
    events::emit(
        events,
        SystemEvent::CallbackCreated {
            id: round.callback.id.clone(),
            from: match asker {
                MessageSender::User(id) => format!("user:{id}"),
                MessageSender::Agent(id) => id.clone(),
                MessageSender::System => "system".into(),
            },
            to: round.fork.id.clone(),
        },
    );
    events::emit(
        events,
        SystemEvent::MessageSent {
            id: message.id.clone(),
            sender: message.sender.clone(),
            to: message.to_agent.clone(),
            workstream: message.workstream.clone(),
            msg_type: message.msg_type.as_str().into(),
            urgency: message.urgency.as_str().into(),
            payload: message.payload.clone(),
            created_at: message.created_at,
            attachments: Vec::new(),
        },
    );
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
