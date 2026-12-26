use crate::db::{AttachedBy, Skill};
use crate::prefix::{notice, NoticeKind};
use genai::chat::ChatMessage;
use sqlx::{SqliteConnection, SqlitePool};

use super::skills::insert_skill;

#[derive(Debug, PartialEq, Eq)]
pub enum ScoutDetachOutcome {
    Detached,
    Missing,
    UserPinned,
    TooRecent,
    RecentlyUsed,
    InvalidRun,
}

async fn parent_if_live(
    conn: &mut SqliteConnection,
    scout_id: &str,
    parent_id: &str,
) -> Result<bool, sqlx::Error> {
    let live: i64 = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM agents s JOIN agents p ON p.id = s.ephemeral_parent_id
         JOIN callbacks c ON c.id = s.spawn_callback_id
         WHERE s.id = ? AND p.id = ? AND s.is_skill_scout = 1
         AND s.status IN ('idle', 'executing') AND p.status != 'terminated'
         AND c.status = 'pending' AND c.to_agent = s.id
         AND c.sender_kind = 'system' AND c.purpose = 'skill_scout')",
    )
    .bind(scout_id)
    .bind(parent_id)
    .fetch_one(conn)
    .await?;
    Ok(live != 0)
}

/// Only queued: whoever stores it later also shows it to live clients.
async fn receipt(
    conn: &mut SqliteConnection,
    parent_id: &str,
    action: &str,
    skill_name: &str,
    rationale: Option<&str>,
) -> Result<(), sqlx::Error> {
    let skill_name = notice::quoted_name(skill_name);
    let detail = if let Some(rationale) = rationale {
        let rationale = notice::quoted(rationale, 500);
        format!("[Skill scout] {action} `{skill_name}` — {rationale}")
    } else {
        format!("[Skill scout] {action} `{skill_name}`")
    };
    notice::queue_on(conn, parent_id, NoticeKind::Scout, &detail).await
}

async fn scout_attach(
    conn: &mut SqliteConnection,
    parent_id: &str,
    skill_name: &str,
    at: i64,
) -> Result<bool, sqlx::Error> {
    let result = sqlx::query(
        "INSERT INTO agent_skills (agent_id, skill_name, attached_at, attached_by, use_count)
         VALUES (?, ?, ?, 'scout', 0) ON CONFLICT(agent_id, skill_name) DO NOTHING",
    )
    .bind(parent_id)
    .bind(skill_name)
    .bind(at)
    .execute(conn)
    .await?;
    Ok(result.rows_affected() == 1)
}

/// A passive recommendation: leave the parent a receipt but never attach or
/// wake. False when the scout or its parent is gone.
pub async fn scout_recommend_skill(
    pool: &SqlitePool,
    scout: &str,
    parent: &str,
    name: &str,
    reason: &str,
) -> Result<bool, sqlx::Error> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    if !parent_if_live(&mut tx, scout, parent).await? {
        return Ok(false);
    }
    let exists: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM skills WHERE name = ?)")
        .bind(name)
        .fetch_one(&mut *tx)
        .await?;
    if !exists {
        return Err(sqlx::Error::RowNotFound);
    }
    receipt(&mut tx, parent, "recommended", name, Some(reason)).await?;
    tx.commit().await?;
    Ok(true)
}

pub async fn scout_is_live(
    pool: &SqlitePool,
    scout_id: &str,
    parent_id: &str,
) -> Result<bool, sqlx::Error> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    parent_if_live(&mut tx, scout_id, parent_id).await
}

pub async fn scout_attach_skill(
    pool: &SqlitePool,
    scout_id: &str,
    parent_id: &str,
    skill_name: &str,
    at: i64,
) -> Result<Option<bool>, sqlx::Error> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    if !parent_if_live(&mut tx, scout_id, parent_id).await? {
        return Ok(None);
    }
    let changed = scout_attach(&mut tx, parent_id, skill_name, at).await?;
    if changed {
        receipt(&mut tx, parent_id, "attached", skill_name, None).await?;
    }
    tx.commit().await?;
    Ok(Some(changed))
}

pub async fn scout_detach_skill(
    pool: &SqlitePool,
    scout_id: &str,
    parent_id: &str,
    skill_name: &str,
    rationale: &str,
    at: i64,
    min_age_secs: u64,
) -> Result<ScoutDetachOutcome, sqlx::Error> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    if !parent_if_live(&mut tx, scout_id, parent_id).await? {
        return Ok(ScoutDetachOutcome::InvalidRun);
    }
    let row: Option<(i64, String, Option<i64>)> = sqlx::query_as(
        "SELECT attached_at, attached_by, last_used_at FROM agent_skills
         WHERE agent_id = ? AND skill_name = ?",
    )
    .bind(parent_id)
    .bind(skill_name)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((attached_at, attached_by, last_used_at)) = row else {
        return Ok(ScoutDetachOutcome::Missing);
    };
    if attached_by == AttachedBy::User.as_str() {
        return Ok(ScoutDetachOutcome::UserPinned);
    }
    let cutoff = at.saturating_sub(min_age_secs as i64);
    if attached_at > cutoff {
        return Ok(ScoutDetachOutcome::TooRecent);
    }
    if last_used_at.is_some_and(|used| used > cutoff) {
        return Ok(ScoutDetachOutcome::RecentlyUsed);
    }
    let deleted = sqlx::query(
        "DELETE FROM agent_skills WHERE agent_id = ? AND skill_name = ?
         AND attached_by != 'user' AND attached_at <= ?
         AND (last_used_at IS NULL OR last_used_at <= ?)",
    )
    .bind(parent_id)
    .bind(skill_name)
    .bind(cutoff)
    .bind(cutoff)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if deleted != 1 {
        return Ok(ScoutDetachOutcome::InvalidRun);
    }
    receipt(&mut tx, parent_id, "detached", skill_name, Some(rationale)).await?;
    tx.commit().await?;
    Ok(ScoutDetachOutcome::Detached)
}

pub async fn scout_index_skill(
    pool: &SqlitePool,
    scout_id: &str,
    parent_id: &str,
    skill: &Skill,
    creating: bool,
) -> Result<Option<bool>, sqlx::Error> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    if !parent_if_live(&mut tx, scout_id, parent_id).await? {
        return Ok(None);
    }
    if creating {
        // The author already claimed the name (`claim_skill`); a direct call
        // still creates the row.
        insert_skill(&mut *tx, skill, None, false).await?;
    } else {
        let changed = sqlx::query(
            "UPDATE skills SET description = ?, when_to_use = ?, argument_hint = ?,
             allowed_tools_json = ?, source_dir = ?, disable_model_invocation = ?,
             user_invocable = ?, model = ?, effort = ?, updated_at = ? WHERE name = ?",
        )
        .bind(&skill.description)
        .bind(&skill.when_to_use)
        .bind(&skill.argument_hint)
        .bind(&skill.allowed_tools_json)
        .bind(&skill.source_dir)
        .bind(skill.disable_model_invocation as i64)
        .bind(skill.user_invocable as i64)
        .bind(&skill.model)
        .bind(&skill.effort)
        .bind(skill.updated_at)
        .bind(&skill.name)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if changed != 1 {
            return Err(sqlx::Error::RowNotFound);
        }
    }
    let autoattached =
        creating && scout_attach(&mut tx, parent_id, &skill.name, skill.created_at).await?;
    receipt(
        &mut tx,
        parent_id,
        if creating { "created" } else { "updated" },
        &skill.name,
        None,
    )
    .await?;
    tx.commit().await?;
    Ok(Some(autoattached))
}

/// Newest first; a receipt still in the parent's queue counts.
pub async fn list_recent_scout_detaches(
    pool: &SqlitePool,
    parent_id: &str,
    limit: i64,
) -> Result<Vec<(String, String, i64)>, sqlx::Error> {
    let queued: Vec<(String, i64)> = sqlx::query_as(
        "SELECT body, created_at FROM pending_notices
         WHERE agent_id = ? AND body LIKE '[Skill scout] detached `%'
         ORDER BY seq DESC LIMIT ?",
    )
    .bind(parent_id)
    .bind(limit)
    .fetch_all(pool)
    .await?;
    let stored: Vec<(String, i64)> = sqlx::query_as(
        "SELECT message_json, created_at FROM agent_history
         WHERE agent_id = ? AND from_label = 'system'
         AND message_json LIKE '%[Skill scout] detached `%'
         ORDER BY seq DESC LIMIT ?",
    )
    .bind(parent_id)
    .bind(limit)
    .fetch_all(pool)
    .await?;
    let stored = stored.into_iter().filter_map(|(json, at)| {
        let message: ChatMessage = serde_json::from_str(&json).ok()?;
        Some((message.content.first_text()?.to_owned(), at))
    });
    let detach = |(text, at): (String, i64)| {
        let rest = text.strip_prefix("[Skill scout] detached `")?;
        let (name, rationale) = rest.split_once("` — ")?;
        Some((name.to_string(), rationale.to_string(), at))
    };
    let recent = queued.into_iter().chain(stored).filter_map(detach);
    Ok(recent.take(limit as usize).collect())
}
