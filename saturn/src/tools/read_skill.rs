//! read_skill tool — a skill's full procedure (SKILL.md body, frontmatter,
//! files, owner) or one of its files, to inspect it or to follow it in the
//! caller's own turn. A persistent agent's body read counts as a use of the
//! skill; ephemeral-safe.

use super::{Args, ToolContext, ToolOut};
use crate::db::{self, Skill};
use crate::skills::{self, invoke::BLOCK_GUIDANCE, load::LoadError, storage};
use genai::chat::Tool;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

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
                },
                "file": {
                    "type": "string",
                    "description": "Return only this supporting file's text: a path from `files`."
                }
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
        .ok_or("Missing 'name' (the skill to read).")?;
    let root = Path::new(&ctx.skills.dir);
    let failed = |error| match error {
        LoadError::NotFound => {
            format!("No skill named '{name}'. Use `browse_skills` to see what's available.")
        }
        LoadError::Db(e) => format!("DB error looking up skill: {e}"),
        LoadError::Read(e) => format!("Failed to read skill '{name}': {e}"),
        LoadError::Malformed(e) => format!("Skill '{name}' is malformed: {e}"),
    };
    let skill = db::get_skill(ctx.pool, name).await;
    let skill = skill.map_err(|e| failed(LoadError::Db(e)))?;
    let skill = skill.ok_or_else(|| failed(LoadError::NotFound))?;
    if let Some(file) = args.opt_str("file") {
        return read_file(ctx, &skill, file).await;
    }
    let parsed = skills::load::read_and_parse(root, name).map_err(failed)?;

    let files: Vec<Value> = storage::list_supporting_files(root, name)
        .unwrap_or_default()
        .into_iter()
        .map(|(path, size)| json!({ "path": path, "size_bytes": size }))
        .collect();

    let frontmatter = serde_json::to_value(&parsed.frontmatter).unwrap_or(Value::Null);
    let owner = super::browse_skills::resolve_owner(ctx, &skill).await;

    let mut shown = json!({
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
    });
    // A user-only skill is shown, but its reader is not told to follow it.
    if !skill.disable_model_invocation {
        shown["note"] = json!(format!(
            "To follow this skill yourself, carry out `body` in your own turn, filling in its \
             `$name` / `$ARGUMENTS` inputs. Open a listed file with `read_skill` and its `file` \
             path. {BLOCK_GUIDANCE}"
        ));
        // Forks can't invoke skills; a skill's own fork is counted at its spawn.
        if ctx.ephemeral_parent_id.is_none() {
            let now = chrono::Utc::now().timestamp();
            if let Err(e) = db::bump_skill_usage(ctx.pool, ctx.agent_id, name, now).await {
                tracing::warn!(skill = %name, error = %e, "skill usage bump failed");
            }
        }
    }
    Ok(shown)
}

/// The text of one of the skill's supporting files, by its listed path.
async fn read_file(ctx: &ToolContext<'_>, skill: &Skill, file: &str) -> ToolOut {
    let name = skill.name.clone();
    if skill.disable_model_invocation {
        return Err(format!(
            "Skill '{name}' is marked user-invocation-only (disable-model-invocation): an agent \
             can't open its files."
        )
        .into());
    }
    let (root, rel) = (PathBuf::from(&ctx.skills.dir), file.to_string());
    let limit = ctx.skills.max_skill_size_bytes;
    let read = tokio::task::spawn_blocking(move || listed_text(&root, &name, &rel, limit));
    let content = read
        .await
        .map_err(|e| format!("Skill file read failed: {e}"))??;
    Ok(json!({ "name": skill.name, "file": file, "content": content }))
}

fn listed_text(root: &Path, name: &str, file: &str, limit: u64) -> Result<String, String> {
    let failed = |e| format!("Failed to read '{file}' of skill '{name}': {e}");
    // The listing holds regular files only and follows no link.
    let files = storage::list_supporting_files(root, name).map_err(failed)?;
    let Some((_, size)) = files.iter().find(|(path, _)| path == file) else {
        return Err(format!(
            "Skill '{name}' has no file '{file}'. Pass a path from `files` as `read_skill` lists it."
        ));
    };
    if *size > limit {
        return Err(format!(
            "'{file}' of skill '{name}' is {size} bytes, over the {limit}-byte limit."
        ));
    }
    let bytes = storage::read_supporting_file(root, name, file).map_err(failed)?;
    match String::from_utf8(bytes) {
        Ok(text) if !text.contains('\0') => Ok(text),
        _ => Err(format!("'{file}' of skill '{name}' is not a text file.")),
    }
}
