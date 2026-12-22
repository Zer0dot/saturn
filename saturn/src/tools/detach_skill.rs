//! detach_skill tool — remove a skill from the caller's prompt loadout.
//!
//! Never deletes the skill; it stays in the canvas catalog and invocable by
//! name. User-made attachments are only removable via the REST surface.
//! Scouts additionally need the attachment unused AND past the residency
//! floor (anti-thrash). On the ephemeral deny-list with a scout carve-out.

use super::create_skill::resolve_author;
use super::{Args, ToolContext, ToolOut};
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

pub async fn exec(ctx: &ToolContext<'_>, args: &Value) -> ToolOut {
    if !ctx.skills.enabled {
        return Err("Skill system is disabled on this canvas.".into());
    }
    let name = args
        .opt_str("name")
        .ok_or("Missing 'name' (the attached skill to detach).")?;
    let user_pinned =
        || format!("Skill '{name}' was attached by the user; only the user can detach it.");
    let is_user = |meta: &db::SkillAttachmentMeta| meta.attached_by == AttachedBy::User.as_str();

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
        return Err("Skill scout turn was stopped.".into());
    }
    let detached = if ctx.is_skill_scout {
        let rationale = args
            .opt_str("rationale")
            .map(str::trim)
            .filter(|value| {
                !value.is_empty()
                    && value.len() <= 500
                    && value.chars().count() <= 300
                    && !value.chars().any(|character| {
                        character.is_control() || matches!(character, '\u{2028}' | '\u{2029}')
                    })
            })
            .ok_or("Skill Scout detach needs one control-free rationale line (1–300 characters, at most 500 UTF-8 bytes).")?;
        let outcome = db::scout_detach_skill(
            ctx.pool,
            ctx.agent_id,
            target,
            name,
            rationale,
            now,
            ctx.skills.scout.detach_min_age_secs,
        )
        .await;
        match outcome {
            Ok(db::ScoutDetachOutcome::Detached) => Ok(true),
            Ok(db::ScoutDetachOutcome::Missing) => Ok(false),
            Ok(db::ScoutDetachOutcome::UserPinned) => return Err(user_pinned().into()),
            Ok(db::ScoutDetachOutcome::TooRecent) => {
                return Err(
                    "This attachment is too recent to detach; retain it for a later review.".into(),
                )
            }
            Ok(db::ScoutDetachOutcome::RecentlyUsed) => {
                return Err(
                    "This skill was used recently; retain it for active or near-term work.".into(),
                )
            }
            Ok(db::ScoutDetachOutcome::InvalidRun) => {
                return Err("Skill scout run is no longer active.".into())
            }
            Err(e) => Err(e),
        }
    } else {
        let meta = db::get_skill_attachment(ctx.pool, target, name)
            .await
            .map_err(|e| format!("DB error reading attachment: {e}"))?
            .ok_or_else(|| format!("Skill '{name}' is not attached."))?;
        if is_user(&meta) {
            return Err(user_pinned().into());
        }
        // A user attachment may have replaced ours since the read above.
        match db::detach_skill_unless_user(ctx.pool, target, name).await {
            Ok(false) => match db::get_skill_attachment(ctx.pool, target, name).await {
                Ok(Some(meta)) if is_user(&meta) => return Err(user_pinned().into()),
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
            Ok(json!({
                "status": "detached",
                "skill": name,
                "note": "Removed from the SKILLS prompt section; the catalog skill remains."
            }))
        }
        Ok(false) => Err(format!("Skill '{name}' is not attached.").into()),
        Err(e) => Err(format!("DB error detaching skill: {e}").into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::dispatch::fixture::Fixture;

    #[tokio::test]
    async fn an_agent_detaches_its_own_skill_but_not_a_user_pinned_one() {
        let f = Fixture::new().await;
        let agent = crate::test_support::agent(&f.pool, "me").await.id;
        for (name, attached_by, expected) in [
            (
                "mine",
                Some(AttachedBy::SelfAttached),
                Ok(json!({
                    "status": "detached",
                    "skill": "mine",
                    "note": "Removed from the SKILLS prompt section; the catalog skill remains."
                })),
            ),
            (
                "absent",
                None,
                Err("Skill 'absent' is not attached.".into()),
            ),
            (
                "pinned",
                Some(AttachedBy::User),
                Err("Skill 'pinned' was attached by the user; only the user can detach it.".into()),
            ),
        ] {
            if let Some(by) = attached_by {
                assert!(db::attach_skill(&f.pool, &agent, name, by, 0)
                    .await
                    .unwrap());
            }
            let mut events = f.events.subscribe();
            let result = f.run(&agent, "detach_skill", json!({"name": name})).await;
            assert_eq!(result, expected);
            let kept = db::get_skill_attachment(&f.pool, &agent, name)
                .await
                .unwrap();
            assert_eq!(kept.is_some(), name == "pinned", "{name}");
            let event = events.try_recv().ok().map(|e| json!(e));
            let detached = json!(SystemEvent::SkillDetached {
                agent_id: agent.clone(),
                skill_name: name.into(),
                detached_by: "self".into(),
            });
            assert_eq!(event, (name == "mine").then_some(detached), "{name}");
        }
    }
}
