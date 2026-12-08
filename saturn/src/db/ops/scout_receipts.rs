use crate::db::{AppendedHistoryRow, AttachedBy, Skill};
use genai::chat::{ChatMessage, ChatRole, MessageContent};
use sqlx::{Sqlite, SqlitePool, Transaction};

use super::{new_id, now};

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
    tx: &mut Transaction<'_, Sqlite>,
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
    .fetch_one(&mut **tx)
    .await?;
    Ok(live != 0)
}

async fn receipt(
    tx: &mut Transaction<'_, Sqlite>,
    parent_id: &str,
    action: &str,
    skill_name: &str,
    rationale: Option<&str>,
) -> Result<(ChatMessage, AppendedHistoryRow), sqlx::Error> {
    let detail = if let Some(rationale) = rationale {
        format!("[Skill scout] {action} `{skill_name}` — {rationale}")
    } else {
        format!("[Skill scout] {action} `{skill_name}`")
    };
    let message = ChatMessage {
        role: ChatRole::System,
        content: MessageContent::from_text(detail),
        options: None,
    };
    let json = serde_json::to_string(&message)
        .map_err(|e| sqlx::Error::Protocol(format!("receipt serialization failed: {e}")))?;
    let ts = now();
    let seq = sqlx::query(
        "INSERT INTO agent_history (id, agent_id, message_json, from_label, created_at, origin)
         VALUES (?, ?, ?, 'system', ?, 'runtime')",
    )
    .bind(new_id())
    .bind(parent_id)
    .bind(json)
    .bind(ts)
    .execute(&mut **tx)
    .await?
    .last_insert_rowid();
    Ok((
        message,
        AppendedHistoryRow {
            seq,
            created_at: ts,
            message_id: None,
            msg_type: None,
            origin: crate::history_projection::HistoryOrigin::Runtime,
            task_labels: Default::default(),
            integration_ids: Vec::new(),
        },
    ))
}

/// A passive recommendation: append a parent-visible receipt but never attach or wake.
pub async fn scout_recommend_skill(
    pool: &SqlitePool,
    scout: &str,
    parent: &str,
    name: &str,
    reason: &str,
) -> Result<Option<(ChatMessage, AppendedHistoryRow)>, sqlx::Error> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    if !parent_if_live(&mut tx, scout, parent).await? {
        return Ok(None);
    }
    let exists: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM skills WHERE name = ?)")
        .bind(name)
        .fetch_one(&mut *tx)
        .await?;
    if !exists {
        return Err(sqlx::Error::RowNotFound);
    }
    let row = receipt(&mut tx, parent, "recommended", name, Some(reason)).await?;
    tx.commit().await?;
    Ok(Some(row))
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
    let changed = sqlx::query(
        "INSERT INTO agent_skills (agent_id, skill_name, attached_at, attached_by, use_count)
         VALUES (?, ?, ?, 'scout', 0) ON CONFLICT(agent_id, skill_name) DO NOTHING",
    )
    .bind(parent_id)
    .bind(skill_name)
    .bind(at)
    .execute(&mut *tx)
    .await?
    .rows_affected()
        == 1;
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
        sqlx::query(
            "INSERT INTO skills (name, description, when_to_use, argument_hint,
             allowed_tools_json, source_dir, disable_model_invocation, user_invocable,
             model, effort, created_by_agent_id, created_at, updated_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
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
        .execute(&mut *tx)
        .await?;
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
    let autoattached = if creating {
        let changed = sqlx::query(
            "INSERT INTO agent_skills (agent_id, skill_name, attached_at, attached_by, use_count)
             VALUES (?, ?, ?, 'scout', 0) ON CONFLICT(agent_id, skill_name) DO NOTHING",
        )
        .bind(parent_id)
        .bind(&skill.name)
        .bind(skill.created_at)
        .execute(&mut *tx)
        .await?
        .rows_affected()
            == 1;
        changed
    } else {
        false
    };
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

pub async fn list_recent_scout_detaches(
    pool: &SqlitePool,
    parent_id: &str,
    limit: i64,
) -> Result<Vec<(String, String, i64)>, sqlx::Error> {
    let rows: Vec<(String, i64)> = sqlx::query_as(
        "SELECT message_json, created_at FROM agent_history
         WHERE agent_id = ? AND from_label = 'system'
         AND message_json LIKE '%[Skill scout] detached `%'
         ORDER BY rowid DESC LIMIT ?",
    )
    .bind(parent_id)
    .bind(limit)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .filter_map(|(json, at)| {
            let message: ChatMessage = serde_json::from_str(&json).ok()?;
            let text = message.content.first_text()?;
            let rest = text.strip_prefix("[Skill scout] detached `")?;
            let (name, rationale) = rest.split_once("` — ")?;
            Some((name.to_string(), rationale.to_string(), at))
        })
        .collect())
}
