//! update_skill tool — an agent revises a skill it owns (or an ownerless one).
//!
//! Owner-gated via [`crate::skills::ownership::can_edit`]: caller must be creator,
//! unless owner is terminated/gone or the skill was operator-imported (orphan-rule A).
//! Mutating, so on the ephemeral deny-list. Pass only fields to change — absent ones
//! keep their value; `files` adds/overwrites only (use REST per-file DELETE to remove).

use super::create_skill::supporting_file_error;
use super::skill_body::{resolve_body, select_body_source};
use super::{Args, ToolContext, ToolError, ToolOut};
use crate::db;
use crate::events::{self, SystemEvent};
use crate::skills::load::{LoadError, OwnerGate};
use crate::skills::ownership::Denial;
use crate::skills::storage::SkillSnapshot;
use crate::skills::{self};
use genai::chat::Tool;
use serde_json::{json, Value};
use std::path::Path;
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

pub async fn exec(ctx: &ToolContext<'_>, args: &Value) -> ToolOut {
    if !ctx.skills.enabled {
        return Err("Skill system is disabled on this canvas.".into());
    }
    let name = args
        .opt_str("name")
        .ok_or("Missing 'name' (the skill to update).")?;
    let (body_source, strip_yaml_frontmatter) = select_body_source(args, false)?;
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
    let existing =
        match skills::load::load_owner_gated(ctx.pool, name, actor, &ctx.skills.canvas_id).await {
            OwnerGate::Allowed(s) => *s,
            OwnerGate::NotFound => {
                return Err(format!(
                    "No skill named '{}'. Use `browse_skills` to see what's available.",
                    name
                )
                .into());
            }
            OwnerGate::Denied(Denial::OwnerActive) => {
                return Err(format!(
                    "You don't own skill '{name}' and its owner is still active. To request a \
                     change, send the owner a message (see `browse_skills` for the owner), or \
                     copy it with `fork_skill` and change the copy."
                )
                .into());
            }
            OwnerGate::Denied(Denial::OtherCanvas) => {
                return Err(format!(
                    "Skill '{name}' belongs to another canvas and can't be changed here. Copy it \
                     with `fork_skill` and change the copy."
                )
                .into());
            }
            OwnerGate::LookupDb(e) => {
                return Err(format!("DB error looking up skill: {}", e).into())
            }
            OwnerGate::OwnershipDb(e) => {
                return Err(format!("DB error checking ownership: {}", e).into())
            }
        };

    let mut parsed = skills::load::read_and_parse(root, name).map_err(|e| match e {
        LoadError::Read(e) => format!("Failed to read skill: {}", e),
        LoadError::Malformed(e) => format!("Existing skill is malformed: {}", e),
        LoadError::NotFound | LoadError::Db(_) => unreachable!("read_and_parse is disk-only"),
    })?;
    let frontmatter = &mut parsed.frontmatter;
    for (key, field) in [
        ("description", &mut frontmatter.description),
        ("when_to_use", &mut frontmatter.when_to_use),
        ("argument_hint", &mut frontmatter.argument_hint),
        ("effort", &mut frontmatter.effort),
        ("model", &mut frontmatter.model),
    ] {
        if let Some(value) = args.opt_str(key) {
            *field = Some(value.to_string());
        }
    }
    if args.get("allowed_tools").is_some_and(Value::is_array) {
        let list: Vec<serde_norway::Value> = args
            .str_list("allowed_tools")
            .into_iter()
            .map(serde_norway::Value::String)
            .collect();
        frontmatter.allowed_tools =
            (!list.is_empty()).then_some(serde_norway::Value::Sequence(list));
    }
    let body = resolve_body(
        body_source,
        strip_yaml_frontmatter,
        ctx.workspace_dir,
        ctx.shared_dir,
        ctx.config.bash.user.as_deref(),
    )
    .await?;
    if let Some(body) = body {
        parsed.body = body;
    }
    skills::validate::validate_frontmatter(&parsed.frontmatter, Some(name))
        .map_err(|e| e.to_string())?;

    // Preserve attribution; bump updated_at.
    let now = chrono::Utc::now().timestamp();
    let mut sidecar = skills::storage::read_sidecar(root, name)
        .ok()
        .flatten()
        .unwrap_or(skills::models::SaturnSidecar {
            created_by_agent_id: existing.created_by_agent_id.clone(),
            created_at: existing.created_at,
            updated_at: existing.updated_at,
            ..Default::default()
        });
    sidecar.updated_at = now;

    // Fully validate and size the final serialized directory before changing it.
    let files = match args.get("files").and_then(|v| v.as_array()) {
        Some(files) => {
            skills::load::parse_supporting_files(files, &ctx.skills.allowed_file_extensions)
                .map_err(supporting_file_error)?
        }
        None => Vec::new(),
    };
    let skill_md = skills::storage::render_skill_md(&parsed.frontmatter, &parsed.body)
        .map_err(|e| format!("Failed to serialize skill: {}", e))?;
    let sidecar_yaml = serde_norway::to_string(&sidecar)
        .map_err(|e| format!("Failed to serialize skill: {}", e))?;
    let file_replacements: Vec<_> = files.iter().map(|file| (file.path, file.content)).collect();
    let total = skills::storage::skill_total_size_after_update(
        root,
        name,
        &skill_md,
        &sidecar_yaml,
        &file_replacements,
    )
    .map_err(|e| format!("Failed to measure skill size: {}", e))?;
    if total > ctx.skills.max_skill_size_bytes {
        return Err(format!(
            "Skill exceeds the {}-byte size cap ({} bytes).",
            ctx.skills.max_skill_size_bytes, total
        )
        .into());
    }

    let before = skills::storage::read_skill_md(root, name)
        .map_err(|e| format!("Failed to read skill: {e}"))?;
    let unchanged = before == skill_md
        && file_replacements.iter().all(|(path, content)| {
            std::fs::read_to_string(skills::storage::skill_dir(root, name).join(path))
                .is_ok_and(|current| current == *content)
        });
    if unchanged {
        return Ok(json!({ "status": "unchanged", "name": name }));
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
        let live = db::scout_is_live(ctx.pool, ctx.agent_id, actor)
            .await
            .map_err(|e| format!("DB error checking scout: {e}"))?;
        if !live {
            return Err("Skill scout run is no longer active.".into());
        }
    }
    let snapshot = SkillSnapshot::capture(root, name)
        .map_err(|e| format!("Failed to snapshot skill: {}", e))?;
    let rollback = |error: String| -> ToolError {
        match snapshot.restore(root, name) {
            Ok(()) => error.into(),
            Err(restore) => {
                format!("{error}; additionally failed to restore skill: {restore}").into()
            }
        }
    };
    skills::storage::replace_skill(root, name, &skill_md, &sidecar_yaml)
        .map_err(|e| rollback(format!("Failed to write skill: {}", e)))?;
    skills::load::write_validated_supporting_files(root, name, &files)
        .map_err(|e| rollback(supporting_file_error(e)))?;

    let row = skills::index::skill_row_from_parts(name, &parsed.frontmatter, &sidecar, name, now);
    let indexed = if ctx.is_skill_scout {
        db::scout_index_skill(ctx.pool, ctx.agent_id, actor, &row, false)
            .await
            .and_then(|result| result.ok_or(sqlx::Error::RowNotFound).map(|_| ()))
    } else {
        db::upsert_skill(ctx.pool, &row).await
    };
    indexed.map_err(|e| rollback(format!("Failed to re-index skill: {}", e)))?;

    events::emit(
        ctx.events,
        SystemEvent::SkillUpdated {
            agent_id: Some(actor.to_string()),
            skill_name: name.to_string(),
        },
    );
    info!(agent_id = %ctx.agent_id, actor = %actor, skill = %name, "update_skill: revised");
    Ok(json!({ "status": "updated", "name": name }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support;
    use crate::tools::test_rig::{ok, Rig};
    use std::sync::Arc;
    use tokio::sync::Notify;

    #[tokio::test]
    async fn each_metadata_argument_lands_in_its_own_field() {
        let dir = tempfile::tempdir().unwrap();
        let mut rig = Rig::empty().await;
        rig.config.skills.dir = dir.path().display().to_string();
        let caller = test_support::agent(&rig.pool, "caller").await.id;
        let args = json!({"name": "tidy", "description": "Tidies.", "body": "Tidy."});
        ok(rig.run(&caller, "create_skill", args).await);

        let args = json!({
            "name": "tidy", "description": "d2", "when_to_use": "w2", "argument_hint": "[a2]",
            "effort": "high", "model": "m2", "allowed_tools": ["bash", "read_file"],
        });
        ok(rig.run(&caller, "update_skill", args).await);
        let parsed = skills::load::read_and_parse(dir.path(), "tidy")
            .ok()
            .unwrap();
        let fields = serde_json::to_value(&parsed.frontmatter).unwrap();
        let mut expected = json!({
            "name": "tidy", "description": "d2", "when_to_use": "w2", "argument-hint": "[a2]",
            "effort": "high", "model": "m2", "allowed-tools": ["bash", "read_file"],
        });
        assert_eq!(fields, expected);
        assert_eq!(parsed.body.trim(), "Tidy.");

        let args = json!({"name": "tidy", "allowed_tools": []});
        ok(rig.run(&caller, "update_skill", args).await);
        let parsed = skills::load::read_and_parse(dir.path(), "tidy")
            .ok()
            .unwrap();
        let fields = serde_json::to_value(&parsed.frontmatter).unwrap();
        expected.as_object_mut().unwrap().remove("allowed-tools");
        assert_eq!(fields, expected);
    }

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
