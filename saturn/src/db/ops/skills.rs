use crate::db::models::*;
use sqlx::SqlitePool;

// =============================================================================
// Skills (Phase 1 — storage + REST scaffolding)
// =============================================================================

/// Column list constant for SELECT statements. Mirrors the desloppify-2026-05-25
/// pattern (`AGENT_COLUMNS_A`/`MESSAGE_COLUMNS`/`CALLBACK_COLUMNS`) — closes
/// silent column-drift when the schema gains a new field but a SELECT * stale
/// query keeps deserializing into a struct that's missing the new column.
const SKILL_COLUMNS: &str =
    "name, description, when_to_use, argument_hint, allowed_tools_json, source_dir, \
     disable_model_invocation, user_invocable, model, effort, created_by_agent_id, \
     created_at, updated_at";

/// INSERT-or-REPLACE a skill row. Filesystem write is the source-of-truth;
/// this row is the index used for fast list/browse. Called by API handlers
/// after the filesystem write succeeds, and by `skills::index::reindex_skills`
/// at startup to reconcile drift from operator-edited files.
pub async fn upsert_skill(pool: &SqlitePool, skill: &Skill) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO skills (name, description, when_to_use, argument_hint, \
            allowed_tools_json, source_dir, disable_model_invocation, user_invocable, \
            model, effort, created_by_agent_id, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) \
         ON CONFLICT(name) DO UPDATE SET \
            description = excluded.description, \
            when_to_use = excluded.when_to_use, \
            argument_hint = excluded.argument_hint, \
            allowed_tools_json = excluded.allowed_tools_json, \
            source_dir = excluded.source_dir, \
            disable_model_invocation = excluded.disable_model_invocation, \
            user_invocable = excluded.user_invocable, \
            model = excluded.model, \
            effort = excluded.effort, \
            updated_at = excluded.updated_at",
    )
    .bind(&skill.name)
    .bind(&skill.description)
    .bind(&skill.when_to_use)
    .bind(&skill.argument_hint)
    .bind(&skill.allowed_tools_json)
    .bind(&skill.source_dir)
    .bind(skill.disable_model_invocation as i64)
    .bind(skill.user_invocable as i64)
    .bind(&skill.model)
    .bind(&skill.effort)
    .bind(&skill.created_by_agent_id)
    .bind(skill.created_at)
    .bind(skill.updated_at)
    .execute(pool)
    .await?;
    Ok(())
}

/// Fetch a single skill by name. `Ok(None)` when missing.
pub async fn get_skill(pool: &SqlitePool, name: &str) -> Result<Option<Skill>, sqlx::Error> {
    let query = format!("SELECT {} FROM skills WHERE name = ?", SKILL_COLUMNS);
    let row: Option<SkillRow> = sqlx::query_as(&query)
        .bind(name)
        .fetch_optional(pool)
        .await?;
    Ok(row.map(Into::into))
}

/// List all skills ordered alphabetically by name. The system-prompt
/// Level 1 injection caps to `config.skills.max_in_system_prompt` at the
/// caller; this returns the full set so the caller can also implement
/// "recent invocation count" ordering once that's wired up (phase 2).
pub async fn list_skills(pool: &SqlitePool) -> Result<Vec<Skill>, sqlx::Error> {
    let query = format!("SELECT {} FROM skills ORDER BY name ASC", SKILL_COLUMNS);
    let rows: Vec<SkillRow> = sqlx::query_as(&query).fetch_all(pool).await?;
    Ok(rows.into_iter().map(Into::into).collect())
}

/// Names-only list — used by `reindex_skills` to compute the
/// "in DB but missing on disk" set without paying for the full deserialize.
pub async fn list_skill_names(pool: &SqlitePool) -> Result<Vec<String>, sqlx::Error> {
    let rows: Vec<(String,)> = sqlx::query_as("SELECT name FROM skills ORDER BY name ASC")
        .fetch_all(pool)
        .await?;
    Ok(rows.into_iter().map(|(n,)| n).collect())
}

/// Hard-delete a row from the index. Caller is responsible for moving the
/// filesystem directory to `_archived/` (or whatever cleanup is appropriate)
/// *before* this — DB delete after disk move keeps the system in a consistent
/// "if it's in the DB, it exists on disk" invariant.
pub async fn delete_skill(pool: &SqlitePool, name: &str) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM skills WHERE name = ?")
        .bind(name)
        .execute(pool)
        .await?;
    Ok(())
}
