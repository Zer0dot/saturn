//! create_skill tool — an agent authors a reusable procedural skill.
//!
//! Writes a Claude-format SKILL.md (+ optional supporting files) under
//! `config.skills.dir/<name>/`, attributes it to the calling agent, and indexes
//! it. Authors **normal** skills only: it deliberately does NOT expose
//! `disable-model-invocation` / `user-invocable` (operators set those via
//! `PUT /skills`) — agent-authored skills are always agent- and user-invocable.
//!
//! Duplicate guards:
//!   - exact name collision → hard error (point at `update_skill`);
//!   - description trigram-Jaccard ≥ 0.5 vs any existing skill → a non-fatal
//!     warning listing the close matches; the agent re-invokes with
//!     `force: true` to author anyway.
//!
//! State-mutating, so it's on the ephemeral deny-list (a skill-execution fork
//! can't author skills — only the persistent agent does).

use super::{ToolContext, ToolResult};
use crate::db::{self, Skill};
use crate::events::{self, SystemEvent};
use crate::skills::{self, similarity};
use genai::chat::{ChatMessage, ChatRole, MessageContent, Tool};
use serde_json::{json, Value};
use std::path::Path;
use tracing::info;

/// Description-similarity warning threshold (trigram-Jaccard). Above this, an
/// existing skill is close enough that the agent should confirm with `force`.
const SIMILARITY_THRESHOLD: f64 = 0.5;

/// The agent a created skill is attributed to. A skill-scout fork authors on
/// its PARENT's behalf — attribute to the parent (a live, accountable agent),
/// not the ephemeral scout that's about to terminate. Falls back to the caller
/// if a scout somehow has no parent. Non-scout callers own what they create.
pub(crate) fn resolve_author<'a>(
    is_skill_scout: bool,
    agent_id: &'a str,
    ephemeral_parent_id: Option<&'a str>,
) -> &'a str {
    if is_skill_scout {
        ephemeral_parent_id.unwrap_or(agent_id)
    } else {
        agent_id
    }
}

pub fn tool() -> Tool {
    Tool::new("create_skill")
        .with_description(
            "Author a reusable procedural skill other agents (and you) can invoke with \
             `use_skill`. Write it when you'll do a non-trivial task again — capture the \
             procedure as a skill instead of re-deriving it. `body` is the markdown procedure \
             (Claude Skills format); `description` + `when_to_use` drive discovery. Optional \
             `files` adds supporting markdown the body can reference (e.g. `see reference.md`); \
             they're staged into the fork's workspace at invocation. Exact-name collisions are \
             rejected (use `update_skill`); a near-duplicate description returns a warning you can \
             override with `force: true`.",
        )
        .with_schema(json!({
            "type": "object",
            "properties": {
                "name": { "type": "string", "description": "Skill identifier: lowercase kebab-case, ≤64 chars (e.g. `release-notes`). This is what `use_skill` takes." },
                "description": { "type": "string", "description": "One-line summary of what the skill does. Injected into every agent's prompt for discovery. ≤1024 chars, no angle brackets." },
                "body": { "type": "string", "description": "The procedure, as markdown. Use `$name` / `$ARGUMENTS` placeholders for inputs. Reference supporting files by relative path." },
                "when_to_use": { "type": "string", "description": "Optional: when an agent should reach for this skill. Combined with description ≤1536 chars." },
                "allowed_tools": { "type": "array", "items": { "type": "string" }, "description": "Optional advisory list of tools the skill expects to use." },
                "argument_hint": { "type": "string", "description": "Optional: human-readable hint about expected inputs, surfaced in `browse_skills`." },
                "effort": { "type": "string", "description": "Optional: low|medium|high|xhigh|max — maps to a model tier for the execution fork." },
                "model": { "type": "string", "description": "Optional: override the execution fork's model (alias or tier). Otherwise inherits the caller's." },
                "files": {
                    "type": "array",
                    "description": "Optional supporting files written alongside SKILL.md. Each is plain text (markdown/text/json/yaml per the canvas allowlist).",
                    "items": {
                        "type": "object",
                        "properties": {
                            "path": { "type": "string", "description": "Relative path within the skill dir (e.g. `reference.md`, `examples/note.md`). No `..` or absolute paths." },
                            "content": { "type": "string", "description": "The file's text content." }
                        },
                        "required": ["path", "content"]
                    }
                },
                "force": { "type": "boolean", "description": "Set true to author despite a near-duplicate-description warning." }
            },
            "required": ["name", "description", "body"]
        }))
}

pub async fn exec(ctx: &ToolContext<'_>, args: &Value) -> ToolResult {
    if !ctx.skills.enabled {
        return ToolResult::Error("Skill system is disabled on this canvas.".into());
    }

    let Some(name) = args.get("name").and_then(|v| v.as_str()) else {
        return ToolResult::Error("Missing 'name' (the skill identifier).".into());
    };
    let Some(description) = args.get("description").and_then(|v| v.as_str()) else {
        return ToolResult::Error("Missing 'description'.".into());
    };
    let Some(body) = args.get("body").and_then(|v| v.as_str()) else {
        return ToolResult::Error("Missing 'body' (the procedure markdown).".into());
    };
    let when_to_use = args.get("when_to_use").and_then(|v| v.as_str());
    let argument_hint = args.get("argument_hint").and_then(|v| v.as_str());
    let effort = args.get("effort").and_then(|v| v.as_str());
    let model = args.get("model").and_then(|v| v.as_str());
    let force = args.get("force").and_then(|v| v.as_bool()).unwrap_or(false);
    let allowed_tools: Vec<String> = args
        .get("allowed_tools")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|t| t.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();

    if let Err(e) = skills::validate::validate_skill_name(name) {
        return ToolResult::Error(e.to_string());
    }

    // Build + validate the frontmatter (normal skills only — no
    // disable_model_invocation / user_invocable).
    let mut fm = skills::models::Frontmatter {
        name: Some(name.to_string()),
        description: Some(description.to_string()),
        when_to_use: when_to_use.map(String::from),
        argument_hint: argument_hint.map(String::from),
        model: model.map(String::from),
        effort: effort.map(String::from),
        ..Default::default()
    };
    if !allowed_tools.is_empty() {
        fm.allowed_tools = Some(serde_norway::Value::Sequence(
            allowed_tools
                .iter()
                .map(|t| serde_norway::Value::String(t.clone()))
                .collect(),
        ));
    }
    if let Err(e) = skills::validate::validate_frontmatter(&fm, Some(name)) {
        return ToolResult::Error(e.to_string());
    }

    // Exact-name collision → hard error.
    match db::get_skill(ctx.pool, name).await {
        Ok(Some(_)) => {
            return ToolResult::Error(format!(
                "A skill named '{}' already exists. Use `update_skill` to change it (if you own it \
                 or its owner is gone).",
                name
            ));
        }
        Ok(None) => {}
        Err(e) => return ToolResult::Error(format!("DB error checking for collision: {}", e)),
    }

    // Description similarity guard (unless force).
    if !force {
        match db::list_skills(ctx.pool).await {
            Ok(existing) => {
                let new_grams = similarity::trigrams(description);
                let mut matches: Vec<Value> = Vec::new();
                for s in &existing {
                    let score =
                        similarity::jaccard_sets(&new_grams, &similarity::trigrams(&s.description));
                    if score >= SIMILARITY_THRESHOLD {
                        matches.push(json!({
                            "name": s.name,
                            "description": s.description,
                            "similarity": (score * 100.0).round() / 100.0,
                        }));
                    }
                }
                if !matches.is_empty() {
                    return ToolResult::Success(json!({
                        "status": "not_created",
                        "warning": "similar_skill_exists",
                        "matches": matches,
                        "note": "One or more existing skills have a very similar description. \
                                 Invoke a match with `use_skill` if it already covers your need, \
                                 or re-call `create_skill` with `force: true` to author anyway."
                    }));
                }
            }
            Err(e) => return ToolResult::Error(format!("DB error during similarity check: {}", e)),
        }
    }

    let root = Path::new(&ctx.skills.dir);
    if let Err(e) = skills::storage::ensure_root(root) {
        return ToolResult::Error(format!("Failed to initialize skills storage: {}", e));
    }

    let author = resolve_author(ctx.is_skill_scout, ctx.agent_id, ctx.ephemeral_parent_id);

    let now = chrono::Utc::now().timestamp();
    let sidecar = skills::models::SaturnSidecar {
        created_by_agent_id: Some(author.to_string()),
        created_at: now,
        updated_at: now,
    };

    if let Err(e) = skills::storage::write_skill(root, name, &fm, body, &sidecar, false) {
        return ToolResult::Error(format!("Failed to write skill: {}", e));
    }

    // Supporting files — validate path + extension, then write. Roll back the
    // whole skill on any failure so a half-written skill never indexes.
    if let Some(files) = args.get("files").and_then(|v| v.as_array()) {
        for f in files {
            let path = f.get("path").and_then(|v| v.as_str());
            let content = f.get("content").and_then(|v| v.as_str());
            let (Some(path), Some(content)) = (path, content) else {
                let _ = skills::storage::soft_delete_skill(root, name);
                return ToolResult::Error(
                    "Each entry in 'files' needs string 'path' and 'content'.".into(),
                );
            };
            if let Err(e) = skills::validate::validate_file_path(path) {
                let _ = skills::storage::soft_delete_skill(root, name);
                return ToolResult::Error(e.to_string());
            }
            if let Err(e) =
                skills::validate::validate_file_extension(path, &ctx.skills.allowed_file_extensions)
            {
                let _ = skills::storage::soft_delete_skill(root, name);
                return ToolResult::Error(e.to_string());
            }
            if let Err(e) =
                skills::storage::write_supporting_file(root, name, path, content.as_bytes())
            {
                let _ = skills::storage::soft_delete_skill(root, name);
                return ToolResult::Error(format!("Failed to write file '{}': {}", path, e));
            }
        }
    }

    // Size cap — safeguard, same ceiling the REST surface enforces.
    match skills::storage::skill_total_size(root, name) {
        Ok(total) if total > ctx.skills.max_skill_size_bytes => {
            let _ = skills::storage::soft_delete_skill(root, name);
            return ToolResult::Error(format!(
                "Skill exceeds the {}-byte size cap ({} bytes).",
                ctx.skills.max_skill_size_bytes, total
            ));
        }
        Ok(_) => {}
        Err(e) => {
            let _ = skills::storage::soft_delete_skill(root, name);
            return ToolResult::Error(format!("Failed to measure skill size: {}", e));
        }
    }

    let row: Skill = skills::index::skill_row_from_parts(name, &fm, &sidecar, name, now);
    if let Err(e) = db::upsert_skill(ctx.pool, &row).await {
        let _ = skills::storage::soft_delete_skill(root, name);
        return ToolResult::Error(format!("Failed to index skill: {}", e));
    }

    events::emit(
        ctx.events,
        SystemEvent::SkillCreated {
            agent_id: Some(author.to_string()),
            skill_name: name.to_string(),
        },
    );

    // Scout-authored: drop a one-line notice into the parent's history so it
    // (and the operator, via the SSE event) knows the library grew, without
    // having to poll. Best-effort — a failed notice doesn't unwind the skill.
    if ctx.is_skill_scout {
        if let Some(parent) = ctx.ephemeral_parent_id {
            let note = format!(
                "Your skill scout created a new skill: `{}` — {}. Refine or remove it with \
                 update_skill / delete_skill.",
                name, description
            );
            let msg = ChatMessage {
                role: ChatRole::System,
                content: MessageContent::from_text(note),
                options: None,
            };
            if let Err(e) =
                db::append_history_message(ctx.pool, parent, &msg, None, Some("system")).await
            {
                tracing::warn!(parent = %parent, skill = %name, error = %e, "scout skill-created parent notice failed");
            }
        }
    }
    info!(agent_id = %ctx.agent_id, author = %author, skill = %name, "create_skill: authored");

    ToolResult::Success(json!({
        "status": "created",
        "name": name,
        "note": "Skill authored and indexed. Other agents see it in their SKILLS section and can \
                 invoke it with `use_skill`."
    }))
}

#[cfg(test)]
mod tests {
    use super::resolve_author;

    #[test]
    fn scout_attributes_to_parent_not_the_fork() {
        // A scout fork authors on the parent's behalf → parent owns the skill.
        assert_eq!(resolve_author(true, "scout-fork", Some("parent")), "parent");
        // Defensive: a scout with no parent falls back to itself.
        assert_eq!(resolve_author(true, "scout-fork", None), "scout-fork");
        // A normal caller owns what it creates, parent field ignored.
        assert_eq!(resolve_author(false, "agent", Some("whatever")), "agent");
    }
}
