//! update_skill tool — an agent revises a skill it owns (or an ownerless one).
//!
//! Owner-gated via [`crate::skills::ownership::can_edit`]: caller must be creator,
//! unless owner is terminated/gone or the skill was operator-imported (orphan-rule A).
//! Mutating, so on the ephemeral deny-list. Pass only fields to change — absent ones
//! keep their value; `files` adds/overwrites only (use REST per-file DELETE to remove).

use super::skill_body::{resolve_body, select_body_source};
use super::{ToolContext, ToolResult};
use crate::db;
use crate::events::{self, SystemEvent};
use crate::skills::load::{LoadError, OwnerGate, SupportingFileError};
use crate::skills::{self};
use genai::chat::Tool;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use tracing::info;

pub fn tool() -> Tool {
    Tool::new("update_skill")
        .with_description(
            "Revise an existing skill's body, metadata, or supporting files. Replace the body with \
             either inline `body` or `body_file`; they are mutually exclusive and omission keeps \
             the current body. File paths are limited to your private workspace and the shared \
             canvas-skills tree. `strip_yaml_frontmatter` removes a leading YAML block from the \
             selected source. You must own the skill unless its owner is terminated or absent, or \
             the skill was operator-imported. Omitted fields keep their current value.",
        )
        .with_schema(json!({
            "type": "object",
            "properties": {
                "name": { "type": "string", "description": "The skill to update." },
                "description": { "type": "string", "description": "New one-line description." },
                "body": { "type": "string", "description": "Inline replacement procedure markdown. Mutually exclusive with `body_file`." },
                "body_file": { "type": "string", "description": "UTF-8 replacement procedure file, at most 1 MiB. Relative paths resolve in your private workspace; contained absolute workspace paths and shared canvas-skills paths are accepted. Mutually exclusive with `body`." },
                "strip_yaml_frontmatter": { "type": "boolean", "description": "Strip one leading YAML frontmatter block from the selected body source without re-serializing it. Default false." },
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

fn supporting_file_error(error: SupportingFileError) -> String {
    match error {
        SupportingFileError::MissingFields => {
            "Each entry in 'files' needs string 'path' and 'content'.".into()
        }
        SupportingFileError::Validation(error) => error.to_string(),
        SupportingFileError::Write { path, source } => {
            format!("Failed to write file '{}': {}", path, source)
        }
    }
}

struct SkillSnapshot {
    directories: Vec<PathBuf>,
    files: Vec<(PathBuf, Vec<u8>)>,
}

impl SkillSnapshot {
    fn capture(root: &Path, name: &str) -> Result<Self, std::io::Error> {
        let dir = skills::storage::skill_dir(root, name);
        let mut snapshot = Self {
            directories: Vec::new(),
            files: Vec::new(),
        };
        snapshot.capture_dir(&dir, Path::new(""))?;
        Ok(snapshot)
    }

    fn capture_dir(&mut self, dir: &Path, relative: &Path) -> Result<(), std::io::Error> {
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            let path = entry.path();
            let child = relative.join(entry.file_name());
            let metadata = std::fs::symlink_metadata(&path)?;
            if metadata.is_dir() {
                self.directories.push(child.clone());
                self.capture_dir(&path, &child)?;
            } else if metadata.is_file() {
                self.files.push((child, std::fs::read(path)?));
            } else {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "skill contains a non-regular file",
                ));
            }
        }
        Ok(())
    }

    fn restore(&self, root: &Path, name: &str) -> Result<(), std::io::Error> {
        let dir = skills::storage::skill_dir(root, name);
        std::fs::remove_dir_all(&dir)?;
        std::fs::create_dir_all(&dir)?;
        for relative in &self.directories {
            std::fs::create_dir_all(dir.join(relative))?;
        }
        for (relative, contents) in &self.files {
            let path = dir.join(relative);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(path, contents)?;
        }
        Ok(())
    }
}

fn rollback_error(root: &Path, name: &str, snapshot: &SkillSnapshot, error: String) -> ToolResult {
    match snapshot.restore(root, name) {
        Ok(()) => ToolResult::Error(error),
        Err(restore) => ToolResult::Error(format!(
            "{error}; additionally failed to restore skill: {restore}"
        )),
    }
}

pub async fn exec(ctx: &ToolContext<'_>, args: &Value) -> ToolResult {
    if !ctx.skills.enabled {
        return ToolResult::Error("Skill system is disabled on this canvas.".into());
    }
    let Some(name) = args.get("name").and_then(|v| v.as_str()) else {
        return ToolResult::Error("Missing 'name' (the skill to update).".into());
    };
    let (body_source, strip_yaml_frontmatter) = match select_body_source(args, false) {
        Ok(selected) => selected,
        Err(e) => return ToolResult::Error(e),
    };
    let root = Path::new(&ctx.skills.dir);
    // Include the owner gate and rollback in one critical section: otherwise a
    // stale rollback can erase a later authorized update.
    let lock = skills::storage::skill_lock(root, name);
    let _guard = lock.lock().await;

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
    match resolve_body(
        body_source,
        strip_yaml_frontmatter,
        ctx.workspace_dir,
        ctx.shared_dir,
        ctx.config.bash.user.as_deref(),
    )
    .await
    {
        Ok(Some(body)) => parsed.body = body,
        Ok(None) => {}
        Err(e) => return ToolResult::Error(e),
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

    // Fully validate and size the final serialized directory before changing it.
    let files = match args.get("files").and_then(|v| v.as_array()) {
        Some(files) => {
            match skills::load::parse_supporting_files(files, &ctx.skills.allowed_file_extensions) {
                Ok(files) => files,
                Err(e) => return ToolResult::Error(supporting_file_error(e)),
            }
        }
        None => Vec::new(),
    };
    let skill_md = match skills::storage::render_skill_md(&parsed.frontmatter, &parsed.body) {
        Ok(skill_md) => skill_md,
        Err(e) => return ToolResult::Error(format!("Failed to serialize skill: {}", e)),
    };
    let sidecar_yaml = match serde_norway::to_string(&sidecar) {
        Ok(sidecar_yaml) => sidecar_yaml,
        Err(e) => return ToolResult::Error(format!("Failed to serialize skill: {}", e)),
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
        Err(e) => return ToolResult::Error(format!("Failed to measure skill size: {}", e)),
    }

    let unchanged = match skills::storage::read_skill_md(root, name) {
        Ok(before) => {
            before == skill_md
                && file_replacements.iter().all(|(path, content)| {
                    std::fs::read_to_string(skills::storage::skill_dir(root, name).join(path))
                        .is_ok_and(|current| current == *content)
                })
        }
        Err(e) => return ToolResult::Error(format!("Failed to read skill: {e}")),
    };
    if unchanged {
        return ToolResult::Success(json!({ "status": "unchanged", "name": name }));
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
        match db::scout_is_live(ctx.pool, ctx.agent_id, actor).await {
            Ok(true) => {}
            Ok(false) => return ToolResult::Error("Skill scout run is no longer active.".into()),
            Err(e) => return ToolResult::Error(format!("DB error checking scout: {e}")),
        }
    }
    let snapshot = match SkillSnapshot::capture(root, name) {
        Ok(snapshot) => snapshot,
        Err(e) => return ToolResult::Error(format!("Failed to snapshot skill: {}", e)),
    };
    if let Err(e) = skills::storage::write_skill(
        root,
        name,
        &parsed.frontmatter,
        &parsed.body,
        &sidecar,
        true,
    ) {
        return rollback_error(
            root,
            name,
            &snapshot,
            format!("Failed to write skill: {}", e),
        );
    }
    if let Err(e) = skills::load::write_validated_supporting_files(root, name, &files) {
        return rollback_error(root, name, &snapshot, supporting_file_error(e));
    }

    let row = skills::index::skill_row_from_parts(name, &parsed.frontmatter, &sidecar, name, now);
    let indexed = if ctx.is_skill_scout {
        db::scout_index_skill(ctx.pool, ctx.agent_id, actor, &row, false)
            .await
            .and_then(|result| result.ok_or(sqlx::Error::RowNotFound).map(|_| ()))
    } else {
        db::upsert_skill(ctx.pool, &row).await
    };
    if let Err(e) = indexed {
        return rollback_error(
            root,
            name,
            &snapshot,
            format!("Failed to re-index skill: {}", e),
        );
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use tokio::sync::Notify;

    #[tokio::test]
    async fn per_skill_lock_serializes_cap_preflight() {
        let tmp = tempfile::TempDir::new().unwrap();
        skills::storage::ensure_root(tmp.path()).unwrap();
        let root = Arc::new(tmp.path().to_path_buf());
        let skill = skills::storage::skill_dir(&root, "foo");
        std::fs::create_dir(&skill).unwrap();
        std::fs::write(skill.join("SKILL.md"), "s").unwrap();
        std::fs::write(skill.join("_saturn.yaml"), "c").unwrap();

        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let first_root = root.clone();
        let first_entered = entered.clone();
        let first_release = release.clone();
        let first = tokio::spawn(async move {
            let lock = skills::storage::skill_lock(&first_root, "foo");
            let _guard = lock.lock().await;
            let total = skills::storage::skill_total_size_after_update(
                &first_root,
                "foo",
                "s",
                "c",
                &[("one.md", &"x".repeat(80))],
            )
            .unwrap();
            assert!(total <= 100);
            first_entered.notify_one();
            first_release.notified().await;
            std::fs::write(
                skills::storage::skill_dir(&first_root, "foo").join("one.md"),
                "x".repeat(80),
            )
            .unwrap();
        });

        entered.notified().await;
        let second_waiting = Arc::new(Notify::new());
        let second_root = root.clone();
        let second_waiting_for_task = second_waiting.clone();
        let second = tokio::spawn(async move {
            let lock = skills::storage::skill_lock(&second_root, "foo");
            assert!(lock.try_lock().is_err());
            second_waiting_for_task.notify_one();
            let _guard = lock.lock().await;
            skills::storage::skill_total_size_after_update(
                &second_root,
                "foo",
                "s",
                "c",
                &[("two.md", &"y".repeat(80))],
            )
            .unwrap()
        });
        second_waiting.notified().await;
        release.notify_one();
        first.await.unwrap();
        assert!(second.await.unwrap() > 100);
    }

    #[tokio::test]
    async fn per_skill_lock_keeps_a_stale_rollback_from_erasing_a_success() {
        let tmp = tempfile::TempDir::new().unwrap();
        skills::storage::ensure_root(tmp.path()).unwrap();
        let root = Arc::new(tmp.path().to_path_buf());
        let skill = skills::storage::skill_dir(&root, "foo");
        std::fs::create_dir(&skill).unwrap();
        std::fs::write(skill.join("SKILL.md"), "old").unwrap();

        let rollback_ready = Arc::new(Notify::new());
        let allow_rollback = Arc::new(Notify::new());
        let failing_root = root.clone();
        let failing_ready = rollback_ready.clone();
        let failing_allow = allow_rollback.clone();
        let failing = tokio::spawn(async move {
            let lock = skills::storage::skill_lock(&failing_root, "foo");
            let _guard = lock.lock().await;
            let snapshot = SkillSnapshot::capture(&failing_root, "foo").unwrap();
            std::fs::write(
                skills::storage::skill_md_path(&failing_root, "foo"),
                "failed write",
            )
            .unwrap();
            failing_ready.notify_one();
            failing_allow.notified().await;
            snapshot.restore(&failing_root, "foo").unwrap();
        });

        rollback_ready.notified().await;
        let succeeding_waiting = Arc::new(Notify::new());
        let succeeding_root = root.clone();
        let succeeding_waiting_for_task = succeeding_waiting.clone();
        let succeeding = tokio::spawn(async move {
            let lock = skills::storage::skill_lock(&succeeding_root, "foo");
            assert!(lock.try_lock().is_err());
            succeeding_waiting_for_task.notify_one();
            let _guard = lock.lock().await;
            std::fs::write(
                skills::storage::skill_md_path(&succeeding_root, "foo"),
                "winner",
            )
            .unwrap();
        });
        succeeding_waiting.notified().await;
        allow_rollback.notify_one();
        failing.await.unwrap();
        succeeding.await.unwrap();
        assert_eq!(
            std::fs::read_to_string(skills::storage::skill_md_path(&root, "foo")).unwrap(),
            "winner"
        );
    }
}
