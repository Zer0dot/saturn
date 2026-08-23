//! read_skill tool — inspect a skill's full procedure (SKILL.md body,
//! frontmatter, files, owner) before invoking. Read-only; ephemeral-safe.

use super::{ToolContext, ToolResult};
use crate::skills::{self, load::LoadError};
use genai::chat::Tool;
use serde_json::{json, Value};
use std::path::Path;

pub fn tool() -> Tool {
    Tool::new("read_skill")
        .with_description(
            "Show a skill's full procedure: its markdown body, frontmatter, supporting files, and \
             owner. Use before `use_skill` when you want to see exactly what a skill does, or to \
             learn a procedure you'll run inline.",
        )
        .with_schema(json!({
            "type": "object",
            "properties": {
                "name": {
                    "type": "string",
                    "description": "The skill's name (as shown by `browse_skills`)."
                }
            },
            "required": ["name"]
        }))
}

pub async fn exec(ctx: &ToolContext<'_>, args: &Value) -> ToolResult {
    if !ctx.skills.enabled {
        return ToolResult::Error("Skill system is disabled on this canvas.".into());
    }
    let Some(name) = args.get("name").and_then(|v| v.as_str()) else {
        return ToolResult::Error("Missing 'name' (the skill to read).".into());
    };

    let root = Path::new(&ctx.skills.dir);
    let (skill, parsed) = match skills::load::load_parsed(ctx.pool, root, name).await {
        Ok(pair) => pair,
        Err(LoadError::NotFound) => {
            return ToolResult::Error(format!(
                "No skill named '{}'. Use `browse_skills` to see what's available.",
                name
            ));
        }
        Err(LoadError::Db(e)) => {
            return ToolResult::Error(format!("DB error looking up skill: {}", e))
        }
        Err(LoadError::Read(e)) => {
            return ToolResult::Error(format!("Failed to read skill '{}': {}", name, e))
        }
        Err(LoadError::Malformed(e)) => {
            return ToolResult::Error(format!("Skill '{}' is malformed: {}", name, e))
        }
    };

    let files: Vec<Value> = skills::storage::list_supporting_files(root, name)
        .unwrap_or_default()
        .into_iter()
        .map(|(path, size)| json!({ "path": path, "size_bytes": size }))
        .collect();

    let frontmatter = serde_json::to_value(&parsed.frontmatter).unwrap_or(Value::Null);
    let owner =
        super::browse_skills::resolve_owner(ctx, skill.created_by_agent_id.as_deref()).await;

    ToolResult::Success(json!({
        "name": skill.name,
        "description": skill.description,
        "when_to_use": skill.when_to_use,
        // From the parsed file, matching the input gate + body — the DB row
        // can lag an out-of-band SKILL.md edit and teach the wrong contract.
        "argument_hint": parsed.frontmatter.argument_hint,
        "agent_invocable": !skill.disable_model_invocation,
        "effort": skill.effort,
        "body": parsed.body,
        "frontmatter": frontmatter,
        "files": files,
        "owner": owner,
    }))
}
