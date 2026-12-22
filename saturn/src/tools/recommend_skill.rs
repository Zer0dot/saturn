use super::{Args, ToolContext, ToolOut};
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

pub async fn exec(ctx: &ToolContext<'_>, args: &Value) -> ToolOut {
    let parent = ctx
        .ephemeral_parent_id
        .filter(|_| ctx.is_skill_scout && ctx.skills.enabled)
        .ok_or("Only a live Skill Scout may recommend a skill.")?;
    let name = args.opt_str("name").ok_or("Missing skill name.")?;
    let reason = args
        .opt_str("reason")
        .map(str::trim)
        .filter(|s| {
            !s.is_empty()
                && s.len() <= 500
                && s.chars().count() <= 300
                && !s
                    .chars()
                    .any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))
        })
        .ok_or("Give a one-line reason (up to 300 characters / 500 bytes).")?;
    let _guard = crate::interrupt::lock_finalization(ctx.interrupt_map, ctx.agent_id).await;
    if crate::interrupt::terminal_signal_pending(ctx.interrupt_map, ctx.agent_id) {
        return Err("Skill Scout turn was stopped.".into());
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
            Ok(json!({"status":"recommended","name":name}))
        }
        Ok(None) => Err("Skill Scout review is no longer active.".into()),
        Err(sqlx::Error::RowNotFound) => Err(format!("No skill named '{name}'.").into()),
        Err(e) => Err(format!("Could not save recommendation: {e}").into()),
    }
}
