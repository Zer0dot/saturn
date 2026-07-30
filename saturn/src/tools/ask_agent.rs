//! ask_agent tool - ephemerally ask another agent a question.
//!
//! Forks the target into a one-turn ephemeral responder that inherits its
//! history via `ephemeral_history_snapshot_rowid`, answers via callback, then
//! auto-terminates — history stays untouched; parallel asks run as concurrent,
//! non-serializing forks with a reduced toolset whose spawns cascade ephemeral.

use super::{ToolContext, ToolResult};
use crate::db::{self, MessageSender, MessageType};
use crate::events::{self, SystemEvent};
use genai::chat::{ChatMessage, ChatRole, MessageContent, Tool};
use serde_json::{json, Value};
use tracing::info;

/// Injected into the fork's history as a `from_label='system'` row (not a
/// system-prompt suffix) so the parent's prompt stays byte-identical for
/// prefix-cache hits; canonical here so materialize-fork can strip it.
const FORK_GUIDANCE: &str = crate::fork_guidance::ASK_FORK_GUIDANCE;

pub fn tool() -> Tool {
    Tool::new("ask_agent")
        .with_description(
            "Ask another agent a question — N parallel calls fan out as N concurrent forks; \
             target's permanent history is untouched. Default tool for any read-only query \
             (knowledge lookups, status checks, \"what do you know about X?\"). Each call \
             forks the target with their current state, runs one turn, answers via callback, \
             then the fork terminates. The target itself is never woken. Use `send_message` \
             only when the target must remember the exchange.",
        )
        .with_schema(json!({
            "type": "object",
            "properties": {
                "target_agent": {
                    "type": "string",
                    "description": "Name of the agent to ask (their `title`, as shown by `search_agents`). Must be a persistent (non-ephemeral) agent — forks are answer-only and not directly askable."
                },
                "question": {
                    "type": "string",
                    "description": "The question to ask. Include any context the target needs to answer; do not rely on whatever message they might have unanswered in their inbox."
                },
                "options": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Optional list of constrained answers the fork should pick from. Omit for free-form questions. Reduces fork generation cost and gives you a structured-answer affordance."
                },
                "expected_wait_secs": {
                    "type": "integer",
                    "description": "Estimated time in seconds for the fork to respond. Used for callback ping timing. Defaults to the global callback_ping_interval."
                }
            },
            "required": ["target_agent", "question"]
        }))
}

pub async fn exec(ctx: &ToolContext<'_>, args: &Value) -> ToolResult {
    let Some(target_name) = args.get("target_agent").and_then(|v| v.as_str()) else {
        return ToolResult::Error("Missing 'target_agent' (the name of the agent to ask)".into());
    };
    let Some(question) = args.get("question").and_then(|v| v.as_str()) else {
        return ToolResult::Error("Missing 'question'".into());
    };

    let options: Vec<String> = args
        .get("options")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();

    // Deterministic: unique index enforces active-non-fork title uniqueness.
    let target = match db::get_agent_by_title(ctx.pool, target_name).await {
        Ok(Some(t)) => t,
        Ok(None) => {
            return ToolResult::Error(format!(
                "No active agent named '{}'. Use `search_agents` to see who's available.",
                target_name
            ));
        }
        Err(e) => return ToolResult::Error(format!("DB error looking up target: {}", e)),
    };

    if target.id == ctx.agent_id {
        return ToolResult::Error(
            "Cannot ask yourself — `ask_agent` is for cross-agent queries. \
             If you're trying to think through something, just do it inline."
                .into(),
        );
    }

    if target.status == db::AgentStatus::Terminated {
        return ToolResult::Error(format!(
            "Target agent '{}' is terminated and cannot be asked",
            target_name
        ));
    }

    // Forks are answer-only — ask-a-fork would make ownership chains ambiguous.
    if target.ephemeral_parent_id.is_some() {
        return ToolResult::Error(format!(
            "Target agent '{}' is itself an ephemeral fork — forks are answer-only. \
             Ask their parent ({:?}) instead, or ask a different persistent agent.",
            target_name, target.ephemeral_parent_id
        ));
    }

    // Snapshot taken pre-inflight so a mid-reply fork starts from the last
    // settled turn; not transactional with the insert below, but the race is
    // invisible and acceptable since asks are best-effort.
    let snapshot_rowid = match db::get_pre_inflight_snapshot_rowid(ctx.pool, &target.id).await {
        Ok(r) => r,
        Err(e) => return ToolResult::Error(format!("Failed to read parent snapshot: {}", e)),
    };

    // Fork inherits target's identity verbatim (title/role/workstream/
    // system_prompt/model) so build_system_prompt stays cache-stable; parent_id
    // mirrors target's (not asker's); fork/target link is ephemeral_parent_id.
    let fork = match db::create_ephemeral_agent(
        ctx.pool,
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
    {
        Ok(f) => f,
        Err(e) => return ToolResult::Error(format!("Failed to create ephemeral fork: {}", e)),
    };

    // No unified transaction (db ops take &SqlitePool, not &mut Transaction);
    // mid-setup failure leaves an immortal fork (idle_timeout_secs=0) with
    // partial state, so errors here terminate the fork via lifecycle::terminate.
    let setup_result = setup_fork(ctx, &fork, &target, question, &options, args).await;
    match setup_result {
        Ok((callback, msg)) => {
            emit_and_return(ctx, &fork, &target, &callback, &msg, question, options)
        }
        Err(err_msg) => {
            // Rollback via terminate; cleanup errors are logged, not surfaced.
            if let Err(e) = crate::lifecycle::terminate(
                ctx.pool,
                ctx.events,
                ctx.workspace,
                ctx.interrupt_map,
                &fork.id,
                "ephemeral_setup_failed",
            )
            .await
            {
                tracing::warn!(
                    fork_id = %fork.id,
                    cleanup_error = %e,
                    "Failed to clean up partially-created ephemeral fork after setup error"
                );
            }
            ToolResult::Error(err_msg)
        }
    }
}

/// Post-`create_ephemeral_agent` setup. Returns the callback + queued
/// message, or an error for the caller to propagate (and terminate the fork).
async fn setup_fork(
    ctx: &ToolContext<'_>,
    fork: &db::Agent,
    target: &db::Agent,
    question: &str,
    options: &[String],
    args: &Value,
) -> Result<(db::Callback, db::Message), String> {
    // System marker row (from_label='system') survives the trailing-non-self
    // trim; sorts after inherited rows, before the incoming question.
    let marker = ChatMessage {
        role: ChatRole::System,
        content: MessageContent::from_text(FORK_GUIDANCE),
        options: None,
    };
    db::append_history_message(ctx.pool, &fork.id, &marker, None, Some("system"))
        .await
        .map_err(|e| format!("Failed to insert fork system marker: {}", e))?;

    // Callback asker→fork; resolving it (either way) auto-terminates the fork.
    let expected_wait = args
        .get("expected_wait_secs")
        .and_then(|v| v.as_u64())
        .unwrap_or(ctx.config.callback_ping_interval_secs)
        .max(ctx.config.callback_ping_interval_secs);
    let opts_ref: Option<&[String]> = if options.is_empty() {
        None
    } else {
        Some(options)
    };

    let callback = db::create_callback(
        ctx.pool,
        &MessageSender::Agent(ctx.agent_id.to_string()),
        Some(&fork.id),
        expected_wait,
        None,
        Some(question),
        opts_ref,
        None,
        None,
        None,
    )
    .await
    .map_err(|e| format!("Failed to create callback: {}", e))?;

    db::set_agent_spawn_callback_id(ctx.pool, &fork.id, &callback.id)
        .await
        .map_err(|e| format!("Failed to pin spawn callback: {}", e))?;

    // Queue the question as a CallbackRequest; dispatcher picks it up next tick.
    let sender = MessageSender::Agent(ctx.agent_id.to_string());
    let msg = db::create_message(
        ctx.pool,
        &sender,
        &fork.id,
        MessageType::CallbackRequest,
        db::Urgency::Normal,
        target.workstream.as_deref(),
        question,
        Some(&callback.id),
        None,
    )
    .await
    .map_err(|e| format!("Failed to enqueue question: {}", e))?;

    Ok((callback, msg))
}

/// Emit the four SSE events and return success (split from `exec` so the
/// error branch doesn't need to thread these through).
fn emit_and_return(
    ctx: &ToolContext<'_>,
    fork: &db::Agent,
    target: &db::Agent,
    callback: &db::Callback,
    msg: &db::Message,
    question: &str,
    options: Vec<String>,
) -> ToolResult {
    let sender = MessageSender::Agent(ctx.agent_id.to_string());

    events::emit(
        ctx.events,
        SystemEvent::AgentSpawned {
            id: fork.id.clone(),
            // parent_id inherited from target (not asker) — keeps prompt cache-stable.
            parent_id: fork.parent_id.clone(),
            title: fork.title.clone(),
            role: fork.role.clone(),
            ephemeral_parent_id: fork.ephemeral_parent_id.clone(),
        },
    );
    events::emit(
        ctx.events,
        SystemEvent::CallbackCreated {
            id: callback.id.clone(),
            from: ctx.agent_id.to_string(),
            to: fork.id.clone(),
        },
    );
    events::emit(
        ctx.events,
        SystemEvent::MessageSent {
            id: msg.id.clone(),
            sender: sender.clone(),
            to: fork.id.clone(),
            workstream: target.workstream.clone(),
            msg_type: MessageType::CallbackRequest.as_str().to_string(),
            urgency: "normal".to_string(),
            payload: question.to_string(),
            created_at: msg.created_at,
            attachments: Vec::new(),
        },
    );
    events::emit(
        ctx.events,
        SystemEvent::AgentAskAgent {
            asker_id: ctx.agent_id.to_string(),
            target_id: target.id.clone(),
            fork_id: fork.id.clone(),
            callback_id: callback.id.clone(),
            question: question.to_string(),
            options: options.clone(),
        },
    );

    info!(
        agent_id = %ctx.agent_id,
        target_id = %target.id,
        fork_id = %fork.id,
        callback_id = %callback.id,
        "ask_agent: ephemeral fork created and question dispatched"
    );

    ToolResult::Success(json!({
        "status": "asked",
        "fork_id": fork.id,
        "callback_id": callback.id,
        "note": "Ephemeral fork created from the target with its history. Continue with other work; the answer arrives as a CallbackResponse message. The fork terminates after answering — no follow-up turn."
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Pins description framing (parallelism + zero-target-history) so edits
    /// don't erode routing vs `send_message`.
    #[test]
    fn description_leads_with_parallelism_and_history_untouched() {
        let desc = tool().description.unwrap_or_default();
        assert!(
            desc.contains("parallel"),
            "ask_agent description must surface the parallelism value prop"
        );
        assert!(
            desc.contains("history is untouched"),
            "ask_agent description must surface zero-target-history value prop"
        );
        assert!(
            desc.contains("read-only"),
            "ask_agent description must name the read-only query case"
        );
    }
}
