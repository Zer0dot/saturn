//! Workstream tools - enter, exit, and invite to workstreams.

use super::{Args, ToolContext, ToolOut};
use crate::db::{self, AgentStatus, MessageType};
use crate::events::{self, SystemEvent};
use genai::chat::Tool;
use serde_json::{json, Value};
use tracing::info;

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
        .with_schema(json!({"type": "object", "properties": {}}))
}

pub fn invite_tool() -> Tool {
    Tool::new("invite_to_workstream")
        .with_description("Invite another agent to join a workstream. Sends a WorkstreamInvite message. The recipient can accept by using enter_workstream with the provided ID.")
        .with_schema(json!({
            "type": "object",
            "properties": {
                "to_agent": {"type": "string", "description": "The agent ID to invite"},
                "workstream_id": {"type": "string", "description": "The workstream ID to invite them to"},
                "description": {"type": "string", "description": "Description of what this workstream is about"}
            },
            "required": ["to_agent", "workstream_id"]
        }))
}

async fn caller_workstream(ctx: &ToolContext<'_>) -> Result<Option<String>, super::ToolError> {
    let agent = db::get_agent(ctx.pool, ctx.agent_id).await?;
    Ok(agent.ok_or("Agent not found")?.workstream)
}

pub async fn exec_enter(ctx: &ToolContext<'_>, args: &Value) -> ToolOut {
    let workstream_id = args.req_str("workstream_id")?;
    if let Some(current) = caller_workstream(ctx).await? {
        return Err(
            format!("Already in workstream '{current}'. Use exit_workstream first.").into(),
        );
    }
    db::set_agent_workstream(ctx.pool, ctx.agent_id, Some(workstream_id)).await?;
    events::emit(
        ctx.events,
        SystemEvent::AgentWorkstreamEntered {
            id: ctx.agent_id.to_string(),
            workstream: workstream_id.to_string(),
        },
    );
    info!(agent_id = %ctx.agent_id, workstream_id, "Agent entered workstream");
    Ok(json!({
        "status": "entered",
        "workstream_id": workstream_id,
        "note": "Now only processing messages tagged with this workstream"
    }))
}

pub async fn exec_exit(ctx: &ToolContext<'_>, _args: &Value) -> ToolOut {
    let ws = caller_workstream(ctx)
        .await?
        .ok_or("Not currently in a workstream")?;
    db::set_agent_workstream(ctx.pool, ctx.agent_id, None).await?;
    events::emit(
        ctx.events,
        SystemEvent::AgentWorkstreamExited {
            id: ctx.agent_id.to_string(),
            workstream: ws.clone(),
        },
    );
    info!(agent_id = %ctx.agent_id, previous_workstream = %ws, "Agent exited workstream");
    Ok(json!({
        "status": "exited",
        "previous_workstream": ws,
        "note": "Now processing all messages"
    }))
}

pub async fn exec_invite(ctx: &ToolContext<'_>, args: &Value) -> ToolOut {
    let to_agent = args.req_str("to_agent")?;
    let workstream_id = args.req_str("workstream_id")?;
    match db::get_agent(ctx.pool, to_agent).await? {
        None => return Err(format!("Agent '{to_agent}' not found").into()),
        Some(agent) if agent.status == AgentStatus::Terminated => {
            return Err(format!("Agent '{to_agent}' is terminated").into());
        }
        Some(_) => {}
    }
    // The invite itself is tagged with the sender's current workstream.
    let sender_workstream = db::get_agent(ctx.pool, ctx.agent_id)
        .await?
        .and_then(|agent| agent.workstream);
    let payload = json!({
        "type": "workstream_invite",
        "workstream_id": workstream_id,
        "from_agent": ctx.agent_id,
        "description": args.opt_str("description")
    });
    let sender = db::MessageSender::Agent(ctx.agent_id.to_string());
    let msg = db::create_message(
        ctx.pool,
        db::NewMessage {
            msg_type: MessageType::WorkstreamInvite,
            workstream: sender_workstream.as_deref(),
            ..db::NewMessage::new(&sender, to_agent, &payload.to_string())
        },
    )
    .await?;
    events::emit_message_sent(ctx.events, &msg);
    Ok(json!({
        "status": "invited",
        "message_id": msg.id,
        "to_agent": to_agent,
        "workstream_id": workstream_id,
        "note": "Recipient can accept by calling enter_workstream with this workstream_id"
    }))
}

#[cfg(test)]
mod tests {
    use crate::db;
    use crate::test_support;
    use crate::tools::test_rig::{err, ok, Rig};
    use serde_json::{json, Value};

    #[tokio::test]
    async fn enter_invite_and_exit_round_trip() {
        let rig = Rig::empty().await;
        let alice = test_support::agent(&rig.pool, "alice").await.id;
        let bob = test_support::agent(&rig.pool, "bob").await.id;
        let gone = test_support::agent(&rig.pool, "gone").await.id;
        db::force_terminate_agent(&rig.pool, &gone).await.unwrap();
        let mut rx = rig.events.subscribe();
        let mut next_event = || serde_json::to_value(rx.try_recv().unwrap()).unwrap();
        let run = |tool, args| rig.run(&alice, tool, args);
        let current = || async {
            let agent = db::get_agent(&rig.pool, &alice).await.unwrap().unwrap();
            agent.workstream
        };

        let outside = err(run("exit_workstream", json!({})).await);
        assert_eq!(outside, "Not currently in a workstream");

        let out = ok(run("enter_workstream", json!({"workstream_id": "ws-1"})).await);
        assert_eq!(out["status"], "entered");
        assert_eq!(out["workstream_id"], "ws-1");
        assert_eq!(current().await.as_deref(), Some("ws-1"));
        assert_eq!(
            next_event(),
            json!({"type": "agent_workstream_entered", "id": alice, "workstream": "ws-1"})
        );
        let again = err(run("enter_workstream", json!({"workstream_id": "ws-2"})).await);
        assert_eq!(
            again,
            "Already in workstream 'ws-1'. Use exit_workstream first."
        );
        assert_eq!(current().await.as_deref(), Some("ws-1"));

        for (to, expected) in [
            ("nobody", "Agent 'nobody' not found".to_string()),
            (gone.as_str(), format!("Agent '{gone}' is terminated")),
        ] {
            let args = json!({"to_agent": to, "workstream_id": "ws-2"});
            assert_eq!(err(run("invite_to_workstream", args).await), expected);
        }
        let args = json!({"to_agent": bob, "workstream_id": "ws-2", "description": "why"});
        let out = ok(run("invite_to_workstream", args).await);
        assert_eq!(out["status"], "invited");
        assert_eq!(out["to_agent"], bob);
        assert_eq!(out["workstream_id"], "ws-2");
        let message = db::get_next_message(&rig.pool, &bob, None).await;
        let message = message.unwrap().unwrap();
        assert_eq!(out["message_id"], message.id);
        assert_eq!(message.msg_type, db::MessageType::WorkstreamInvite);
        assert_eq!(message.workstream.as_deref(), Some("ws-1"));
        assert_eq!(
            serde_json::from_str::<Value>(&message.payload).unwrap(),
            json!({
                "type": "workstream_invite", "workstream_id": "ws-2",
                "from_agent": alice, "description": "why",
            })
        );
        let sent = next_event();
        assert_eq!(sent["type"], "message_sent");
        assert_eq!(sent["id"], message.id);

        let out = ok(run("exit_workstream", json!({})).await);
        assert_eq!(out["status"], "exited");
        assert_eq!(out["previous_workstream"], "ws-1");
        assert_eq!(current().await, None);
        assert_eq!(
            next_event(),
            json!({"type": "agent_workstream_exited", "id": alice, "workstream": "ws-1"})
        );
    }
}
