use crate::db::models::*;
use sqlx::SqlitePool;

/// Explicit column list for SELECTs, closing silent drift when the schema
/// gains a field but a stale `SELECT *` keeps deserializing without it.
const SKILL_COLUMNS: &str =
    "name, description, when_to_use, argument_hint, allowed_tools_json, source_dir, \
     disable_model_invocation, user_invocable, model, effort, created_by_agent_id, \
     created_at, updated_at";

/// Upsert a skill row. Filesystem is the source of truth; this is a fast
/// list/browse index, kept in sync by API handlers and startup reindex.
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

/// List all skills alphabetically; caller applies the system-prompt cap.
pub async fn list_skills(pool: &SqlitePool) -> Result<Vec<Skill>, sqlx::Error> {
    let query = format!("SELECT {} FROM skills ORDER BY name ASC", SKILL_COLUMNS);
    let rows: Vec<SkillRow> = sqlx::query_as(&query).fetch_all(pool).await?;
    Ok(rows.into_iter().map(Into::into).collect())
}

/// Names-only list, for `reindex_skills` to find rows missing on disk.
pub async fn list_skill_names(pool: &SqlitePool) -> Result<Vec<String>, sqlx::Error> {
    let rows: Vec<(String,)> = sqlx::query_as("SELECT name FROM skills ORDER BY name ASC")
        .fetch_all(pool)
        .await?;
    Ok(rows.into_iter().map(|(n,)| n).collect())
}

/// Hard-delete a skill row. Caller must move/delete the on-disk dir first,
/// to preserve the "in DB implies exists on disk" invariant.
pub async fn delete_skill(pool: &SqlitePool, name: &str) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM skills WHERE name = ?")
        .bind(name)
        .execute(pool)
        .await?;
    Ok(())
}
