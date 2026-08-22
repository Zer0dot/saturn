//! update_skill tool — an agent revises a skill it owns (or an ownerless one).
//!
//! Owner-gated via [`crate::skills::ownership::can_edit`]: caller must be creator,
//! unless owner is terminated/gone or the skill was operator-imported (orphan-rule A).
//! Mutating, so on the ephemeral deny-list. Pass only fields to change — absent ones
//! keep their value; `files` adds/overwrites only (use REST per-file DELETE to remove).

use super::{ToolContext, ToolResult};
use crate::db;
use crate::events::{self, SystemEvent};
use crate::skills::load::{LoadError, OwnerGate, SupportingFileError};
use crate::skills::{self};
use genai::chat::Tool;
use serde_json::{json, Value};
use std::path::Path;
use tracing::info;

pub fn tool() -> Tool {
    Tool::new("update_skill")
        .with_description(
            "Revise an existing skill's body, metadata, or supporting files. You must own the \
             skill (be its creator) — unless its owner is terminated or it was operator-imported, \
             in which case any agent may edit it. Pass only the fields you want to change; omitted \
             fields keep their current value. To propose a change to a skill whose owner is still \
             active, send the owner a message instead (see `browse_skills`).",
        )
        .with_schema(json!({
            "type": "object",
            "properties": {
                "name": { "type": "string", "description": "The skill to update." },
                "description": { "type": "string", "description": "New one-line description." },
                "body": { "type": "string", "description": "New procedure markdown (replaces the whole body)." },
                "when_to_use": { "type": "string", "description": "New when-to-use text." },
                "allowed_tools": { "type": "array", "items": { "type": "string" }, "description": "Replace the advisory tools list." },
                "argument_hint": { "type": "string", "description": "New argument hint." },
                "effort": { "type": "string", "description": "New effort tier hint (low|medium|high|xhigh|max)." },
                "model": { "type": "string", "description": "New execution-fork model override." },
                "files": {
                    "type": "array",
                    "description": "Supporting files to add or overwrite. Each is plain text.",
                    "items": {
                        "type": "object",
                        "properties": {
                            "path": { "type": "string" },
                            "content": { "type": "string" }
                        },
                        "required": ["path", "content"]
                    }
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
        return ToolResult::Error("Missing 'name' (the skill to update).".into());
    };

    // A scout edits on its parent's behalf; ownership resolves as the parent.
    let actor = super::create_skill::resolve_author(
        ctx.is_skill_scout,
        ctx.agent_id,
        ctx.ephemeral_parent_id,
    );
    let existing = match skills::load::load_owner_gated(ctx.pool, name, actor).await {
        OwnerGate::Allowed(s) => *s,
        OwnerGate::NotFound => {
            return ToolResult::Error(format!(
                "No skill named '{}'. Use `browse_skills` to see what's available.",
                name
            ));
        }
        OwnerGate::Denied => {
            return ToolResult::Error(format!(
                "You don't own skill '{}' and its owner is still active. To request a change, send \
                 the owner a message (see `browse_skills` for the owner).",
                name
            ));
        }
        OwnerGate::LookupDb(e) => {
            return ToolResult::Error(format!("DB error looking up skill: {}", e))
        }
        OwnerGate::OwnershipDb(e) => {
            return ToolResult::Error(format!("DB error checking ownership: {}", e))
        }
    };

    let root = Path::new(&ctx.skills.dir);
    let mut parsed = match skills::load::read_and_parse(root, name) {
        Ok(p) => p,
        Err(LoadError::Read(e)) => {
            return ToolResult::Error(format!("Failed to read skill: {}", e))
        }
        Err(LoadError::Malformed(e)) => {
            return ToolResult::Error(format!("Existing skill is malformed: {}", e))
        }
        Err(LoadError::NotFound | LoadError::Db(_)) => unreachable!("read_and_parse is disk-only"),
    };

    if let Some(v) = args.get("description").and_then(|v| v.as_str()) {
        parsed.frontmatter.description = Some(v.to_string());
    }
    if let Some(v) = args.get("when_to_use").and_then(|v| v.as_str()) {
        parsed.frontmatter.when_to_use = Some(v.to_string());
    }
    if let Some(v) = args.get("argument_hint").and_then(|v| v.as_str()) {
        parsed.frontmatter.argument_hint = Some(v.to_string());
    }
    if let Some(v) = args.get("effort").and_then(|v| v.as_str()) {
        parsed.frontmatter.effort = Some(v.to_string());
    }
    if let Some(v) = args.get("model").and_then(|v| v.as_str()) {
        parsed.frontmatter.model = Some(v.to_string());
    }
    if let Some(tools) = args.get("allowed_tools").and_then(|v| v.as_array()) {
        let list: Vec<serde_norway::Value> = tools
            .iter()
            .filter_map(|t| {
                t.as_str()
                    .map(|s| serde_norway::Value::String(s.to_string()))
            })
            .collect();
        parsed.frontmatter.allowed_tools = if list.is_empty() {
            None
        } else {
            Some(serde_norway::Value::Sequence(list))
        };
    }
    if let Some(v) = args.get("body").and_then(|v| v.as_str()) {
        parsed.body = v.to_string();
    }

    if let Err(e) = skills::validate::validate_frontmatter(&parsed.frontmatter, Some(name)) {
        return ToolResult::Error(e.to_string());
    }

    // Preserve attribution; bump updated_at.
    let now = chrono::Utc::now().timestamp();
    let mut sidecar = skills::storage::read_sidecar(root, name)
        .ok()
        .flatten()
        .unwrap_or(skills::models::SaturnSidecar {
            created_by_agent_id: existing.created_by_agent_id.clone(),
            created_at: existing.created_at,
            updated_at: existing.updated_at,
        });
    sidecar.updated_at = now;

    if let Err(e) = skills::storage::write_skill(
        root,
        name,
        &parsed.frontmatter,
        &parsed.body,
        &sidecar,
        true,
    ) {
        return ToolResult::Error(format!("Failed to write skill: {}", e));
    }

    // Overwrite-in-place; no rollback on mid-loop failure (unlike create). Index
    // may lag disk till reindex -- disk is the source of truth.
    if let Some(files) = args.get("files").and_then(|v| v.as_array()) {
        if let Err(e) = skills::load::write_supporting_files(
            root,
            name,
            files,
            &ctx.skills.allowed_file_extensions,
        ) {
            return ToolResult::Error(match e {
                SupportingFileError::MissingFields => {
                    "Each entry in 'files' needs string 'path' and 'content'.".into()
                }
                SupportingFileError::Validation(e) => e.to_string(),
                SupportingFileError::Write { path, source } => {
                    format!("Failed to write file '{}': {}", path, source)
                }
            });
        }
    }

    match skills::storage::skill_total_size(root, name) {
        Ok(total) if total > ctx.skills.max_skill_size_bytes => {
            return ToolResult::Error(format!(
                "Skill exceeds the {}-byte size cap ({} bytes).",
                ctx.skills.max_skill_size_bytes, total
            ));
        }
        Ok(_) => {}
        Err(e) => return ToolResult::Error(format!("Failed to measure skill size: {}", e)),
    }

    let row = skills::index::skill_row_from_parts(name, &parsed.frontmatter, &sidecar, name, now);
    if let Err(e) = db::upsert_skill(ctx.pool, &row).await {
        return ToolResult::Error(format!("Failed to re-index skill: {}", e));
    }

    events::emit(
        ctx.events,
        SystemEvent::SkillUpdated {
            agent_id: Some(actor.to_string()),
            skill_name: name.to_string(),
        },
    );
    info!(agent_id = %ctx.agent_id, actor = %actor, skill = %name, "update_skill: revised");

    ToolResult::Success(json!({ "status": "updated", "name": name }))
}
