//! detach_skill tool — remove a skill from the caller's prompt loadout.
//!
//! Never deletes the skill; it stays in the canvas catalog and invocable by
//! name. User-made attachments are only removable via the REST surface.
//! Scouts additionally need the attachment unused AND past the residency
//! floor (anti-thrash). On the ephemeral deny-list with a scout carve-out.

use super::create_skill::resolve_author;
use super::{ToolContext, ToolResult};
use crate::db::{self, AttachedBy};
use crate::events::{self, SystemEvent};
use genai::chat::Tool;
use serde_json::{json, Value};
use tracing::info;

pub fn tool() -> Tool {
    Tool::new("detach_skill")
        .with_description(
            "Remove a skill from your loadout (SKILLS prompt section). The skill itself is \
             untouched — still in the canvas catalog and invocable by name. Detach what sits \
             unused in your prompt. Renders after your next compaction; user-made attachments \
             can't be detached this way.",
        )
        .with_schema(json!({
            "type": "object",
            "properties": {
                "name": { "type": "string", "description": "The attached skill to remove from your loadout." }
            },
            "required": ["name"]
        }))
}

/// Scout detach guard: refuse used attachments and ones younger than the
/// residency floor, so consecutive scout runs can't flip a skill on and off.
fn scout_detach_conflict(
    meta: &db::SkillAttachmentMeta,
    now: i64,
    min_age_secs: u64,
) -> Option<String> {
    if meta.use_count > 0 {
        return Some(format!(
            "This attachment has been used {} time(s) — a scout only detaches never-used skills.",
            meta.use_count
        ));
    }
    if now.saturating_sub(meta.attached_at) < min_age_secs as i64 {
        return Some(
            "This attachment is too recent to detach (residency floor); leave it for a later \
             review."
                .into(),
        );
    }
    None
}

pub async fn exec(ctx: &ToolContext<'_>, args: &Value) -> ToolResult {
    if !ctx.skills.enabled {
        return ToolResult::Error("Skill system is disabled on this canvas.".into());
    }
    let Some(name) = args.get("name").and_then(|v| v.as_str()) else {
        return ToolResult::Error("Missing 'name' (the attached skill to detach).".into());
    };

    let target = resolve_author(ctx.is_skill_scout, ctx.agent_id, ctx.ephemeral_parent_id);

    let meta = match db::get_skill_attachment(ctx.pool, target, name).await {
        Ok(Some(m)) => m,
        Ok(None) => {
            return ToolResult::Error(format!(
                "Skill '{}' is not attached — nothing to detach.",
                name
            ));
        }
        Err(e) => return ToolResult::Error(format!("DB error reading attachment: {}", e)),
    };

    if meta.attached_by == AttachedBy::User.as_str() {
        return ToolResult::Error(format!(
            "Skill '{}' was attached by the user; only the user can detach it.",
            name
        ));
    }

    let now = chrono::Utc::now().timestamp();
    if ctx.is_skill_scout {
        if let Some(conflict) =
            scout_detach_conflict(&meta, now, ctx.skills.scout.detach_min_age_secs)
        {
            return ToolResult::Error(conflict);
        }
    }

    match db::detach_skill(ctx.pool, target, name).await {
        Ok(true) => {
            let detached_by = if ctx.is_skill_scout { "scout" } else { "self" };
            events::emit(
                ctx.events,
                SystemEvent::SkillDetached {
                    agent_id: target.to_string(),
                    skill_name: name.to_string(),
                    detached_by: detached_by.to_string(),
                },
            );
            info!(agent_id = %target, skill = %name, by = detached_by, "detach_skill: detached");
            ToolResult::Success(json!({
                "status": "detached",
                "skill": name,
                "note": "Removed from the SKILLS prompt section (after next compaction). The \
                         skill remains in the canvas catalog and invocable by name."
            }))
        }
        Ok(false) => ToolResult::Error(format!(
            "Skill '{}' is not attached — nothing to detach.",
            name
        )),
        Err(e) => ToolResult::Error(format!("DB error detaching skill: {}", e)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meta(attached_by: &str, attached_at: i64, use_count: i64) -> db::SkillAttachmentMeta {
        db::SkillAttachmentMeta {
            attached_at,
            attached_by: attached_by.into(),
            last_used_at: None,
            use_count,
        }
    }

    #[test]
    fn scout_guard_refuses_used_and_young_attachments() {
        let now = 100_000;
        // Used → refused regardless of age.
        assert!(scout_detach_conflict(&meta("scout", 0, 3), now, 3600).is_some());
        // Young → refused even when unused.
        assert!(scout_detach_conflict(&meta("scout", now - 10, 0), now, 3600).is_some());
        // Old + unused → allowed.
        assert!(scout_detach_conflict(&meta("scout", now - 4000, 0), now, 3600).is_none());
    }
}
