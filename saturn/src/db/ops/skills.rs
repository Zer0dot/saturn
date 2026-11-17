use crate::db::models::*;
use sqlx::SqlitePool;

/// Explicit column list for SELECTs, closing silent drift when the schema
/// gains a field but a stale `SELECT *` keeps deserializing without it.
const SKILL_COLUMNS: &str =
    "name, description, when_to_use, argument_hint, allowed_tools_json, source_dir, \
     disable_model_invocation, user_invocable, model, effort, created_by_agent_id, \
     created_at, updated_at, last_used_at";

/// Upsert a skill row. Filesystem is the source of truth; this is a fast
/// list/browse index, kept in sync by API handlers and startup reindex.
pub async fn upsert_skill(pool: &SqlitePool, skill: &Skill) -> Result<(), sqlx::Error> {
    upsert_skill_as(pool, skill, None).await
}

/// [`upsert_skill`], stamping a row this call creates with `canvas_id`; an existing row keeps
/// its creating canvas.
pub async fn upsert_skill_as(
    pool: &SqlitePool,
    skill: &Skill,
    canvas_id: Option<&str>,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO skills (name, description, when_to_use, argument_hint, \
            allowed_tools_json, source_dir, disable_model_invocation, user_invocable, \
            model, effort, created_by_agent_id, created_at, updated_at, created_by_canvas) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) \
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
    .bind(canvas_id)
    .execute(pool)
    .await?;
    Ok(())
}

/// Claim `skill.name` in the catalog for `canvas_id` before anything is
/// written to disk. The name is unique across every canvas sharing the user
/// store; `false` means another create (here or on another canvas) holds it.
pub async fn claim_skill(
    pool: &SqlitePool,
    skill: &Skill,
    canvas_id: &str,
) -> Result<bool, sqlx::Error> {
    let res = sqlx::query(
        "INSERT INTO skills (name, description, when_to_use, argument_hint, \
            allowed_tools_json, source_dir, disable_model_invocation, user_invocable, \
            model, effort, created_by_agent_id, created_at, updated_at, created_by_canvas) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) \
         ON CONFLICT(name) DO NOTHING",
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
    .bind(canvas_id)
    .execute(pool)
    .await?;
    Ok(res.rows_affected() == 1)
}

/// Give back a claim whose disk write failed. Scoped to the claimant so it
/// can never remove a row another canvas owns.
pub async fn release_skill_claim(
    pool: &SqlitePool,
    skill: &Skill,
    canvas_id: &str,
) -> Result<(), sqlx::Error> {
    // IMMEDIATE: see `delete_skill`.
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let released = sqlx::query(
        "DELETE FROM skills WHERE name = ? AND created_by_canvas = ? AND created_at = ?",
    )
    .bind(&skill.name)
    .bind(canvas_id)
    .bind(skill.created_at)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if released == 1 {
        sqlx::query("DELETE FROM agent_skills WHERE skill_name = ?")
            .bind(&skill.name)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await
}

/// Canvas that created the skill. `None` for an unknown skill or a row with
/// no recorded canvas (a single-database runtime), which is this canvas.
pub async fn skill_canvas(pool: &SqlitePool, name: &str) -> Result<Option<String>, sqlx::Error> {
    let row: Option<(Option<String>,)> =
        sqlx::query_as("SELECT created_by_canvas FROM skills WHERE name = ?")
            .bind(name)
            .fetch_optional(pool)
            .await?;
    Ok(row.and_then(|(canvas,)| canvas))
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

/// Hard-delete a skill row. Caller must move/delete the on-disk dir first,
/// to preserve the "in DB implies exists on disk" invariant. This canvas's
/// attachments go with it; another canvas's dangle and are ignored on read.
pub async fn delete_skill(pool: &SqlitePool, name: &str) -> Result<(), sqlx::Error> {
    // IMMEDIATE locks this canvas's database before the user store, the
    // order every other writer takes them in. A deferred transaction would
    // lock the store first (`skills`), then wait for the canvas database
    // (`agent_skills`) while a canvas writer holding it waits for the store:
    // both stall for the busy timeout and one fails.
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    sqlx::query("DELETE FROM skills WHERE name = ?")
        .bind(name)
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM agent_skills WHERE skill_name = ?")
        .bind(name)
        .execute(&mut *tx)
        .await?;
    tx.commit().await
}

/// Names of skills created by `canvas_id` (or by no recorded canvas), for
/// `reindex_skills`: a canvas only prunes catalog rows it owns.
pub async fn list_own_skill_names(
    pool: &SqlitePool,
    canvas_id: &str,
) -> Result<Vec<String>, sqlx::Error> {
    let rows: Vec<(String,)> = sqlx::query_as(
        "SELECT name FROM skills WHERE created_by_canvas IS NULL OR created_by_canvas = ? \
         ORDER BY name ASC",
    )
    .bind(canvas_id)
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(|(n,)| n).collect())
}

/// Attach a skill to an agent's prompt-visibility set. Returns `false` when
/// already attached; user promotion preserves existing usage counters.
pub async fn attach_skill(
    pool: &SqlitePool,
    agent_id: &str,
    skill_name: &str,
    attached_by: AttachedBy,
    now: i64,
) -> Result<bool, sqlx::Error> {
    let res = sqlx::query(
        "INSERT INTO agent_skills (agent_id, skill_name, attached_at, attached_by, use_count) \
         VALUES (?, ?, ?, ?, 0) \
         ON CONFLICT(agent_id, skill_name) DO UPDATE SET \
            attached_by = excluded.attached_by, attached_at = excluded.attached_at \
         WHERE excluded.attached_by = 'user' AND agent_skills.attached_by != 'user'",
    )
    .bind(agent_id)
    .bind(skill_name)
    .bind(now)
    .bind(attached_by.as_str())
    .execute(pool)
    .await?;
    Ok(res.rows_affected() > 0)
}

/// Remove an attachment. Returns `false` when it didn't exist.
pub async fn detach_skill(
    pool: &SqlitePool,
    agent_id: &str,
    skill_name: &str,
) -> Result<bool, sqlx::Error> {
    let res = sqlx::query("DELETE FROM agent_skills WHERE agent_id = ? AND skill_name = ?")
        .bind(agent_id)
        .bind(skill_name)
        .execute(pool)
        .await?;
    Ok(res.rows_affected() > 0)
}

/// Ordinary agents cannot remove a row promoted to a user pin concurrently.
pub async fn detach_skill_unless_user(
    pool: &SqlitePool,
    agent_id: &str,
    skill_name: &str,
) -> Result<bool, sqlx::Error> {
    let res = sqlx::query(
        "DELETE FROM agent_skills WHERE agent_id = ? AND skill_name = ? AND attached_by != 'user'",
    )
    .bind(agent_id)
    .bind(skill_name)
    .execute(pool)
    .await?;
    Ok(res.rows_affected() > 0)
}

/// One attachment's metadata (detach-guard inputs). `Ok(None)` when unattached.
pub async fn get_skill_attachment(
    pool: &SqlitePool,
    agent_id: &str,
    skill_name: &str,
) -> Result<Option<SkillAttachmentMeta>, sqlx::Error> {
    sqlx::query_as(
        "SELECT attached_at, attached_by, last_used_at, use_count \
         FROM agent_skills WHERE agent_id = ? AND skill_name = ?",
    )
    .bind(agent_id)
    .bind(skill_name)
    .fetch_optional(pool)
    .await
}

/// The agent's attached skills joined with their metadata, alphabetical.
pub async fn list_attached_skills(
    pool: &SqlitePool,
    agent_id: &str,
) -> Result<Vec<AttachedSkill>, sqlx::Error> {
    let query = format!(
        "SELECT {cols}, a.attached_at, a.attached_by, \
                a.last_used_at AS attachment_last_used_at, a.use_count \
         FROM agent_skills a JOIN skills s ON s.name = a.skill_name \
         WHERE a.agent_id = ? ORDER BY s.name ASC",
        cols = SKILL_COLUMNS
            .split(", ")
            .map(|c| format!("s.{}", c))
            .collect::<Vec<_>>()
            .join(", "),
    );
    let rows: Vec<AttachedSkillRow> = sqlx::query_as(&query)
        .bind(agent_id)
        .fetch_all(pool)
        .await?;
    Ok(rows.into_iter().map(Into::into).collect())
}

/// Record an invocation: bumps the caller's attachment row (if attached) and
/// the skill's canvas-wide `last_used_at` (always).
pub async fn bump_skill_usage(
    pool: &SqlitePool,
    agent_id: &str,
    skill_name: &str,
    now: i64,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE agent_skills SET last_used_at = ?, use_count = use_count + 1 \
         WHERE agent_id = ? AND skill_name = ?",
    )
    .bind(now)
    .bind(agent_id)
    .bind(skill_name)
    .execute(pool)
    .await?;
    sqlx::query("UPDATE skills SET last_used_at = ? WHERE name = ?")
        .bind(now)
        .bind(skill_name)
        .execute(pool)
        .await?;
    Ok(())
}

/// Complete membership metadata, including terminated agents; no active-agent union.
pub async fn list_skill_associations(
    pool: &SqlitePool,
) -> Result<Vec<(String, String, String, i64, Option<i64>, i64)>, sqlx::Error> {
    sqlx::query_as("SELECT skill_name, agent_id, attached_by, attached_at, last_used_at, use_count FROM agent_skills ORDER BY skill_name, agent_id")
        .fetch_all(pool).await
}
