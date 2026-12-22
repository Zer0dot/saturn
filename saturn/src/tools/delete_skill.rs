//! delete_skill tool — an agent soft-deletes a skill it owns (or an
//! ownerless one). Same owner gate as `update_skill`. Mutating — on the
//! ephemeral deny-list.
//!
//! Soft-delete: dir moves to `_archived/`, index row drops; operator-recoverable.

use super::{Args, ToolContext, ToolOut};
use crate::db;
use crate::events::{self, SystemEvent};
use crate::skills;
use crate::skills::load::OwnerGate;
use crate::skills::ownership::Denial;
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

pub async fn exec(ctx: &ToolContext<'_>, args: &Value) -> ToolOut {
    if !ctx.skills.enabled {
        return Err("Skill system is disabled on this canvas.".into());
    }
    let name = args
        .opt_str("name")
        .ok_or("Missing 'name' (the skill to delete).")?;

    let root = Path::new(&ctx.skills.dir);
    let lock = skills::storage::skill_lock(root, name);
    let _guard = lock.lock().await;

    let canvas = &ctx.skills.canvas_id;
    let gate = skills::load::load_owner_gated(ctx.pool, name, ctx.agent_id, canvas).await;
    match gate {
        OwnerGate::Allowed(_) => {}
        OwnerGate::NotFound => return Err(format!("No skill named '{}'.", name).into()),
        OwnerGate::Denied(Denial::OwnerActive) => {
            return Err(format!(
                "You don't own skill '{}' and its owner is still active. Only the owner can \
                 delete it while they're alive.",
                name
            )
            .into())
        }
        OwnerGate::Denied(Denial::OtherCanvas) => {
            return Err(format!(
                "Skill '{name}' belongs to another canvas and can't be deleted here."
            )
            .into())
        }
        OwnerGate::LookupDb(e) => return Err(format!("DB error looking up skill: {}", e).into()),
        OwnerGate::OwnershipDb(e) => {
            return Err(format!("DB error checking ownership: {}", e).into())
        }
    }

    // Disk move BEFORE the index drop so "in the DB ⇒ exists on disk" holds;
    // ghost rows (disk lost out-of-band) have nothing to archive — still drop.
    let archived = skills::storage::soft_delete_skill_if_present(root, name)
        .map_err(|e| format!("Failed to archive skill: {}", e))?;
    if let Err(e) = db::delete_skill(ctx.pool, name).await {
        let disk = if archived.is_some() {
            "Skill archived on disk"
        } else {
            "No skill files on disk"
        };
        return Err(format!(
            "{} but index drop failed: {}. An operator may need to reconcile.",
            disk, e
        )
        .into());
    }

    events::emit(
        ctx.events,
        SystemEvent::SkillDeleted {
            agent_id: Some(ctx.agent_id.to_string()),
            skill_name: name.to_string(),
        },
    );
    info!(agent_id = %ctx.agent_id, skill = %name, archived = archived.is_some(), "delete_skill: removed");
    Ok(json!({ "status": "deleted", "name": name }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{agent, pool};
    use crate::tools::test_rig::Rig;

    #[tokio::test]
    async fn a_live_owners_skill_survives_another_agents_delete() {
        let pool = pool().await;
        let (owner, other) = (agent(&pool, "Owner").await, agent(&pool, "Other").await);
        let skills = tempfile::tempdir().unwrap();
        let mut rig = Rig::new(&pool);
        rig.config.skills.dir = skills.path().to_str().unwrap().into();
        let args = json!({"name": "guide", "description": "A guide", "body": "steps"});
        rig.run(&owner.id, "create_skill", &args).await.unwrap();

        let args = json!({"name": "guide"});
        let refused = rig.run(&other.id, "delete_skill", &args).await;
        assert_eq!(
            refused.unwrap_err().0,
            "You don't own skill 'guide' and its owner is still active. Only the owner can \
             delete it while they're alive."
        );
        assert!(db::get_skill(&pool, "guide").await.unwrap().is_some());
        assert!(skills.path().join("guide/SKILL.md").exists());

        rig.run(&owner.id, "delete_skill", &args).await.unwrap();
        assert!(db::get_skill(&pool, "guide").await.unwrap().is_none());
        assert!(!skills.path().join("guide").exists());
    }
}
