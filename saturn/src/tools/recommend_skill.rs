use super::{ToolContext, ToolResult};
use crate::{
    db,
    events::{self, SystemEvent},
};
use genai::chat::Tool;
use serde_json::{json, Value};

pub fn tool() -> Tool {
    Tool::new("recommend_skill")
        .with_description("Skill Scout: suggest a catalog skill for this task without attaching it or waking the agent.")
        .with_schema(json!({
            "type": "object",
            "properties": {
                "name": {"type":"string", "description":"Catalog skill name"},
                "reason": {"type":"string", "maxLength":300, "description":"Why it fits the current task (one line)."}
            },
            "required": ["name", "reason"]
        }))
}

pub async fn exec(ctx: &ToolContext<'_>, args: &Value) -> ToolResult {
    let Some(parent) = ctx
        .ephemeral_parent_id
        .filter(|_| ctx.is_skill_scout && ctx.skills.enabled)
    else {
        return ToolResult::Error("Only a live Skill Scout may recommend a skill.".into());
    };
    let Some(name) = args.get("name").and_then(Value::as_str) else {
        return ToolResult::Error("Missing skill name.".into());
    };
    let Some(reason) = args
        .get("reason")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| {
            !s.is_empty()
                && s.len() <= 500
                && s.chars().count() <= 300
                && !s
                    .chars()
                    .any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))
        })
    else {
        return ToolResult::Error(
            "Give a one-line reason (up to 300 characters / 500 bytes).".into(),
        );
    };
    let _guard = crate::interrupt::lock_finalization(ctx.interrupt_map, ctx.agent_id).await;
    if crate::interrupt::terminal_signal_pending(ctx.interrupt_map, ctx.agent_id) {
        return ToolResult::Error("Skill Scout turn was stopped.".into());
    }
    match db::scout_recommend_skill(ctx.pool, ctx.agent_id, parent, name, reason).await {
        Ok(Some((message, row))) => {
            if let Some(entry) = events::history_entry_json(&message, "system", &row) {
                events::emit(
                    ctx.events,
                    SystemEvent::AgentHistoryUpdated {
                        agent_id: parent.into(),
                        entry,
                    },
                );
            }
            ToolResult::Success(json!({"status":"recommended","name":name}))
        }
        Ok(None) => ToolResult::Error("Skill Scout review is no longer active.".into()),
        Err(sqlx::Error::RowNotFound) => ToolResult::Error(format!("No skill named '{name}'.")),
        Err(e) => ToolResult::Error(format!("Could not save recommendation: {e}")),
    }
}
