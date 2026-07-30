//! Ephemeral trigger-fire path shared by the scheduler and watcher runtime:
//! a fire spawns a one-turn fork of the target (delivered via spawn callback,
//! history untouched, no interrupt) instead of writing to the target's inbox.
//! Mirrors `ask_agent::setup_fork` with `asker = System`.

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
pub async fn spawn_trigger_fork(
    pool: &SqlitePool,
    events: &broadcast::Sender<SystemEvent>,
    interrupt_map: &crate::InterruptMap,
    workspace: &WorkspaceConfig,
    integration: &db::Integration,
    message_payload: &str,
    target: &db::Agent,
) -> Result<String, String> {
    let snapshot_rowid = db::get_latest_history_rowid(pool, &target.id)
        .await
        .map_err(|e| format!("snapshot rowid read failed: {}", e))?;

    let fork = db::create_ephemeral_agent(
        pool,
        &target.title,
        target.role.as_deref(),
        target.parent_id.as_deref(),
        target.system_prompt.as_deref(),
        target.model.as_deref(),
        target.reasoning_effort.as_deref(),
        target.workstream.as_deref(),
        &target.id,
        snapshot_rowid,
    )
    .await
    .map_err(|e| format!("create_ephemeral_agent failed: {}", e))?;

    // Best-effort: failures past here clean up the partial fork via lifecycle::terminate.
    let setup = setup_trigger_fork(pool, events, integration, message_payload, &fork, target).await;
    match setup {
        Ok(()) => Ok(fork.id),
        Err(err_msg) => {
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
                    "trigger fork: failed to clean up partial ephemeral fork"
                );
            }
            Err(err_msg)
        }
    }
}

async fn setup_trigger_fork(
    pool: &SqlitePool,
    events: &broadcast::Sender<SystemEvent>,
    integration: &db::Integration,
    message_payload: &str,
    fork: &db::Agent,
    target: &db::Agent,
) -> Result<(), String> {
    // System-marker row: distinct from FORK_GUIDANCE — signals trigger, not question.
    let guidance = match integration.kind.as_str() {
        "watcher" => WATCHER_FORK_GUIDANCE,
        _ => SCHEDULE_FORK_GUIDANCE,
    };
    let marker = ChatMessage {
        role: ChatRole::System,
        content: MessageContent::from_text(guidance),
        options: None,
    };
    db::append_history_message(pool, &fork.id, &marker, None, Some("system"))
        .await
        .map_err(|e| format!("system marker insert failed: {}", e))?;

    // Spawn callback: system-asker; auto_terminate_after_callback fires on any resolve.
    let callback = db::create_callback(
        pool,
        &MessageSender::System,
        Some(&fork.id),
        60, // expected_wait_secs — surfaces in list_pending_callbacks for visibility
        None,
        None,
        None,
        None,
        None,
        None,
    )
    .await
    .map_err(|e| format!("create_callback failed: {}", e))?;

    db::set_agent_spawn_callback_id(pool, &fork.id, &callback.id)
        .await
        .map_err(|e| format!("set_agent_spawn_callback_id failed: {}", e))?;

    // Same build_trigger_prefix shape as the persistent paths — routing sees
    // identical markers.
    let mut payload = events::build_trigger_prefix(&integration.kind, &integration.id);
    payload.push_str(message_payload);

    let sender = MessageSender::System;
    let msg = db::create_message(
        pool,
        &sender,
        &fork.id,
        MessageType::CallbackRequest,
        db::Urgency::Normal,
        None,
        &payload,
        Some(&callback.id),
        None,
    )
    .await
    .map_err(|e| format!("create_message failed: {}", e))?;

    // Same SSE triple as ask_agent (CallbackCreated from="system", MessageSent
    // sender=System); no interrupt::signal.
    events::emit(
        events,
        SystemEvent::AgentSpawned {
            id: fork.id.clone(),
            parent_id: fork.parent_id.clone(),
            title: fork.title.clone(),
            role: fork.role.clone(),
            ephemeral_parent_id: fork.ephemeral_parent_id.clone(),
        },
    );
    events::emit(
        events,
        SystemEvent::CallbackCreated {
            id: callback.id.clone(),
            from: "system".to_string(),
            to: fork.id.clone(),
        },
    );
    events::emit(
        events,
        SystemEvent::MessageSent {
            id: msg.id.clone(),
            sender,
            to: fork.id.clone(),
            workstream: None,
            msg_type: MessageType::CallbackRequest.as_str().to_string(),
            urgency: "normal".to_string(),
            payload,
            created_at: msg.created_at,
            attachments: Vec::new(),
        },
    );
    // Mirrors AgentAskAgent/UserAskAgent so forked work agglomerates under the
    // visualizer's "asked" tab; CallbackFulfilled carries response keyed by callback_id.
    let forked = match integration.kind.as_str() {
        "watcher" => SystemEvent::WatcherFireForked {
            watcher_id: integration.id.clone(),
            target_id: target.id.clone(),
            fork_id: fork.id.clone(),
            callback_id: callback.id.clone(),
            message: message_payload.to_string(),
        },
        _ => SystemEvent::ScheduleFireForked {
            schedule_id: integration.id.clone(),
            target_id: target.id.clone(),
            fork_id: fork.id.clone(),
            callback_id: callback.id.clone(),
            message: message_payload.to_string(),
        },
    };
    events::emit(events, forked);

    Ok(())
}
