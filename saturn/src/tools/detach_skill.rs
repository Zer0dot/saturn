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
                "name": { "type": "string", "description": "The attached skill to remove from your loadout." },
                "rationale": { "type": "string", "maxLength": 300, "description": "For Skill Scout: one control-free line (at most 300 characters / 500 UTF-8 bytes) explaining why this is stale or irrelevant." }
            },
            "required": ["name"]
        }))
}

pub async fn exec(ctx: &ToolContext<'_>, args: &Value) -> ToolResult {
    if !ctx.skills.enabled {
        return ToolResult::Error("Skill system is disabled on this canvas.".into());
    }
    let Some(name) = args.get("name").and_then(|v| v.as_str()) else {
        return ToolResult::Error("Missing 'name' (the attached skill to detach).".into());
    };

    let target = resolve_author(ctx.is_skill_scout, ctx.agent_id, ctx.ephemeral_parent_id);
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
    let detached = if ctx.is_skill_scout {
        let rationale = args
            .get("rationale")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|value| {
                !value.is_empty()
                    && value.len() <= 500
                    && value.chars().count() <= 300
                    && !value.chars().any(|character| {
                        character.is_control() || matches!(character, '\u{2028}' | '\u{2029}')
                    })
            });
        let Some(rationale) = rationale else {
            return ToolResult::Error(
                "Skill Scout detach needs one control-free rationale line (1–300 characters, at most 500 UTF-8 bytes).".into(),
            );
        };
        match db::scout_detach_skill(
            ctx.pool,
            ctx.agent_id,
            target,
            name,
            rationale,
            now,
            ctx.skills.scout.detach_min_age_secs,
        )
        .await
        {
            Ok(db::ScoutDetachOutcome::Detached) => Ok(true),
            Ok(db::ScoutDetachOutcome::Missing) => Ok(false),
            Ok(db::ScoutDetachOutcome::UserPinned) => {
                return ToolResult::Error(format!(
                    "Skill '{}' was attached by the user; only the user can detach it.",
                    name
                ));
            }
            Ok(db::ScoutDetachOutcome::TooRecent) => {
                return ToolResult::Error(
                    "This attachment is too recent to detach; retain it for a later review.".into(),
                );
            }
            Ok(db::ScoutDetachOutcome::RecentlyUsed) => {
                return ToolResult::Error(
                    "This skill was used recently; retain it for active or near-term work.".into(),
                );
            }
            Ok(db::ScoutDetachOutcome::InvalidRun) => {
                return ToolResult::Error("Skill scout run is no longer active.".into());
            }
            Err(e) => Err(e),
        }
    } else {
        let meta = match db::get_skill_attachment(ctx.pool, target, name).await {
            Ok(Some(meta)) => meta,
            Ok(None) => return ToolResult::Error(format!("Skill '{}' is not attached.", name)),
            Err(e) => return ToolResult::Error(format!("DB error reading attachment: {}", e)),
        };
        if meta.attached_by == AttachedBy::User.as_str() {
            return ToolResult::Error(format!(
                "Skill '{}' was attached by the user; only the user can detach it.",
                name
            ));
        }
        match db::detach_skill_unless_user(ctx.pool, target, name).await {
            Ok(false) => match db::get_skill_attachment(ctx.pool, target, name).await {
                Ok(Some(meta)) if meta.attached_by == AttachedBy::User.as_str() => {
                    return ToolResult::Error(format!(
                        "Skill '{}' was attached by the user; only the user can detach it.",
                        name
                    ));
                }
                Ok(_) => Ok(false),
                Err(error) => Err(error),
            },
            result => result,
        }
    };

    match detached {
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
                "note": "Removed from the SKILLS prompt section; the catalog skill remains."
            }))
        }
        Ok(false) => ToolResult::Error(format!("Skill '{}' is not attached.", name)),
        Err(e) => ToolResult::Error(format!("DB error detaching skill: {}", e)),
    }
}
