//! delete_skill tool — an agent soft-deletes a skill it owns (or an
//! ownerless one). Same owner gate as `update_skill`. Mutating — on the
//! ephemeral deny-list.
//!
//! Soft-delete: dir moves to `_archived/`, index row drops; operator-recoverable.

use super::{ToolContext, ToolResult};
use crate::db;
use crate::events::{self, SystemEvent};
use crate::skills::load::OwnerGate;
use crate::skills::ownership::Denial;
use crate::skills::{self};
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

    let root = Path::new(&ctx.skills.dir);
    let lock = skills::storage::skill_lock(root, name);
    let _guard = lock.lock().await;

    match skills::load::load_owner_gated(ctx.pool, name, ctx.agent_id, &ctx.skills.canvas_id).await
    {
        OwnerGate::Allowed(_) => {}
        OwnerGate::NotFound => {
            return ToolResult::Error(format!("No skill named '{}'.", name));
        }
        OwnerGate::Denied(Denial::OwnerActive) => {
            return ToolResult::Error(format!(
                "You don't own skill '{}' and its owner is still active. Only the owner can delete \
                 it while they're alive.",
                name
            ));
        }
        OwnerGate::Denied(Denial::OtherCanvas) => {
            return ToolResult::Error(format!(
                "Skill '{name}' belongs to another canvas and can't be deleted here."
            ));
        }
        OwnerGate::LookupDb(e) => {
            return ToolResult::Error(format!("DB error looking up skill: {}", e))
        }
        OwnerGate::OwnershipDb(e) => {
            return ToolResult::Error(format!("DB error checking ownership: {}", e))
        }
    }

    // Disk move BEFORE the index drop so "in the DB ⇒ exists on disk" holds;
    // ghost rows (disk lost out-of-band) have nothing to archive — still drop.
    let archived = match skills::storage::soft_delete_skill_if_present(root, name) {
        Ok(p) => p,
        Err(e) => return ToolResult::Error(format!("Failed to archive skill: {}", e)),
    };
    if let Err(e) = db::delete_skill(ctx.pool, name).await {
        let disk = if archived.is_some() {
            "Skill archived on disk"
        } else {
            "No skill files on disk"
        };
        return ToolResult::Error(format!(
            "{} but index drop failed: {}. An operator may need to reconcile.",
            disk, e
        ));
    }

    events::emit(
        ctx.events,
        SystemEvent::SkillDeleted {
            agent_id: Some(ctx.agent_id.to_string()),
            skill_name: name.to_string(),
        },
    );
    info!(agent_id = %ctx.agent_id, skill = %name, archived = archived.is_some(), "delete_skill: removed");

    ToolResult::Success(json!({ "status": "deleted", "name": name }))
}
