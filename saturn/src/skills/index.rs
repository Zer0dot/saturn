//! DB reconciliation. The filesystem is the source of truth; this module
//! syncs the `skills` table to match what's on disk at startup, and provides
//! helpers the REST API uses when writing/deleting skills.

use super::models::{Frontmatter, SaturnSidecar};
use super::parser;
use super::storage;
use crate::db::{self, Skill, SqlitePool};
use std::path::Path;
use tracing::{debug, info, warn};

/// Build a `Skill` DB row from parsed frontmatter + sidecar. Pure function
/// so the API can construct rows without hitting disk.
pub fn skill_row_from_parts(
    name: &str,
    fm: &Frontmatter,
    sidecar: &SaturnSidecar,
    source_dir: &str,
    now: i64,
) -> Skill {
    let allowed_tools = parser::coerce_string_list(&fm.allowed_tools);
    let allowed_tools_json = if allowed_tools.is_empty() {
        None
    } else {
        Some(serde_json::to_string(&allowed_tools).unwrap_or_else(|_| "[]".to_string()))
    };

    let (created_at, updated_at) = if sidecar.created_at == 0 {
        (now, now)
    } else {
        (
            sidecar.created_at,
            sidecar.updated_at.max(sidecar.created_at),
        )
    };

    Skill {
        name: name.to_string(),
        description: fm.description.clone().unwrap_or_default(),
        when_to_use: fm.when_to_use.clone(),
        argument_hint: fm.argument_hint.clone(),
        allowed_tools_json,
        source_dir: source_dir.to_string(),
        disable_model_invocation: fm.disable_model_invocation.unwrap_or(false),
        user_invocable: fm.user_invocable.unwrap_or(true),
        model: fm.model.clone(),
        effort: fm.effort.clone(),
        created_by_agent_id: sidecar.created_by_agent_id.clone(),
        created_at,
        updated_at,
    }
}

/// Walk `{root}/*/SKILL.md` and upsert each into the `skills` table. Skills
/// in the DB but missing on disk are removed from the index. Called at
/// startup so operator edits-outside-the-API are reconciled.
///
/// Errors during reconciliation are logged but non-fatal — startup must not
/// abort because of one bad skill file. The bad row is left out of the
/// index; the file stays on disk for the operator to fix.
pub async fn reindex_skills(pool: &SqlitePool, root: &Path) -> Result<(), sqlx::Error> {
    storage::ensure_root(root)
        .map_err(|e| sqlx::Error::Protocol(format!("ensure_root failed: {}", e)))?;

    // Collect filesystem skills.
    let mut fs_skills: Vec<String> = Vec::new();
    let entries = match std::fs::read_dir(root) {
        Ok(e) => e,
        Err(e) => {
            warn!(error = %e, "reindex_skills: read_dir failed; skipping reindex");
            return Ok(());
        }
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let name = match entry.file_name().to_str().map(|s| s.to_string()) {
            Some(n) => n,
            None => continue,
        };
        // Skip the archive bucket.
        if name == "_archived" {
            continue;
        }
        if !path.join("SKILL.md").exists() {
            continue;
        }
        fs_skills.push(name);
    }

    // Upsert each filesystem skill.
    let now = chrono::Utc::now().timestamp();
    for name in &fs_skills {
        let md = match storage::read_skill_md(root, name) {
            Ok(s) => s,
            Err(e) => {
                warn!(skill = %name, error = %e, "reindex: read_skill_md failed");
                continue;
            }
        };
        let parsed = match parser::parse_skill_md(&md) {
            Ok(p) => p,
            Err(e) => {
                warn!(skill = %name, error = %e, "reindex: parse failed");
                continue;
            }
        };
        let sidecar = storage::read_sidecar(root, name)
            .ok()
            .flatten()
            .unwrap_or_default();
        let row = skill_row_from_parts(name, &parsed.frontmatter, &sidecar, name, now);
        if let Err(e) = db::upsert_skill(pool, &row).await {
            warn!(skill = %name, error = %e, "reindex: upsert failed");
        }
    }

    // Remove DB rows that no longer have a corresponding directory.
    let db_skills = db::list_skill_names(pool).await?;
    for name in db_skills {
        if !fs_skills.contains(&name) {
            debug!(skill = %name, "reindex: dropping orphan DB row");
            if let Err(e) = db::delete_skill(pool, &name).await {
                warn!(skill = %name, error = %e, "reindex: delete failed");
            }
        }
    }

    info!(count = fs_skills.len(), "skills indexed");
    Ok(())
}
