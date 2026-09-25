//! attach_skill tool — pin a skill into the caller's system-prompt loadout.
//!
//! Attachment controls prompt visibility only; any skill stays invocable by
//! name. A scout fork attaches on its parent's behalf. On the ephemeral
//! deny-list with a scout carve-out.

use super::create_skill::resolve_author;
use super::{ToolContext, ToolResult};
use crate::db::{self, AttachedBy};
use crate::events::{self, SystemEvent};
use genai::chat::Tool;
use serde_json::{json, Value};
use tracing::info;

pub fn tool() -> Tool {
    Tool::new("attach_skill")
        .with_description(
            "Pin a skill into your SKILLS prompt section (your loadout). Attach what you expect \
             to reuse; any skill stays invocable via `use_skill` without attaching. The list \
             renders updated after your next compaction; the skill is usable immediately.",
        )
        .with_schema(json!({
            "type": "object",
            "properties": {
                "name": { "type": "string", "description": "The skill to attach (as shown by `browse_skills`)." }
            },
            "required": ["name"]
        }))
}

pub async fn exec(ctx: &ToolContext<'_>, args: &Value) -> ToolResult {
    if !ctx.skills.enabled {
        return ToolResult::Error("Skill system is disabled on this canvas.".into());
    }
    let Some(name) = args.get("name").and_then(|v| v.as_str()) else {
        return ToolResult::Error("Missing 'name' (the skill to attach).".into());
    };

    match db::get_skill(ctx.pool, name).await {
        Ok(Some(_)) => {}
        Ok(None) => {
            return ToolResult::Error(format!(
                "No skill named '{}'. Use `browse_skills` to see what's available.",
                name
            ));
        }
        Err(e) => return ToolResult::Error(format!("DB error looking up skill: {}", e)),
    }

    let target = resolve_author(ctx.is_skill_scout, ctx.agent_id, ctx.ephemeral_parent_id);
    let attached_by = if ctx.is_skill_scout {
        AttachedBy::Scout
    } else {
        AttachedBy::SelfAttached
    };

    let now = chrono::Utc::now().timestamp();
    let _finalization = if ctx.is_skill_scout {
        crate::interrupt::lock_finalization(ctx.interrupt_map, ctx.agent_id).await
    } else {
        None
    };
    if ctx.is_skill_scout
        && crate::interrupt::terminal_signal_pending(ctx.interrupt_map, ctx.agent_id)
    {
        return ToolResult::Error("Skill scout turn was stopped.".into());
    }
    let attached = if ctx.is_skill_scout {
        match db::scout_attach_skill(ctx.pool, ctx.agent_id, target, name, now).await {
            Ok(Some(changed)) => Ok(changed),
            Ok(None) => return ToolResult::Error("Skill scout run is no longer active.".into()),
            Err(e) => Err(e),
        }
    } else {
        db::attach_skill(ctx.pool, target, name, attached_by, now).await
    };
    match attached {
        Ok(true) => {
            events::emit(
                ctx.events,
                SystemEvent::SkillAttached {
                    agent_id: target.to_string(),
                    skill_name: name.to_string(),
                    attached_by: attached_by.as_str().to_string(),
                },
            );
            info!(agent_id = %target, skill = %name, by = attached_by.as_str(), "attach_skill: attached");
            ToolResult::Success(json!({
                "status": "attached",
                "skill": name,
                "note": "Pinned into the SKILLS prompt section; visible there after the next \
                         compaction. Invocable via `use_skill` right away."
            }))
        }
        Ok(false) => ToolResult::Success(json!({
            "status": "already_attached",
            "skill": name,
        })),
        Err(e) => ToolResult::Error(format!("DB error attaching skill: {}", e)),
    }
}
