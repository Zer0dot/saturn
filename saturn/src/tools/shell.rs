//! Agent-owned handle access. Never resolve another owner's handle, even if known.
use super::{ToolContext, ToolResult};
use genai::chat::Tool;
use serde_json::{json, Value};
use std::time::Duration;

pub fn definitions() -> Vec<Tool> {
    vec![
        Tool::new("shell_read").with_description("Read owned output by byte offset, with bounded wait. Completion is pushed; do not poll.").with_schema(json!({"type":"object","properties":{"handle":{"type":"string"},"offset":{"type":"integer","minimum":0},"wait_ms":{"type":"integer","minimum":0,"maximum":20000}},"required":["handle"]})),
        Tool::new("shell_write").with_description("Write owned piped stdin; eof closes it. No PTY.").with_schema(json!({"type":"object","properties":{"handle":{"type":"string"},"input":{"type":"string"},"eof":{"type":"boolean"}},"required":["handle","input"]})),
        Tool::new("shell_kill").with_description("Kill your shell process group and await cleanup.").with_schema(json!({"type":"object","properties":{"handle":{"type":"string"}},"required":["handle"]})),
        Tool::new("shell_list").with_description("List your shell handles. Completion is pushed; do not poll.").with_schema(json!({"type":"object","properties":{}})),
    ]
}

pub async fn exec(ctx: &ToolContext<'_>, name: &str, args: &Value) -> ToolResult {
    let manager = ctx.workspace.shells.manager();
    if name == "shell_list" {
        return ToolResult::Success(json!({"handles":manager.list(ctx.agent_id).await}));
    }
    let Some(id) = args.get("handle").and_then(Value::as_str) else {
        return ToolResult::Error("Missing handle".into());
    };
    let Some(session) = manager.lookup(ctx.agent_id, id).await else {
        return ToolResult::Error("Unknown shell handle".into());
    };
    let result = match name {
        "shell_read" => {
            let wait = args.get("wait_ms").map(Value::as_u64).unwrap_or(Some(0));
            let offset = args.get("offset").map(Value::as_u64).unwrap_or(Some(0));
            match (wait, offset) {
                (Some(wait @ 0..=20_000), Some(offset)) => {
                    session.wait(Duration::from_millis(wait)).await;
                    session.read(offset).await
                }
                _ => Err("wait_ms must be 0..20000 and offset a nonnegative byte offset".into()),
            }
        }
        "shell_write" => match args.get("input").and_then(Value::as_str) {
            Some(input) => match session.write(input).await {
                Ok(()) => {
                    if args.get("eof").and_then(Value::as_bool) == Some(true) {
                        session.close_stdin().await;
                    }
                    Ok(session.snapshot())
                }
                Err(e) => Err(e),
            },
            None => Err("Missing input".into()),
        },
        "shell_kill" => {
            session.stop().await;
            Ok(session.snapshot())
        }
        _ => Err("Unknown shell operation".into()),
    };
    match result {
        Ok(value) => ToolResult::Success(serde_json::from_str(&value).expect("shell JSON")),
        Err(error) => ToolResult::Error(error),
    }
}
