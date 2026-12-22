//! attach_skill tool — pin a skill into the caller's system-prompt loadout.
//!
//! Attachment controls prompt visibility only; any skill stays invocable by
//! name. A scout fork attaches on its parent's behalf. On the ephemeral
//! deny-list with a scout carve-out.

use super::create_skill::resolve_author;
use super::{Args, ToolContext, ToolOut};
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

pub async fn exec(ctx: &ToolContext<'_>, args: &Value) -> ToolOut {
    if !ctx.skills.enabled {
        return Err("Skill system is disabled on this canvas.".into());
    }
    let name = args
        .opt_str("name")
        .ok_or("Missing 'name' (the skill to attach).")?;
    let found = db::get_skill(ctx.pool, name)
        .await
        .map_err(|e| format!("DB error looking up skill: {}", e))?;
    if found.is_none() {
        return Err(format!(
            "No skill named '{}'. Use `browse_skills` to see what's available.",
            name
        )
        .into());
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
        return Err("Skill scout turn was stopped.".into());
    }
    let attached = if ctx.is_skill_scout {
        db::scout_attach_skill(ctx.pool, ctx.agent_id, target, name, now)
            .await
            .map_err(|e| format!("DB error attaching skill: {}", e))?
            .ok_or("Skill scout run is no longer active.")?
    } else {
        db::attach_skill(ctx.pool, target, name, attached_by, now)
            .await
            .map_err(|e| format!("DB error attaching skill: {}", e))?
    };
    if !attached {
        return Ok(json!({
            "status": "already_attached",
            "skill": name,
        }));
    }
    events::emit(
        ctx.events,
        SystemEvent::SkillAttached {
            agent_id: target.to_string(),
            skill_name: name.to_string(),
            attached_by: attached_by.as_str().to_string(),
        },
    );
    info!(agent_id = %target, skill = %name, by = attached_by.as_str(), "attach_skill: attached");
    Ok(json!({
        "status": "attached",
        "skill": name,
        "note": "Pinned into the SKILLS prompt section; visible there after the next \
                 compaction. Invocable via `use_skill` right away."
    }))
}
