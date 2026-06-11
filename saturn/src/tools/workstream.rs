//! Workstream tools - enter, exit, and invite to workstreams.

use super::{ToolContext, ToolResult};
use crate::db::{self, AgentStatus, MessageType};
use crate::events::{self, SystemEvent};
use genai::chat::Tool;
use serde_json::{json, Value};
use tracing::info;

// =============================================================================
// Tool Definitions
// =============================================================================

pub fn enter_tool() -> Tool {
    Tool::new("enter_workstream")
        .with_description("Enter a workstream to focus on messages tagged with that workstream ID. While in a workstream, you only see messages tagged with that workstream. Use exit_workstream to leave.")
        .with_schema(json!({
            "type": "object",
            "properties": {
                "workstream_id": {
                    "type": "string",
                    "description": "The workstream ID to enter (any string, often UUID or namespaced like 'agent-id/task-name')"
                }
            },
            "required": ["workstream_id"]
        }))
}

pub fn exit_tool() -> Tool {
    Tool::new("exit_workstream")
        .with_description(
            "Exit the current workstream and return to processing all messages. Must be in a workstream to use this.",
        )
        .with_schema(json!({
            "type": "object",
            "properties": {}
        }))
}

pub fn invite_tool() -> Tool {
    Tool::new("invite_to_workstream")
        .with_description("Invite another agent to join a workstream. Sends a WorkstreamInvite message. The recipient can accept by using enter_workstream with the provided ID.")
        .with_schema(json!({
            "type": "object",
            "properties": {
                "to_agent": {
                    "type": "string",
                    "description": "The agent ID to invite"
                },
                "workstream_id": {
                    "type": "string",
                    "description": "The workstream ID to invite them to"
                },
                "description": {
                    "type": "string",
                    "description": "Description of what this workstream is about"
                }
            },
            "required": ["to_agent", "workstream_id"]
        }))
}

// =============================================================================
// Tool Executors
// =============================================================================

pub async fn exec_enter(ctx: &ToolContext<'_>, args: &Value) -> ToolResult {
    let Some(workstream_id) = args.get("workstream_id").and_then(|v| v.as_str()) else {
        return ToolResult::Error("Missing 'workstream_id'".into());
    };

    // Check if already in a workstream
    match db::get_agent(ctx.pool, ctx.agent_id).await {
        Ok(Some(agent)) if agent.workstream.is_some() => {
            return ToolResult::Error(format!(
                "Already in workstream '{}'. Use exit_workstream first.",
                agent.workstream.unwrap()
            ));
        }
        Ok(None) => return ToolResult::Error("Agent not found".into()),
        Err(e) => return ToolResult::Error(format!("DB error: {}", e)),
        Ok(Some(_)) => {} // Not in workstream, proceed
    }

    // Enter the workstream
    match db::set_agent_workstream(ctx.pool, ctx.agent_id, Some(workstream_id)).await {
        Ok(()) => {
            events::emit(
                ctx.events,
                SystemEvent::AgentWorkstreamEntered {
                    id: ctx.agent_id.to_string(),
                    workstream: workstream_id.to_string(),
                },
            );
            info!(
                agent_id = %ctx.agent_id,
                workstream_id = %workstream_id,
                "Agent entered workstream"
            );
            ToolResult::Success(json!({
                "status": "entered",
                "workstream_id": workstream_id,
                "note": "Now only processing messages tagged with this workstream"
            }))
        }
        Err(e) => ToolResult::Error(format!("DB error: {}", e)),
    }
}

pub async fn exec_exit(ctx: &ToolContext<'_>, _args: &Value) -> ToolResult {
    // Check if in a workstream
    let current_workstream = match db::get_agent(ctx.pool, ctx.agent_id).await {
        Ok(Some(agent)) => agent.workstream,
        Ok(None) => return ToolResult::Error("Agent not found".into()),
        Err(e) => return ToolResult::Error(format!("DB error: {}", e)),
    };

    let Some(ws) = current_workstream else {
        return ToolResult::Error("Not currently in a workstream".into());
    };

    // Exit the workstream
    match db::set_agent_workstream(ctx.pool, ctx.agent_id, None).await {
        Ok(()) => {
            events::emit(
                ctx.events,
                SystemEvent::AgentWorkstreamExited {
                    id: ctx.agent_id.to_string(),
                    workstream: ws.clone(),
                },
            );
            info!(
                agent_id = %ctx.agent_id,
                previous_workstream = %ws,
                "Agent exited workstream"
            );
            ToolResult::Success(json!({
                "status": "exited",
                "previous_workstream": ws,
                "note": "Now processing all messages"
            }))
        }
        Err(e) => ToolResult::Error(format!("DB error: {}", e)),
    }
}

pub async fn exec_invite(ctx: &ToolContext<'_>, args: &Value) -> ToolResult {
    let Some(to_agent) = args.get("to_agent").and_then(|v| v.as_str()) else {
        return ToolResult::Error("Missing 'to_agent'".into());
    };
    let Some(workstream_id) = args.get("workstream_id").and_then(|v| v.as_str()) else {
        return ToolResult::Error("Missing 'workstream_id'".into());
    };
    let description = args.get("description").and_then(|v| v.as_str());

    // Validate recipient exists and is not terminated
    match db::get_agent(ctx.pool, to_agent).await {
        Ok(Some(agent)) if agent.status == AgentStatus::Terminated => {
            return ToolResult::Error(format!("Agent '{}' is terminated", to_agent));
        }
        Ok(None) => {
            return ToolResult::Error(format!("Agent '{}' not found", to_agent));
        }
        Err(e) => return ToolResult::Error(format!("DB error: {}", e)),
        Ok(Some(_)) => {} // Valid recipient
    }

    // Get sender's current workstream for auto-tagging
    let sender_workstream = match db::get_agent(ctx.pool, ctx.agent_id).await {
        Ok(Some(agent)) => agent.workstream,
        Ok(None) => None,
        Err(e) => return ToolResult::Error(format!("DB error: {}", e)),
    };

    // Build structured invite payload
    let payload = json!({
        "type": "workstream_invite",
        "workstream_id": workstream_id,
        "from_agent": ctx.agent_id,
        "description": description
    });

    // Auto-tag with sender's workstream if in one (invite itself can be workstream-scoped)
    let workstream = sender_workstream;

    // Create the WorkstreamInvite message
    let sender = db::MessageSender::Agent(ctx.agent_id.to_string());
    match db::create_message(
        ctx.pool,
        &sender,
        to_agent,
        MessageType::WorkstreamInvite,
        workstream.as_deref(),
        &payload.to_string(),
        None,
        None,
    )
    .await
    {
        Ok(msg) => {
            events::emit(
                ctx.events,
                SystemEvent::MessageSent {
                    id: msg.id.clone(),
                    sender: sender.clone(),
                    to: to_agent.to_string(),
                    msg_type: "workstream_invite".to_string(),
                    payload: msg.payload.clone(),
                    created_at: msg.created_at,
                    workstream: workstream.clone(),
                    attachments: vec![],
                },
            );
            ToolResult::Success(json!({
                "status": "invited",
                "message_id": msg.id,
                "to_agent": to_agent,
                "workstream_id": workstream_id,
                "note": "Recipient can accept by calling enter_workstream with this workstream_id"
            }))
        }
        Err(e) => ToolResult::Error(format!("DB error: {}", e)),
    }
}
