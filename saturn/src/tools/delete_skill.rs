//! delete_skill tool — an agent soft-deletes a skill it owns (or an ownerless
//! one). Same owner gate as `update_skill` (orphan-rule A decay). Mutating, so
//! it's on the ephemeral deny-list.
//!
//! Soft-delete: the directory moves to `_archived/` and the index row drops —
//! recoverable by an operator, not gone for good.

use super::{ToolContext, ToolResult};
use crate::db;
use crate::events::{self, SystemEvent};
use crate::skills::{self, ownership};
use genai::chat::Tool;
use serde_json::{json, Value};
use std::path::Path;
use tracing::info;

pub fn tool() -> Tool {
    Tool::new("delete_skill")
        .with_description(
            "Soft-delete a skill (moves it to an archive; an operator can restore it). You must \
             own the skill — unless its owner is terminated or it was operator-imported, in which \
             case any agent may delete it.",
        )
        .with_schema(json!({
            "type": "object",
            "properties": {
                "name": { "type": "string", "description": "The skill to delete." }
            },
            "required": ["name"]
        }))
}

pub async fn exec(ctx: &ToolContext<'_>, args: &Value) -> ToolResult {
    if !ctx.skills.enabled {
        return ToolResult::Error("Skill system is disabled on this canvas.".into());
    }
    let Some(name) = args.get("name").and_then(|v| v.as_str()) else {
        return ToolResult::Error("Missing 'name' (the skill to delete).".into());
    };

    let existing = match db::get_skill(ctx.pool, name).await {
        Ok(Some(s)) => s,
        Ok(None) => {
            return ToolResult::Error(format!("No skill named '{}'.", name));
        }
        Err(e) => return ToolResult::Error(format!("DB error looking up skill: {}", e)),
    };

    match ownership::can_edit(ctx.pool, &existing, ctx.agent_id).await {
        Ok(true) => {}
        Ok(false) => {
            return ToolResult::Error(format!(
                "You don't own skill '{}' and its owner is still active. Only the owner can delete \
                 it while they're alive.",
                name
            ));
        }
        Err(e) => return ToolResult::Error(format!("DB error checking ownership: {}", e)),
    }

    // Disk move BEFORE the index drop so "in the DB ⇒ exists on disk" holds.
    let root = Path::new(&ctx.skills.dir);
    if let Err(e) = skills::storage::soft_delete_skill(root, name) {
        return ToolResult::Error(format!("Failed to archive skill: {}", e));
    }
    if let Err(e) = db::delete_skill(ctx.pool, name).await {
        return ToolResult::Error(format!(
            "Skill archived on disk but index drop failed: {}. An operator may need to reconcile.",
            e
        ));
    }

    events::emit(
        ctx.events,
        SystemEvent::SkillDeleted {
            agent_id: Some(ctx.agent_id.to_string()),
            skill_name: name.to_string(),
        },
    );
    info!(agent_id = %ctx.agent_id, skill = %name, "delete_skill: archived");

    ToolResult::Success(json!({ "status": "deleted", "name": name }))
}
