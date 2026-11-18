//! browse_skills tool — discover skills available on the canvas.
//!
//! Read-only (stays available to ephemeral forks). Ranked by
//! `skill_search`: exact name, substring, then bounded similarity; empty
//! query returns all alphabetically. Surfaces owner
//! info so change requests go via plain `send_message` — no dedicated tool.

use super::skill_search::{self, MatchKind, SearchFields};
use super::{ToolContext, ToolResult};
use crate::db::{self, Skill};
use genai::chat::Tool;
use serde_json::{json, Value};

pub fn tool() -> Tool {
    Tool::new("browse_skills")
        .with_description(
            "List or search canvas procedural skills. Optional `query` ranks exact matches \
             above similar wording (see `match`). Returns each skill's name, description, owner, \
             whether it's agent-invocable, and whether it's `attached` to your loadout. Invoke a \
             match with `use_skill`; inspect its full procedure first with `read_skill`; pin it \
             into your prompt with `attach_skill`.",
        )
        .with_schema(json!({
            "type": "object",
            "properties": {
                "query": {
                    "type": "string",
                    "description": "Optional search words (name, description, when_to_use). Omit to list all."
                }
            }
        }))
}

pub async fn exec(ctx: &ToolContext<'_>, args: &Value) -> ToolResult {
    if !ctx.skills.enabled {
        return ToolResult::Error("Skill system is disabled on this canvas.".into());
    }
    let query = args
        .get("query")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|q| !q.is_empty());

    let skills = match db::list_skills(ctx.pool).await {
        Ok(s) => s,
        Err(e) => return ToolResult::Error(format!("DB error listing skills: {}", e)),
    };

    // Caller's loadout (fork reads through its parent) for the `attached` flag.
    let loadout_owner = ctx.ephemeral_parent_id.unwrap_or(ctx.agent_id);
    let attached_names: std::collections::HashSet<String> =
        match db::list_attached_skills(ctx.pool, loadout_owner).await {
            Ok(rows) => rows.into_iter().map(|a| a.skill.name).collect(),
            Err(e) => return ToolResult::Error(format!("DB error listing attachments: {}", e)),
        };

    let mut matched: Vec<_> = skills
        .iter()
        .filter_map(|s| match query {
            None => Some((s, None)),
            Some(q) => skill_search::score(
                q,
                &SearchFields {
                    name: &s.name,
                    description: &s.description,
                    when_to_use: s.when_to_use.as_deref(),
                },
            )
            .map(|h| (s, Some(h))),
        })
        .collect();
    if query.is_some() {
        matched.sort_by(|(a, ah), (b, bh)| {
            skill_search::order((&a.name, ah.unwrap()), (&b.name, bh.unwrap()))
        });
        // Similar hits sort last; cap only them.
        let lexical = matched
            .iter()
            .filter(|(_, h)| h.is_some_and(|h| h.kind != MatchKind::Similar))
            .count();
        matched.truncate(lexical + skill_search::MAX_SIMILAR);
    }

    let mut out = Vec::with_capacity(matched.len());
    for (s, hit) in matched {
        out.push(json!({
            "match": hit.map(|h| h.kind.as_str()),
            "name": s.name,
            "description": s.description,
            "when_to_use": s.when_to_use,
            "argument_hint": s.argument_hint,
            "agent_invocable": !s.disable_model_invocation,
            "attached": attached_names.contains(&s.name),
            "last_used_at": s.last_used_at,
            "owner": resolve_owner(ctx, s).await,
        }));
    }

    ToolResult::Success(json!({ "skills": out, "count": out.len() }))
}

/// Resolve a skill's owner → {id, title, status}; Null when unowned. An
/// owner on another canvas can't be reached from here, so its id is withheld.
/// N+1 over a browse result is acceptable at current skill counts.
pub(super) async fn resolve_owner(ctx: &ToolContext<'_>, skill: &Skill) -> Value {
    let Some(id) = skill.created_by_agent_id.as_deref() else {
        return Value::Null;
    };
    if let Ok(Some(canvas)) = db::skill_canvas(ctx.pool, &skill.name).await {
        if canvas != ctx.skills.canvas_id {
            let status = match db::canvas_registered(ctx.pool, &canvas).await {
                Ok(false) => "terminated",
                _ => "other_canvas",
            };
            return json!({ "id": Value::Null, "title": Value::Null, "status": status });
        }
    }
    match db::get_agent(ctx.pool, id).await {
        Ok(Some(a)) => json!({
            "id": a.id,
            "title": a.title,
            "status": a.status.as_str(),
        }),
        // Owner row gone but attribution survives — surface the id alone.
        _ => json!({ "id": id, "title": Value::Null, "status": "unknown" }),
    }
}
