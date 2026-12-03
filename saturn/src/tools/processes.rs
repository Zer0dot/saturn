//! processes tool: list, stop, keep or unkeep the caller's own leftover
//! background processes. Never resolves another agent's process.
use super::{ToolContext, ToolResult};
use crate::agent_processes::{self, Scope};
use genai::chat::Tool;
use serde_json::{json, Value};

pub fn tool() -> Tool {
    Tool::new("processes")
        .with_description(
            "Your leftover bash background processes. stop kills pids and children; keep \
             exempts them from the idle stop; termination stops all.",
        )
        .with_schema(json!({
            "type": "object",
            "properties": {
                "action": {"type": "string", "enum": ["list", "stop", "keep", "unkeep"]},
                "pids": {"type": "array", "items": {"type": "integer"}}
            },
            "required": ["action"]
        }))
}

fn pids(args: &Value) -> Result<Vec<u32>, String> {
    let list = args
        .get("pids")
        .and_then(Value::as_array)
        .filter(|list| !list.is_empty())
        .ok_or("pids must be a non-empty array of process ids")?;
    list.iter()
        .map(|pid| {
            pid.as_u64()
                .and_then(|pid| u32::try_from(pid).ok())
                .filter(|pid| *pid > 0)
                .ok_or_else(|| format!("invalid pid {pid}"))
        })
        .collect()
}

pub async fn exec(ctx: &ToolContext<'_>, args: &Value) -> ToolResult {
    let action = args.get("action").and_then(Value::as_str).unwrap_or("");
    if action == "list" {
        let processes = agent_processes::list(ctx.pool, ctx.agent_id).await;
        return ToolResult::Success(json!({
            "processes": processes,
            "idle_stop_after_secs": ctx.config.bash.idle_process_reap_secs,
            "supported": agent_processes::supported(),
        }));
    }
    if !matches!(action, "stop" | "keep" | "unkeep") {
        return ToolResult::Error("action must be list, stop, keep or unkeep".into());
    }
    let pids = match pids(args) {
        Ok(pids) => pids,
        Err(error) => return ToolResult::Error(error),
    };
    let owned: Vec<u32> = agent_processes::list(ctx.pool, ctx.agent_id)
        .await
        .iter()
        .map(|p| p.pid)
        .collect();
    let unknown: Vec<u32> = pids
        .iter()
        .copied()
        .filter(|pid| !owned.contains(pid))
        .collect();
    if !unknown.is_empty() {
        return ToolResult::Error(format!(
            "not your live background processes: {unknown:?}; call list first"
        ));
    }
    match action {
        "stop" => {
            let stopped = agent_processes::reap(ctx.pool, ctx.agent_id, Scope::Trees(pids)).await;
            ToolResult::Success(json!({"stopped": stopped}))
        }
        _ => {
            let keep = action == "keep";
            match agent_processes::set_kept(ctx.pool, ctx.agent_id, &pids, keep).await {
                Ok(unknown) if unknown.is_empty() => {
                    ToolResult::Success(json!({"pids": pids, "kept": keep}))
                }
                Ok(unknown) => {
                    ToolResult::Error(format!("processes exited meanwhile: {unknown:?}"))
                }
                Err(error) => ToolResult::Error(format!("could not save kept flags: {error}")),
            }
        }
    }
}
