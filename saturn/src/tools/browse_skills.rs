//! browse_skills tool — discover skills available on the canvas.
//!
//! Read-only, so it stays available to ephemeral forks. Fuzzy substring match
//! across name + description + when_to_use; empty/absent query returns all.
//! Surfaces owner info (id + title + status) so an agent can message a skill's
//! owner to propose changes — there's no dedicated request-change tool; the
//! social path is a plain `send_message` to the owner (system-prompt guidance).

use super::{ToolContext, ToolResult};
use crate::db::{self, Skill};
use genai::chat::Tool;
use serde_json::{json, Value};

pub fn tool() -> Tool {
    Tool::new("browse_skills")
        .with_description(
            "List or search the procedural skills available on this canvas. Optional `query` \
             fuzzy-matches name + description. Returns each skill's name, description, owner, and \
             whether it's agent-invocable. Invoke a match with `use_skill`; inspect its full \
             procedure first with `read_skill`.",
        )
        .with_schema(json!({
            "type": "object",
            "properties": {
                "query": {
                    "type": "string",
                    "description": "Optional case-insensitive substring to filter by (matched against name, description, and when_to_use). Omit to list all skills."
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
        .map(|s| s.to_ascii_lowercase());

    let skills = match db::list_skills(ctx.pool).await {
        Ok(s) => s,
        Err(e) => return ToolResult::Error(format!("DB error listing skills: {}", e)),
    };

    let matched: Vec<&Skill> = skills
        .iter()
        .filter(|s| match &query {
            None => true,
            Some(q) => {
                s.name.to_ascii_lowercase().contains(q)
                    || s.description.to_ascii_lowercase().contains(q)
                    || s.when_to_use
                        .as_deref()
                        .map(|w| w.to_ascii_lowercase().contains(q))
                        .unwrap_or(false)
            }
        })
        .collect();

    let mut out = Vec::with_capacity(matched.len());
    for s in matched {
        out.push(json!({
            "name": s.name,
            "description": s.description,
            "when_to_use": s.when_to_use,
            "argument_hint": s.argument_hint,
            "agent_invocable": !s.disable_model_invocation,
            "owner": resolve_owner(ctx, s.created_by_agent_id.as_deref()).await,
        }));
    }

    ToolResult::Success(json!({ "skills": out, "count": out.len() }))
}

/// Resolve a skill owner's id → {id, title, status}. `None` when the skill has
/// no recorded owner (operator-imported) or the owner row vanished. N+1 over a
/// browse result is acceptable at current skill counts.
pub(super) async fn resolve_owner(ctx: &ToolContext<'_>, owner_id: Option<&str>) -> Value {
    let Some(id) = owner_id else {
        return Value::Null;
    };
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
