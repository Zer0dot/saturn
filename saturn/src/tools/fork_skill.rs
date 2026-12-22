//! fork_skill tool — copy a skill under a new name the caller owns, then
//! attach the copy to the caller's loadout. The source and its attachments
//! are untouched. Mutating — on the ephemeral deny-list.

use super::{Args, ToolContext, ToolOut};
use crate::db::{self, AttachedBy};
use crate::events::{self, SystemEvent};
use crate::skills::fork::{self, ForkError, ForkRequest};
use genai::chat::Tool;
use serde_json::{json, Value};
use std::path::Path;
use tracing::info;

pub fn tool() -> Tool {
    Tool::new("fork_skill")
        .with_description(
            "Copy a skill and its supporting files under a new name you own, attached to your \
             loadout. Use it to adapt a skill you can't edit.",
        )
        .with_schema(json!({
            "type": "object",
            "properties": {
                "source": { "type": "string", "description": "The skill to copy (as shown by `browse_skills`)." },
                "name": { "type": "string", "description": "Name for the copy: lowercase kebab-case, ≤64 chars." }
            },
            "required": ["source", "name"]
        }))
}

pub async fn exec(ctx: &ToolContext<'_>, args: &Value) -> ToolOut {
    if !ctx.skills.enabled {
        return Err("Skill system is disabled on this canvas.".into());
    }
    let source = args
        .opt_str("source")
        .ok_or("Missing 'source' (the skill to copy).")?;
    let name = args
        .opt_str("name")
        .ok_or("Missing 'name' (the copy's name).")?;

    let request = ForkRequest {
        source,
        name,
        owner: Some(ctx.agent_id),
        canvas_id: &ctx.skills.canvas_id,
        allowed_extensions: &ctx.skills.allowed_file_extensions,
        max_size_bytes: ctx.skills.max_skill_size_bytes,
    };
    if let Err(error) = fork::fork_skill(ctx.pool, Path::new(&ctx.skills.dir), &request).await {
        return Err(match error {
            ForkError::SourceNotFound(_) => {
                format!("No skill named '{source}'. Use `browse_skills` to see what's available.")
            }
            ForkError::NameTaken(_) => {
                format!("A skill named '{name}' already exists. Choose another name.")
            }
            error => format!("Failed to fork skill: {error}"),
        }
        .into());
    }
    events::emit(
        ctx.events,
        SystemEvent::SkillCreated {
            agent_id: Some(ctx.agent_id.to_string()),
            skill_name: name.to_string(),
        },
    );

    // Best-effort, as for `create_skill`: the copy stands without it.
    let now = chrono::Utc::now().timestamp();
    let attached = match db::attach_skill(
        ctx.pool,
        ctx.agent_id,
        name,
        AttachedBy::SelfAttached,
        now,
    )
    .await
    {
        Ok(true) => {
            events::emit(
                ctx.events,
                SystemEvent::SkillAttached {
                    agent_id: ctx.agent_id.to_string(),
                    skill_name: name.to_string(),
                    attached_by: AttachedBy::SelfAttached.as_str().to_string(),
                },
            );
            true
        }
        Ok(false) => false,
        Err(e) => {
            tracing::warn!(agent_id = %ctx.agent_id, skill = %name, error = %e, "fork_skill: auto-attach failed");
            false
        }
    };
    info!(agent_id = %ctx.agent_id, source = %source, skill = %name, "fork_skill: forked");

    Ok(json!({
        "status": "forked",
        "name": name,
        "source": source,
        "attached": attached,
        "note": if attached { "Skill copied and attached to your loadout. Change it with `update_skill`." } else { "Skill copied; auto-attachment did not complete." }
    }))
}
