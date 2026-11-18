//! create_skill tool — an agent authors a reusable procedural skill.
//!
//! Writes a Claude-format SKILL.md (+ files) under `config.skills.dir/<name>/`,
//! attributed to the caller; never exposes disable-model-invocation/user-invocable
//! (operator-only). Exact-name collision errors; near-dupe description (Jaccard
//! ≥0.5) warns, overridable with `force: true`. On the ephemeral deny-list.

use super::skill_body::{resolve_body, select_body_source};
use super::{ToolContext, ToolResult};
use crate::db::{self, Skill};
use crate::events::{self, SystemEvent};
use crate::skills::load::SupportingFileError;
use crate::skills::{self, similarity};
use genai::chat::Tool;
use serde_json::{json, Value};
use std::path::Path;
use tracing::info;

/// Trigram-Jaccard threshold above which a skill is flagged near-duplicate.
const SIMILARITY_THRESHOLD: f64 = 0.5;

/// Resolves the skill's owner: a scout fork attributes to its parent (falls
/// back to the caller if none); non-scout callers own what they create.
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

fn supporting_file_error(error: SupportingFileError) -> String {
    match error {
        SupportingFileError::MissingFields => {
            "Each entry in 'files' needs string 'path' and 'content'.".into()
        }
        SupportingFileError::Validation(error) => error.to_string(),
        SupportingFileError::Write { path, source } => {
            format!("Failed to write file '{path}': {source}")
        }
    }
}

pub fn tool() -> Tool {
    Tool::new("create_skill")
        .with_description(
            "Author a reusable procedural skill other agents (and you) can invoke with \
             `use_skill`. Supply exactly one body source: inline markdown in `body`, or a UTF-8 \
             file in `body_file` (relative to your private workspace; absolute paths are limited \
             to that workspace and the shared canvas-skills tree). Set `strip_yaml_frontmatter` \
             to remove a leading YAML block from the selected source. `description` + \
             `when_to_use` drive discovery. Optional `files` adds supporting markdown the body can \
             reference. Exact-name collisions are rejected (use `update_skill`); a near-duplicate \
             description returns a warning you can override with `force: true`.",
        )
        .with_schema(json!({
            "type": "object",
            "properties": {
                "name": { "type": "string", "description": "Skill identifier: lowercase kebab-case, ≤64 chars (e.g. `release-notes`). This is what `use_skill` takes." },
                "description": { "type": "string", "description": "One-line summary of what the skill does. Injected into every agent's prompt for discovery. ≤1024 chars, no angle brackets." },
                "body": { "type": "string", "description": "Inline procedure markdown. Mutually exclusive with `body_file`; exactly one is required." },
                "body_file": { "type": "string", "description": "UTF-8 procedure file, at most 1 MiB. Relative paths resolve in your private workspace; contained absolute workspace paths and shared canvas-skills paths are accepted. Mutually exclusive with `body`." },
                "strip_yaml_frontmatter": { "type": "boolean", "description": "Strip one leading YAML frontmatter block from the selected body source without re-serializing it. Default false." },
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
            "required": ["name", "description"]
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
    let (body_source, strip_yaml_frontmatter) = match select_body_source(args, true) {
        Ok(selected) => selected,
        Err(e) => return ToolResult::Error(e),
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

    // Frontmatter: normal skills only (no disable_model_invocation/user_invocable).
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

    let body = match resolve_body(
        body_source,
        strip_yaml_frontmatter,
        ctx.workspace_dir,
        ctx.shared_dir,
        ctx.config.bash.user.as_deref(),
    )
    .await
    {
        Ok(Some(body)) => body,
        Ok(None) => unreachable!("create_skill requires a body source"),
        Err(e) => return ToolResult::Error(e),
    };

    let root = Path::new(&ctx.skills.dir);
    if let Err(e) = skills::storage::ensure_root(root) {
        return ToolResult::Error(format!("Failed to initialize skills storage: {}", e));
    }

    let lock = skills::storage::skill_lock(root, name);
    let _guard = lock.lock().await;

    let author = resolve_author(ctx.is_skill_scout, ctx.agent_id, ctx.ephemeral_parent_id);

    let now = chrono::Utc::now().timestamp();
    let sidecar = skills::models::SaturnSidecar {
        created_by_agent_id: Some(author.to_string()),
        created_at: now,
        updated_at: now,
        ..Default::default()
    };

    // Validate and measure the complete serialized directory before publishing it.
    let files = match args.get("files").and_then(|v| v.as_array()) {
        Some(files) => {
            match skills::load::parse_supporting_files(files, &ctx.skills.allowed_file_extensions) {
                Ok(files) => files,
                Err(error) => return ToolResult::Error(supporting_file_error(error)),
            }
        }
        None => Vec::new(),
    };
    let skill_md = match skills::storage::render_skill_md(&fm, &body) {
        Ok(skill_md) => skill_md,
        Err(error) => return ToolResult::Error(format!("Failed to serialize skill: {error}")),
    };
    let sidecar_yaml = match serde_norway::to_string(&sidecar) {
        Ok(sidecar_yaml) => sidecar_yaml,
        Err(error) => return ToolResult::Error(format!("Failed to serialize skill: {error}")),
    };
    let file_replacements: Vec<_> = files.iter().map(|file| (file.path, file.content)).collect();
    match skills::storage::skill_total_size_after_update(
        root,
        name,
        &skill_md,
        &sidecar_yaml,
        &file_replacements,
    ) {
        Ok(total) if total > ctx.skills.max_skill_size_bytes => {
            return ToolResult::Error(format!(
                "Skill exceeds the {}-byte size cap ({} bytes).",
                ctx.skills.max_skill_size_bytes, total
            ));
        }
        Ok(_) => {}
        Err(error) => return ToolResult::Error(format!("Failed to measure skill size: {error}")),
    }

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
    if ctx.is_skill_scout {
        match db::scout_is_live(ctx.pool, ctx.agent_id, author).await {
            Ok(true) => {}
            Ok(false) => return ToolResult::Error("Skill scout run is no longer active.".into()),
            Err(e) => return ToolResult::Error(format!("DB error checking scout: {e}")),
        }
    }
    // Claim the catalog name first: it is unique across every canvas sharing
    // the user store, so the loser must not touch the shared skills dir.
    let row: Skill = skills::index::skill_row_from_parts(name, &fm, &sidecar, name, now);
    let canvas = ctx.skills.canvas_id.as_str();
    match db::claim_skill(ctx.pool, &row, canvas).await {
        Ok(true) => {}
        Ok(false) => {
            return ToolResult::Error(format!(
                "A skill named '{name}' already exists (skill name already exists). Use \
                 `update_skill` to change it (if you own it or its owner is gone)."
            ));
        }
        Err(error) => return ToolResult::Error(format!("Failed to index skill: {error}")),
    }
    if let Err(error) = skills::storage::write_new_skill_atomically(
        root,
        name,
        &skill_md,
        &sidecar_yaml,
        &file_replacements,
    ) {
        return ToolResult::Error(
            release_claim(
                ctx.pool,
                &row,
                canvas,
                format!("Failed to write skill: {error}"),
            )
            .await,
        );
    }

    let indexed = if ctx.is_skill_scout {
        db::scout_index_skill(ctx.pool, ctx.agent_id, author, &row, true)
            .await
            .and_then(|result| result.ok_or(sqlx::Error::RowNotFound))
    } else {
        Ok(false)
    };
    let attached_in_commit = match indexed {
        Ok(attached) => attached,
        Err(error) => {
            let rollback = skills::storage::remove_new_skill(root, name);
            let message = release_claim(
                ctx.pool,
                &row,
                canvas,
                format!("Failed to index skill: {error}"),
            )
            .await;
            return ToolResult::Error(match rollback {
                Ok(()) => message,
                Err(rollback) => format!(
                    "{message}; additionally failed to remove unpublished skill: {rollback}"
                ),
            });
        }
    };

    events::emit(
        ctx.events,
        SystemEvent::SkillCreated {
            agent_id: Some(author.to_string()),
            skill_name: name.to_string(),
        },
    );

    // Auto-attach to the author (parent, for scouts): a freshly-authored
    // skill belongs in its creator's loadout. Best-effort — the skill stands
    // without the attachment.
    let attached_by = if ctx.is_skill_scout {
        crate::db::AttachedBy::Scout
    } else {
        crate::db::AttachedBy::SelfAttached
    };
    let attach_result = if ctx.is_skill_scout {
        Ok(attached_in_commit)
    } else {
        db::attach_skill(ctx.pool, author, name, attached_by, now).await
    };
    let attached = matches!(&attach_result, Ok(true));
    match attach_result {
        Ok(true) => events::emit(
            ctx.events,
            SystemEvent::SkillAttached {
                agent_id: author.to_string(),
                skill_name: name.to_string(),
                attached_by: attached_by.as_str().to_string(),
            },
        ),
        Ok(false) => {}
        Err(e) => {
            tracing::warn!(author = %author, skill = %name, error = %e, "create_skill: auto-attach failed")
        }
    }
    info!(agent_id = %ctx.agent_id, author = %author, skill = %name, "create_skill: authored");

    ToolResult::Success(json!({
        "attached": attached,
        "status": "created",
        "name": name,
        "note": if attached { "Skill authored, indexed, and attached to your loadout." } else { "Skill authored and indexed; auto-attachment did not complete." }
    }))
}

/// Gives a claimed catalog name back after the create failed; returns the
/// error to report, extended if the release itself failed.
async fn release_claim(pool: &db::SqlitePool, row: &Skill, canvas: &str, error: String) -> String {
    match db::release_skill_claim(pool, row, canvas).await {
        Ok(()) => error,
        Err(release) => format!("{error}; additionally failed to release its name: {release}"),
    }
}

#[cfg(test)]
mod tests {
    use super::resolve_author;

    #[test]
    fn scout_attributes_to_parent_not_the_fork() {
        assert_eq!(resolve_author(true, "scout-fork", Some("parent")), "parent");
        assert_eq!(resolve_author(true, "scout-fork", None), "scout-fork");
        assert_eq!(resolve_author(false, "agent", Some("whatever")), "agent");
    }
}
