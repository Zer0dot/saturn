//! create_skill tool — an agent authors a reusable procedural skill.
//!
//! Writes a Claude-format SKILL.md (+ files) under `config.skills.dir/<name>/`,
//! attributed to the caller; never exposes disable-model-invocation/user-invocable
//! (operator-only). Exact-name collision errors; near-dupe description (Jaccard
//! ≥0.5) warns, overridable with `force: true`. On the ephemeral deny-list.

use super::skill_body::{resolve_body, select_body_source};
use super::{Args, ToolContext, ToolOut};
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

pub(super) fn supporting_file_error(error: SupportingFileError) -> String {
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

pub async fn exec(ctx: &ToolContext<'_>, args: &Value) -> ToolOut {
    if !ctx.skills.enabled {
        return Err("Skill system is disabled on this canvas.".into());
    }
    let name = args
        .opt_str("name")
        .ok_or("Missing 'name' (the skill identifier).")?;
    let description = args
        .opt_str("description")
        .ok_or("Missing 'description'.")?;
    let (body_source, strip_yaml_frontmatter) = select_body_source(args, true)?;
    let force = args.bool_or("force", false);
    let allowed_tools = args.str_list("allowed_tools");
    skills::validate::validate_skill_name(name).map_err(|e| e.to_string())?;

    // Frontmatter: normal skills only (no disable_model_invocation/user_invocable).
    let mut fm = skills::models::Frontmatter {
        name: Some(name.to_string()),
        description: Some(description.to_string()),
        when_to_use: args.opt_str("when_to_use").map(String::from),
        argument_hint: args.opt_str("argument_hint").map(String::from),
        model: args.opt_str("model").map(String::from),
        effort: args.opt_str("effort").map(String::from),
        ..Default::default()
    };
    if !allowed_tools.is_empty() {
        fm.allowed_tools = Some(serde_norway::Value::Sequence(
            allowed_tools
                .into_iter()
                .map(serde_norway::Value::String)
                .collect(),
        ));
    }
    skills::validate::validate_frontmatter(&fm, Some(name)).map_err(|e| e.to_string())?;

    let existing = db::get_skill(ctx.pool, name)
        .await
        .map_err(|e| format!("DB error checking for collision: {}", e))?;
    if existing.is_some() {
        return Err(format!(
            "A skill named '{}' already exists. Use `update_skill` to change it (if you own it \
             or its owner is gone).",
            name
        )
        .into());
    }

    if !force {
        let existing = db::list_skills(ctx.pool)
            .await
            .map_err(|e| format!("DB error during similarity check: {}", e))?;
        let new_grams = similarity::trigrams(description);
        let mut matches: Vec<Value> = Vec::new();
        for s in &existing {
            let score = similarity::jaccard_sets(&new_grams, &similarity::trigrams(&s.description));
            if score >= SIMILARITY_THRESHOLD {
                matches.push(json!({
                    "name": s.name,
                    "description": s.description,
                    "similarity": (score * 100.0).round() / 100.0,
                }));
            }
        }
        if !matches.is_empty() {
            return Ok(json!({
                "status": "not_created",
                "warning": "similar_skill_exists",
                "matches": matches,
                "note": "One or more existing skills have a very similar description. \
                         Invoke a match with `use_skill` if it already covers your need, \
                         or re-call `create_skill` with `force: true` to author anyway."
            }));
        }
    }

    let body = resolve_body(
        body_source,
        strip_yaml_frontmatter,
        ctx.workspace_dir,
        ctx.shared_dir,
        ctx.config.bash.user.as_deref(),
    )
    .await?
    .expect("create_skill requires a body source");

    let root = Path::new(&ctx.skills.dir);
    skills::storage::ensure_root(root)
        .map_err(|e| format!("Failed to initialize skills storage: {}", e))?;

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
    let files = match args.get("files").and_then(Value::as_array) {
        Some(files) => {
            skills::load::parse_supporting_files(files, &ctx.skills.allowed_file_extensions)
                .map_err(supporting_file_error)?
        }
        None => Vec::new(),
    };
    let skill_md = skills::storage::render_skill_md(&fm, &body)
        .map_err(|error| format!("Failed to serialize skill: {error}"))?;
    let sidecar_yaml = serde_norway::to_string(&sidecar)
        .map_err(|error| format!("Failed to serialize skill: {error}"))?;
    let file_replacements: Vec<_> = files.iter().map(|file| (file.path, file.content)).collect();
    let total = skills::storage::skill_total_size_after_update(
        root,
        name,
        &skill_md,
        &sidecar_yaml,
        &file_replacements,
    )
    .map_err(|error| format!("Failed to measure skill size: {error}"))?;
    if total > ctx.skills.max_skill_size_bytes {
        return Err(format!(
            "Skill exceeds the {}-byte size cap ({} bytes).",
            ctx.skills.max_skill_size_bytes, total
        )
        .into());
    }

    let _finalization = if ctx.is_skill_scout {
        crate::interrupt::lock_finalization(ctx.interrupt_map, ctx.agent_id).await
    } else {
        None
    };
    if ctx.is_skill_scout {
        if crate::interrupt::terminal_signal_pending(ctx.interrupt_map, ctx.agent_id) {
            return Err("Skill scout turn was stopped.".into());
        }
        let live = db::scout_is_live(ctx.pool, ctx.agent_id, author)
            .await
            .map_err(|e| format!("DB error checking scout: {e}"))?;
        if !live {
            return Err("Skill scout run is no longer active.".into());
        }
    }
    // Claim the catalog name first: it is unique across every canvas sharing
    // the user store, so the loser must not touch the shared skills dir.
    let row: Skill = skills::index::skill_row_from_parts(name, &fm, &sidecar, name, now);
    let canvas = ctx.skills.canvas_id.as_str();
    let claimed = db::claim_skill(ctx.pool, &row, canvas)
        .await
        .map_err(|error| format!("Failed to index skill: {error}"))?;
    if !claimed {
        return Err(format!(
            "A skill named '{name}' already exists (skill name already exists). Use \
             `update_skill` to change it (if you own it or its owner is gone)."
        )
        .into());
    }
    if let Err(error) = skills::storage::write_new_skill_atomically(
        root,
        name,
        &skill_md,
        &sidecar_yaml,
        &file_replacements,
    ) {
        let message = format!("Failed to write skill: {error}");
        return Err(release_claim(ctx.pool, &row, canvas, message).await.into());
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
            let message = format!("Failed to index skill: {error}");
            let message = release_claim(ctx.pool, &row, canvas, message).await;
            return Err(match rollback {
                Ok(()) => message,
                Err(rollback) => format!(
                    "{message}; additionally failed to remove unpublished skill: {rollback}"
                ),
            }
            .into());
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
    let (attached_by, attach_result) = if ctx.is_skill_scout {
        (db::AttachedBy::Scout, Ok(attached_in_commit))
    } else {
        let by = db::AttachedBy::SelfAttached;
        (by, db::attach_skill(ctx.pool, author, name, by, now).await)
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

    Ok(json!({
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
    use super::*;
    use crate::test_support::{agent, pool};
    use crate::tools::test_rig::Rig;

    #[tokio::test]
    async fn oversized_and_near_duplicate_skills_are_not_created() {
        let pool = pool().await;
        let caller = agent(&pool, "Caller").await;
        let skills = tempfile::tempdir().unwrap();
        let mut rig = Rig::new(&pool);
        rig.config.skills.dir = skills.path().to_str().unwrap().into();
        rig.config.skills.max_skill_size_bytes = 2000;
        let skill = |name: &str, body: &str, force: bool| json!({"name": name, "description": "Write release notes", "body": body, "force": force});
        let create = |args: Value| {
            let (rig, id) = (&rig, &caller.id);
            async move { rig.run(id, "create_skill", &args).await }
        };

        let refused = create(skill("big", &"x".repeat(2000), false)).await;
        let refused = refused.unwrap_err().0;
        assert!(refused.starts_with("Skill exceeds the 2000-byte size cap ("));
        assert!(db::get_skill(&pool, "big").await.unwrap().is_none());

        let first = create(skill("notes", "steps", false)).await.unwrap();
        assert_eq!(first["status"], "created");
        let similar = create(skill("notes-two", "steps", false)).await.unwrap();
        assert_eq!(similar["warning"], "similar_skill_exists");
        assert_eq!(similar["matches"][0]["name"], "notes");
        assert!(db::get_skill(&pool, "notes-two").await.unwrap().is_none());
        let forced = create(skill("notes-two", "steps", true)).await.unwrap();
        assert_eq!(forced["status"], "created");
    }

    #[test]
    fn scout_attributes_to_parent_not_the_fork() {
        assert_eq!(resolve_author(true, "scout-fork", Some("parent")), "parent");
        assert_eq!(resolve_author(true, "scout-fork", None), "scout-fork");
        assert_eq!(resolve_author(false, "agent", Some("whatever")), "agent");
    }
}
