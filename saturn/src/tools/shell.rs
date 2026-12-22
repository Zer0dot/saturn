//! Agent-owned handle access. Never resolve another owner's handle, even if known.
use super::{Args, ToolContext, ToolOut};
use genai::chat::Tool;
use serde_json::{json, Value};
use std::time::Duration;

pub fn definitions() -> Vec<Tool> {
    vec![
        Tool::new("shell_read").with_description("Read retained original bytes; default merged. Continue at next_offset. Binary pages use base64. Completion is pushed; do not poll.").with_schema(json!({"type":"object","properties":{"handle":{"type":"string"},"stream":{"type":"string","enum":["stdout","stderr","merged"]},"offset":{"type":"integer","minimum":0},"wait_ms":{"type":"integer","minimum":0,"maximum":20000}},"required":["handle"]})),
        Tool::new("shell_write").with_description("Write owned piped stdin; eof closes it. No PTY.").with_schema(json!({"type":"object","properties":{"handle":{"type":"string"},"input":{"type":"string"},"eof":{"type":"boolean"}},"required":["handle","input"]})),
        Tool::new("shell_kill").with_description("Kill your shell process group and await cleanup.").with_schema(json!({"type":"object","properties":{"handle":{"type":"string"}},"required":["handle"]})),
        Tool::new("shell_list").with_description("List your shell handles. Completion is pushed; do not poll.").with_schema(json!({"type":"object","properties":{}})),
    ]
}

pub async fn exec(ctx: &ToolContext<'_>, name: &str, args: &Value) -> ToolOut {
    let manager = ctx.workspace.shells.manager();
    if name == "shell_list" {
        return Ok(json!({"handles":manager.list(ctx.agent_id).await}));
    }
    let id = args.opt_str("handle").ok_or("Missing handle")?;
    let session = manager.lookup(ctx.agent_id, id).await.ok_or(
        "Unknown shell handle (possibly evicted or runtime restarted); verify effects before retrying",
    )?;
    match name {
        "shell_read" => {
            let wait = args.get("wait_ms").map(Value::as_u64).unwrap_or(Some(0));
            let offset = args.get("offset").map(Value::as_u64).unwrap_or(Some(0));
            let (Some(wait @ 0..=20_000), Some(offset)) = (wait, offset) else {
                return Err("wait_ms must be 0..20000 and offset a nonnegative byte offset".into());
            };
            session.wait(Duration::from_millis(wait)).await;
            let stream = args.opt_str("stream").unwrap_or("merged");
            Ok(session.read(offset, stream).await?)
        }
        "shell_write" => {
            let input = args.opt_str("input").ok_or("Missing input")?;
            session.write(input).await?;
            if args.opt_bool("eof") == Some(true) {
                session.close_stdin().await;
            }
            Ok(session.snapshot())
        }
        "shell_kill" => {
            session.stop().await;
            Ok(session.snapshot())
        }
        _ => Err("Unknown shell operation".into()),
    }
}
