use crate::db::models::*;
use genai::chat::{ChatMessage, ChatRole, MessageContent};
use sqlx::SqlitePool;
use std::str::FromStr;
use tracing::warn;

use super::users::SYSTEM_USER_ID;
use super::{new_id, now};

pub(super) fn row_to_agent(r: AgentRow) -> Agent {
    let status = AgentStatus::from_str(&r.status).unwrap_or_else(|_| {
        warn!(id = %r.id, status = %r.status, "Invalid agent status, defaulting to Idle");
        AgentStatus::Idle
    });
    Agent {
        id: r.id,
        title: r.title,
        role: r.role,
        workstream: r.workstream,
        status,
        last_activity: r.last_activity,
        parent_id: r.parent_id,
        idle_timeout_secs: r.idle_timeout_secs,
        system_prompt: r.system_prompt,
        model: r.model,
        model_tier: r.model_tier,
        reasoning_effort: r.reasoning_effort,
        created_at: r.created_at,
        auto_terminate_after_callback: r.auto_terminate_after_callback != 0,
        spawn_callback_id: r.spawn_callback_id,
        ephemeral_parent_id: r.ephemeral_parent_id,
        ephemeral_history_snapshot_rowid: r.ephemeral_history_snapshot_rowid,
        error_message: r.error_message,
        is_skill_scout: r.is_skill_scout != 0,
        skill_scout_model: r.skill_scout_model,
        skill_scout_reasoning_effort: r.skill_scout_reasoning_effort,
        avatar_path: r.avatar_path,
        avatar_source_path: r.avatar_source_path,
        avatar_transform: r
            .avatar_transform
            .as_deref()
            .and_then(|s| serde_json::from_str(s).ok()),
    }
}

pub(super) const AGENT_COLUMNS: &str = "id, title, role, workstream, status, last_activity, parent_id, idle_timeout_secs, system_prompt, model, model_tier, reasoning_effort, created_at, auto_terminate_after_callback, spawn_callback_id, ephemeral_parent_id, ephemeral_history_snapshot_rowid, error_message, is_skill_scout, skill_scout_model, skill_scout_reasoning_effort, avatar_path, avatar_source_path, avatar_transform";

pub(super) const AGENT_COLUMNS_A: &str = "a.id, a.title, a.role, a.workstream, a.status, a.last_activity, a.parent_id, a.idle_timeout_secs, a.system_prompt, a.model, a.model_tier, a.reasoning_effort, a.created_at, a.auto_terminate_after_callback, a.spawn_callback_id, a.ephemeral_parent_id, a.ephemeral_history_snapshot_rowid, a.error_message, a.is_skill_scout, a.skill_scout_model, a.skill_scout_reasoning_effort, a.avatar_path, a.avatar_source_path, a.avatar_transform";

/// Max length for agent titles + user display names (single-line render cap).
pub const MAX_AGENT_TITLE_LEN: usize = 64;

/// Append a suffix within the title limit without slicing a UTF-8 codepoint.
pub fn suffixed_agent_title(base: &str, suffix: &str) -> String {
    let budget = MAX_AGENT_TITLE_LEN.saturating_sub(suffix.len());
    let mut b = base;
    if b.len() > budget {
        let mut end = budget;
        while end > 0 && !b.is_char_boundary(end) {
            end -= 1;
        }
        b = &b[..end];
    }
    format!("{}{}", b.trim_end(), suffix)
}

/// Reject empty, oversized or control-bearing titles; uniqueness is separate.
pub fn validate_agent_title(title: &str) -> Result<(), String> {
    let trimmed = title.trim();
    if trimmed.is_empty() {
        return Err("name cannot be empty or whitespace-only".to_string());
    }
    if title != trimmed {
        return Err("name cannot have leading or trailing whitespace".to_string());
    }
    if title.len() > MAX_AGENT_TITLE_LEN {
        return Err(format!(
            "name cannot exceed {} characters (got {})",
            MAX_AGENT_TITLE_LEN,
            title.len()
        ));
    }
    if title.chars().any(|c| c.is_control()) {
        return Err(
            "name cannot contain control characters (newlines, tabs, null bytes)".to_string(),
        );
    }
    Ok(())
}

/// True iff an active non-fork agent already holds this title (ASCII case-insensitive). The
/// single source for the agent-title uniqueness invariant (partial unique
/// index is the race-safe backstop); callers layer their own error messages.
pub(super) async fn active_agent_title_taken(
    pool: &SqlitePool,
    name: &str,
) -> Result<bool, sqlx::Error> {
    let existing: Option<(String,)> = sqlx::query_as(
        "SELECT id FROM agents
         WHERE title = ? COLLATE NOCASE AND status != 'terminated' AND ephemeral_parent_id IS NULL
         LIMIT 1",
    )
    .bind(name)
    .fetch_optional(pool)
    .await?;
    Ok(existing.is_some())
}

/// Check the agent-name namespace for a collision (active non-fork agents +
/// users), giving a descriptive error before the SQL constraint fires. Not
/// itself race-safe — the DB's unique index/constraint is the backstop.
pub async fn check_agent_name_available(pool: &SqlitePool, name: &str) -> Result<(), String> {
    check_agent_name_available_except(pool, name, None).await
}

pub async fn check_agent_name_available_except(
    pool: &SqlitePool,
    name: &str,
    exclude_id: Option<&str>,
) -> Result<(), String> {
    // Reserve `system` (case-insensitive): the sentinel system user owns
    // BYOK credentials; an agent shadowing it would confuse senders.
    if name.eq_ignore_ascii_case(SYSTEM_USER_ID) {
        return Err("'system' is a reserved name".to_string());
    }
    // Active non-fork agent collision.
    let agent_exists: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM agents WHERE title = ? COLLATE NOCASE
         AND status != 'terminated' AND ephemeral_parent_id IS NULL AND (? IS NULL OR id != ?))",
    )
    .bind(name)
    .bind(exclude_id)
    .bind(exclude_id)
    .fetch_one(pool)
    .await
    .map_err(|e| format!("db error checking agent-name availability: {}", e))?;
    if agent_exists {
        return Err(format!(
            "an active agent named '{}' already exists; pick a different name",
            name
        ));
    }
    // User collision (cross-namespace).
    let user_exists: Option<(String,)> =
        sqlx::query_as("SELECT id FROM users WHERE display_name = ? COLLATE NOCASE LIMIT 1")
            .bind(name)
            .fetch_optional(pool)
            .await
            .map_err(|e| format!("db error checking user-name collision: {}", e))?;
    if user_exists.is_some() {
        return Err(format!(
            "a user named '{}' exists; agent names must not collide with user display names",
            name
        ));
    }
    Ok(())
}

/// Bool-returning counterpart to `check_agent_name_available`, for retry
/// loops that must distinguish "name taken" from "DB error". Same three
/// namespaces (reserved `system`, active non-fork agents, user display names).
pub async fn is_agent_name_available(pool: &SqlitePool, name: &str) -> Result<bool, sqlx::Error> {
    if name.eq_ignore_ascii_case(SYSTEM_USER_ID) {
        return Ok(false);
    }
    if active_agent_title_taken(pool, name).await? {
        return Ok(false);
    }
    let user_exists: Option<(String,)> =
        sqlx::query_as("SELECT id FROM users WHERE display_name = ? COLLATE NOCASE LIMIT 1")
            .bind(name)
            .fetch_optional(pool)
            .await?;
    Ok(user_exists.is_none())
}

pub(super) async fn agent_name_available_on(
    connection: &mut sqlx::SqliteConnection,
    name: &str,
    exclude_id: Option<&str>,
) -> Result<bool, sqlx::Error> {
    if name.eq_ignore_ascii_case(SYSTEM_USER_ID) {
        return Ok(false);
    }
    sqlx::query_scalar(
        "SELECT NOT EXISTS(SELECT 1 FROM agents WHERE title = ? COLLATE NOCASE
         AND status != 'terminated' AND ephemeral_parent_id IS NULL AND (? IS NULL OR id != ?))
         AND NOT EXISTS(SELECT 1 FROM users WHERE display_name = ? COLLATE NOCASE)",
    )
    .bind(name)
    .bind(exclude_id)
    .bind(exclude_id)
    .bind(name)
    .fetch_one(connection)
    .await
}

fn name_collision() -> sqlx::Error {
    super::users::name_collision("agents.title")
}

pub async fn create_agent(
    pool: &SqlitePool,
    title: &str,
    role: Option<&str>,
    parent_id: Option<&str>,
    idle_timeout_secs: Option<i64>,
    system_prompt: Option<&str>,
    model: Option<&str>,
    reasoning_effort: Option<&str>,
    auto_terminate_after_callback: bool,
) -> Result<Agent, sqlx::Error> {
    create_agent_with_model_tier(
        pool,
        title,
        role,
        parent_id,
        idle_timeout_secs,
        system_prompt,
        model,
        None,
        reasoning_effort,
        auto_terminate_after_callback,
    )
    .await
}

pub async fn create_agent_with_model_tier(
    pool: &SqlitePool,
    title: &str,
    role: Option<&str>,
    parent_id: Option<&str>,
    idle_timeout_secs: Option<i64>,
    system_prompt: Option<&str>,
    model: Option<&str>,
    model_tier: Option<&str>,
    reasoning_effort: Option<&str>,
    auto_terminate_after_callback: bool,
) -> Result<Agent, sqlx::Error> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    if !agent_name_available_on(&mut tx, title, None).await? {
        return Err(name_collision());
    }
    let id = new_id();
    let ts = now();

    sqlx::query(
        "INSERT INTO agents (id, title, role, workstream, status, last_activity, parent_id, idle_timeout_secs, system_prompt, model, model_tier, reasoning_effort, created_at, auto_terminate_after_callback)
         VALUES (?, ?, ?, NULL, 'idle', ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(title)
    .bind(role)
    .bind(ts)
    .bind(parent_id)
    .bind(idle_timeout_secs)
    .bind(system_prompt)
    .bind(model)
    .bind(model_tier)
    .bind(reasoning_effort)
    .bind(ts)
    .bind(auto_terminate_after_callback as i64)
    .execute(&mut *tx)
    .await?;

    tx.commit().await?;
    Ok(Agent {
        id,
        title: title.to_string(),
        role: role.map(String::from),
        workstream: None,
        status: AgentStatus::Idle,
        last_activity: ts,
        parent_id: parent_id.map(String::from),
        idle_timeout_secs,
        system_prompt: system_prompt.map(String::from),
        model: model.map(String::from),
        model_tier: model_tier.map(String::from),
        reasoning_effort: reasoning_effort.map(String::from),
        created_at: ts,
        auto_terminate_after_callback,
        spawn_callback_id: None,
        ephemeral_parent_id: None,
        ephemeral_history_snapshot_rowid: None,
        error_message: None,
        is_skill_scout: false,
        skill_scout_model: None,
        skill_scout_reasoning_effort: None,
        avatar_path: None,
        avatar_source_path: None,
        avatar_transform: None,
    })
}

/// Count live (non-terminated) persistent (non-ephemeral) agents — what the
/// cap enforces against. Ephemeral forks are excluded so they can't churn it.
pub async fn count_persistent_agents(pool: &SqlitePool) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT COUNT(*) FROM agents WHERE ephemeral_parent_id IS NULL AND status != 'terminated'",
    )
    .fetch_one(pool)
    .await
}

/// Check whether one more persistent agent fits under the configured cap.
/// Soft rail, not transactional: a concurrent insert can race between this
/// check and `create_agent`.
pub async fn check_persistent_agent_cap(
    pool: &SqlitePool,
    max: usize,
) -> Result<(), AgentCapError> {
    let current = count_persistent_agents(pool).await? as usize;
    if current >= max {
        return Err(AgentCapError::Reached { current, max });
    }
    Ok(())
}

#[derive(Debug, thiserror::Error)]
pub enum AgentCapError {
    #[error("Database error: {0}")]
    Database(#[from] sqlx::Error),
    #[error("Agent cap reached: {current} active persistent agents (max {max}). Terminate an existing agent to make room.")]
    Reached { current: usize, max: usize },
}

/// Create an ephemeral fork: inherits the parent's history virtually via
/// `ephemeral_history_snapshot_rowid`, auto-terminates when its spawn
/// callback resolves; caller sets `spawn_callback_id` after creating it.
pub async fn create_ephemeral_agent<'e, E>(
    pool: E,
    title: &str,
    role: Option<&str>,
    parent_id: Option<&str>,
    system_prompt: Option<&str>,
    model: Option<&str>,
    reasoning_effort: Option<&str>,
    workstream: Option<&str>,
    ephemeral_parent_id: &str,
    ephemeral_history_snapshot_rowid: Option<i64>,
) -> Result<Agent, sqlx::Error>
where
    E: sqlx::Executor<'e, Database = sqlx::Sqlite>,
{
    create_ephemeral_agent_with_model_tier(
        pool,
        title,
        role,
        parent_id,
        system_prompt,
        model,
        None,
        reasoning_effort,
        workstream,
        ephemeral_parent_id,
        ephemeral_history_snapshot_rowid,
    )
    .await
}

pub async fn create_ephemeral_agent_with_model_tier<'e, E>(
    pool: E,
    title: &str,
    role: Option<&str>,
    parent_id: Option<&str>,
    system_prompt: Option<&str>,
    model: Option<&str>,
    model_tier: Option<&str>,
    reasoning_effort: Option<&str>,
    workstream: Option<&str>,
    ephemeral_parent_id: &str,
    ephemeral_history_snapshot_rowid: Option<i64>,
) -> Result<Agent, sqlx::Error>
where
    E: sqlx::Executor<'e, Database = sqlx::Sqlite>,
{
    let id = new_id();
    let ts = now();

    sqlx::query(
        "INSERT INTO agents (id, title, role, workstream, status, last_activity, parent_id, idle_timeout_secs, system_prompt, model, model_tier, reasoning_effort, created_at, auto_terminate_after_callback, ephemeral_parent_id, ephemeral_history_snapshot_rowid)
         VALUES (?, ?, ?, ?, 'idle', ?, ?, 0, ?, ?, ?, ?, ?, 1, ?, ?)",
    )
    .bind(&id)
    .bind(title)
    .bind(role)
    .bind(workstream)
    .bind(ts)
    .bind(parent_id)
    .bind(system_prompt)
    .bind(model)
    .bind(model_tier)
    .bind(reasoning_effort)
    .bind(ts)
    .bind(ephemeral_parent_id)
    .bind(ephemeral_history_snapshot_rowid)
    .execute(pool)
    .await?;

    Ok(Agent {
        id,
        title: title.to_string(),
        role: role.map(String::from),
        workstream: workstream.map(String::from),
        status: AgentStatus::Idle,
        last_activity: ts,
        parent_id: parent_id.map(String::from),
        idle_timeout_secs: Some(0),
        system_prompt: system_prompt.map(String::from),
        model: model.map(String::from),
        model_tier: model_tier.map(String::from),
        reasoning_effort: reasoning_effort.map(String::from),
        created_at: ts,
        auto_terminate_after_callback: true,
        spawn_callback_id: None,
        ephemeral_parent_id: Some(ephemeral_parent_id.to_string()),
        ephemeral_history_snapshot_rowid,
        error_message: None,
        is_skill_scout: false,
        skill_scout_model: None,
        skill_scout_reasoning_effort: None,
        avatar_path: None,
        avatar_source_path: None,
        avatar_transform: None,
    })
}

/// Whether a history row is the fork's own ephemeral notice. Matched by
/// opening sentence: the row was written by whatever binary spawned the fork,
/// which may predate a reword.
fn is_fork_notice(message_json: &str) -> bool {
    let Ok(msg) = serde_json::from_str::<ChatMessage>(message_json) else {
        return false;
    };
    if msg.role != ChatRole::System {
        return false;
    }
    msg.content.iter().any(|part| {
        part.as_text().is_some_and(|text| {
            crate::fork_guidance::FORK_GUIDANCE_PREFIXES
                .iter()
                .any(|prefix| text.trim_start().starts_with(prefix))
        })
    })
}

/// Skill and scout seeds carry the procedure the promoted agent still needs,
/// so only their one-turn sentence is cut. `None` when nothing matched.
fn strip_one_turn_sentence(message_json: &str) -> Option<String> {
    use crate::fork_guidance::{SCOUT_BRIEF_EPHEMERAL_LINE, SKILL_SEED_EPHEMERAL_LINE};

    let Ok(mut msg) = serde_json::from_str::<ChatMessage>(message_json) else {
        return None;
    };
    if msg.role != ChatRole::System {
        return None;
    }
    let mut changed = false;
    let parts: Vec<genai::chat::ContentPart> = std::mem::take(&mut msg.content)
        .into_iter()
        .map(|part| {
            let genai::chat::ContentPart::Text(text) = &part else {
                return part;
            };
            let mut cut = text.clone();
            for line in [SKILL_SEED_EPHEMERAL_LINE, SCOUT_BRIEF_EPHEMERAL_LINE] {
                if cut.contains(line) {
                    cut = cut.replace(line, "");
                    changed = true;
                }
            }
            if changed {
                genai::chat::ContentPart::Text(cut.replace("\n\n\n", "\n\n"))
            } else {
                part
            }
        })
        .collect();
    if !changed {
        return None;
    }
    msg.content = MessageContent::from_parts(parts);
    serde_json::to_string(&msg).ok()
}

/// Materialize an ephemeral fork into a persistent agent: copies its
/// effective conversation into fresh settled rows, retaining queued-message
/// linkage as attachment provenance even after source history is compacted.
/// Caller pre-checks revivable shape + name availability.
pub async fn materialize_persistent_fork(
    pool: &SqlitePool,
    fork: &Agent,
    new_title: &str,
) -> Result<Agent, sqlx::Error> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let agent = materialize_fork_on(&mut tx, fork, new_title, false).await?;
    tx.commit().await?;
    Ok(agent)
}

pub(super) async fn materialize_fork_on(
    conn: &mut sqlx::SqliteConnection,
    fork: &Agent,
    new_title: &str,
    same_level: bool,
) -> Result<Agent, sqlx::Error> {
    let new_agent_id = new_id();
    let ts = now();
    let source_id = fork.ephemeral_parent_id.as_deref();

    // Source rows survive termination (soft-delete), so a terminated source
    // still yields its config; only a hard-deleted one falls back to the fork.
    let source = match source_id {
        Some(sid) => get_agent(&mut *conn, sid).await?,
        None => None,
    };
    let cfg = source.as_ref().unwrap_or(fork);

    if !agent_name_available_on(&mut *conn, new_title, None).await? {
        return Err(name_collision());
    }

    // Side-Ask promotion is a same-level conversation; other fork kinds
    // retain their existing source lineage.
    let parent_id = if same_level {
        cfg.parent_id.as_deref()
    } else {
        source_id
    };
    sqlx::query(
        "INSERT INTO agents (id, title, role, workstream, status, last_activity, parent_id, idle_timeout_secs, system_prompt, model, model_tier, reasoning_effort, created_at, auto_terminate_after_callback, avatar_path, avatar_source_path, avatar_transform)
         VALUES (?, ?, ?, ?, 'idle', ?, ?, 0, ?, ?, ?, ?, ?, 0, ?, ?, ?)",
    )
    .bind(&new_agent_id)
    .bind(new_title)
    .bind(&cfg.role)
    .bind(&cfg.workstream)
    .bind(ts)
    .bind(parent_id)
    .bind(&cfg.system_prompt)
    .bind(&cfg.model)
    .bind(&cfg.model_tier)
    .bind(&cfg.reasoning_effort)
    .bind(ts)
    .bind(&cfg.avatar_path)
    .bind(&cfg.avatar_source_path)
    .bind(
        cfg.avatar_transform
            .as_ref()
            .map(|t| serde_json::to_string(t).unwrap_or_default()),
    )
    .execute(&mut *conn)
    .await?;

    // (1) Source rows up to the snapshot, trimmed of any trailing non-self
    // dangling prompt (same rule as the fork's read path).
    let mut rows: Vec<(String, Option<String>, Option<String>, i64, Option<String>)> = Vec::new();
    if let (Some(src), Some(snap)) = (source_id, fork.ephemeral_history_snapshot_rowid) {
        let mut parent_rows: Vec<(String, Option<String>, Option<String>, i64, Option<String>)> =
            sqlx::query_as(
                "SELECT message_json, message_id, from_label, created_at, origin FROM agent_history
             WHERE agent_id = ? AND rowid <= ? ORDER BY rowid ASC",
            )
            .bind(src)
            .bind(snap)
            .fetch_all(&mut *conn)
            .await?;
        while let Some((_, _, label, _, _)) = parent_rows.last() {
            match label.as_deref() {
                Some("self") | Some("system") => break,
                _ => {
                    parent_rows.pop();
                }
            }
        }
        rows.append(&mut parent_rows);
    }

    // (2) The fork's own rows, minus its "you will terminate" notice — the one
    // row promotion falsifies. Other `system` rows stay: a mid-turn compaction
    // collapses the whole turn into one system summary row.
    let own_rows: Vec<(String, Option<String>, Option<String>, i64, Option<String>)> =
        sqlx::query_as(
            "SELECT message_json, message_id, from_label, created_at, origin FROM agent_history
         WHERE agent_id = ? ORDER BY rowid ASC",
        )
        .bind(&fork.id)
        .fetch_all(&mut *conn)
        .await?;
    rows.extend(
        own_rows
            .into_iter()
            .filter(|(json, _, _, _, _)| !is_fork_notice(json))
            .map(|(json, message_id, from_label, created_at, origin)| {
                let json = strip_one_turn_sentence(&json).unwrap_or(json);
                (json, message_id, from_label, created_at, origin)
            }),
    );

    // (3) Final `system` row: continuation notice, last by rowid (the order
    // history is read in), replacing the dropped one.
    let notice = ChatMessage {
        role: ChatRole::System,
        content: MessageContent::from_text(crate::fork_guidance::continuation_notice(
            source.as_ref().map(|s| s.title.as_str()),
        )),
        options: None,
    };
    let notice_json = serde_json::to_string(&notice).map_err(|e| {
        sqlx::Error::Protocol(format!("continuation notice serialization failed: {e}"))
    })?;
    rows.push((
        notice_json,
        None,
        Some("system".to_string()),
        ts,
        Some("runtime".to_string()),
    ));

    for (json, message_id, from_label, created_at, origin) in rows {
        sqlx::query(
            "INSERT INTO agent_history (id, agent_id, message_json, message_id, from_label, created_at, origin)
             VALUES (?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(new_id())
        .bind(&new_agent_id)
        .bind(&json)
        .bind(&message_id)
        .bind(&from_label)
        .bind(created_at)
        .bind(origin)
        .execute(&mut *conn)
        .await?;
    }

    if same_level {
        // Persistent agents resolve integrations/skills by their own id (no
        // ephemeral-parent lookup), so attachments must be real copied rows.
        // Tool kinds only: triggers (schedule/webhook/watcher) fire every attached
        // agent, so copying them would double autonomous fires and spend.
        let integration_ids: Vec<(String,)> = sqlx::query_as(
            "SELECT ai.integration_id FROM agent_integrations ai
         JOIN integrations i ON i.id = ai.integration_id
         WHERE ai.agent_id = ? AND i.kind IN ('http', 'mcp')",
        )
        .bind(&cfg.id)
        .fetch_all(&mut *conn)
        .await?;
        for (integration_id,) in integration_ids {
            sqlx::query(
                "INSERT INTO agent_integrations (id, agent_id, integration_id, created_at)
             VALUES (?, ?, ?, ?)",
            )
            .bind(new_id())
            .bind(&new_agent_id)
            .bind(&integration_id)
            .bind(ts)
            .execute(&mut *conn)
            .await?;
        }
        sqlx::query(
        "INSERT INTO agent_skills (agent_id, skill_name, attached_at, attached_by, last_used_at, use_count)
         SELECT ?, skill_name, attached_at, attached_by, last_used_at, use_count
         FROM agent_skills WHERE agent_id = ?",
    )
    .bind(&new_agent_id)
    .bind(&cfg.id)
    .execute(&mut *conn)
    .await?;
    }

    Ok(Agent {
        id: new_agent_id,
        title: new_title.to_string(),
        role: cfg.role.clone(),
        workstream: cfg.workstream.clone(),
        status: AgentStatus::Idle,
        last_activity: ts,
        parent_id: parent_id.map(String::from),
        idle_timeout_secs: Some(0),
        system_prompt: cfg.system_prompt.clone(),
        model: cfg.model.clone(),
        model_tier: cfg.model_tier.clone(),
        reasoning_effort: cfg.reasoning_effort.clone(),
        created_at: ts,
        auto_terminate_after_callback: false,
        spawn_callback_id: None,
        ephemeral_parent_id: None,
        ephemeral_history_snapshot_rowid: None,
        error_message: None,
        is_skill_scout: false,
        skill_scout_model: None,
        skill_scout_reasoning_effort: None,
        avatar_path: cfg.avatar_path.clone(),
        avatar_source_path: cfg.avatar_source_path.clone(),
        avatar_transform: cfg.avatar_transform,
    })
}

/// Duplicate a live persistent agent: config + avatar copied, settled
/// history copied into `message_id = NULL` rows (trailing non-self dangling
/// prompt trimmed — its message isn't copied) plus a duplicate notice, and
/// integration/skill attachments cloned so the copy keeps its toolset.
/// `up_to_seq` bounds the copy to rows with `seq <= up_to_seq` (the trim
/// still applies at the cutoff); `None` copies everything.
/// Caller pre-checks live-persistent shape + name availability.
pub async fn duplicate_persistent_agent(
    pool: &SqlitePool,
    source: &Agent,
    new_title: &str,
    up_to_seq: Option<i64>,
) -> Result<Agent, sqlx::Error> {
    let new_agent_id = new_id();
    let ts = now();

    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    if !agent_name_available_on(&mut tx, new_title, None).await? {
        return Err(name_collision());
    }

    // parent_id = the source (lineage). Config binds from the caller's fetched
    // struct — the row written, the 201 body, and the SSE payload must agree
    // even when the source is concurrently updated mid-request.
    sqlx::query(
        "INSERT INTO agents (id, title, role, workstream, status, last_activity, parent_id, idle_timeout_secs, system_prompt, model, model_tier, reasoning_effort, created_at, auto_terminate_after_callback, skill_scout_model, skill_scout_reasoning_effort, avatar_path, avatar_source_path, avatar_transform)
         VALUES (?, ?, ?, ?, 'idle', ?, ?, ?, ?, ?, ?, ?, ?, 0, ?, ?, ?, ?, ?)",
    )
    .bind(&new_agent_id)
    .bind(new_title)
    .bind(&source.role)
    .bind(&source.workstream)
    .bind(ts)
    .bind(&source.id)
    .bind(source.idle_timeout_secs)
    .bind(&source.system_prompt)
    .bind(&source.model)
    .bind(&source.model_tier)
    .bind(&source.reasoning_effort)
    .bind(ts)
    .bind(&source.skill_scout_model)
    .bind(&source.skill_scout_reasoning_effort)
    .bind(&source.avatar_path)
    .bind(&source.avatar_source_path)
    .bind(
        source
            .avatar_transform
            .as_ref()
            .map(|t| serde_json::to_string(t).unwrap_or_default()),
    )
    .execute(&mut *tx)
    .await?;

    let mut rows: Vec<(String, Option<String>, Option<String>, i64, Option<String>)> =
        sqlx::query_as(
            "SELECT message_json, message_id, from_label, created_at, origin FROM agent_history
         WHERE agent_id = ? AND (? IS NULL OR rowid <= ?) ORDER BY rowid ASC",
        )
        .bind(&source.id)
        .bind(up_to_seq)
        .bind(up_to_seq)
        .fetch_all(&mut *tx)
        .await?;
    // Same rule as the fork read path: a trailing non-self prompt belongs to
    // an in-flight message the copy never receives.
    while let Some((_, _, label, _, _)) = rows.last() {
        match label.as_deref() {
            Some("self") | Some("system") => break,
            _ => {
                rows.pop();
            }
        }
    }

    let notice = ChatMessage {
        role: ChatRole::System,
        content: MessageContent::from_text(crate::fork_guidance::duplicate_notice(&source.title)),
        options: None,
    };
    let notice_json = serde_json::to_string(&notice).map_err(|e| {
        sqlx::Error::Protocol(format!("duplicate notice serialization failed: {e}"))
    })?;

    for (json, message_id, from_label, created_at, origin) in
        rows.into_iter().chain(std::iter::once((
            notice_json,
            None,
            Some("system".to_string()),
            ts,
            Some("runtime".to_string()),
        )))
    {
        sqlx::query(
            "INSERT INTO agent_history (id, agent_id, message_json, message_id, from_label, created_at, origin)
             VALUES (?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(new_id())
        .bind(&new_agent_id)
        .bind(&json)
        .bind(&message_id)
        .bind(&from_label)
        .bind(created_at)
        .bind(origin)
        .execute(&mut *tx)
        .await?;
    }

    // Persistent agents resolve integrations/skills by their own id (no
    // ephemeral-parent lookup), so attachments must be real copied rows.
    // Tool kinds only: triggers (schedule/webhook/watcher) fire every attached
    // agent, so copying them would double autonomous fires and spend.
    let integration_ids: Vec<(String,)> = sqlx::query_as(
        "SELECT ai.integration_id FROM agent_integrations ai
         JOIN integrations i ON i.id = ai.integration_id
         WHERE ai.agent_id = ? AND i.kind IN ('http', 'mcp')",
    )
    .bind(&source.id)
    .fetch_all(&mut *tx)
    .await?;
    for (integration_id,) in integration_ids {
        sqlx::query(
            "INSERT INTO agent_integrations (id, agent_id, integration_id, created_at)
             VALUES (?, ?, ?, ?)",
        )
        .bind(new_id())
        .bind(&new_agent_id)
        .bind(&integration_id)
        .bind(ts)
        .execute(&mut *tx)
        .await?;
    }
    sqlx::query(
        "INSERT INTO agent_skills (agent_id, skill_name, attached_at, attached_by, last_used_at, use_count)
         SELECT ?, skill_name, attached_at, attached_by, last_used_at, use_count
         FROM agent_skills WHERE agent_id = ?",
    )
    .bind(&new_agent_id)
    .bind(&source.id)
    .execute(&mut *tx)
    .await?;

    tx.commit().await?;

    Ok(Agent {
        id: new_agent_id,
        title: new_title.to_string(),
        role: source.role.clone(),
        workstream: source.workstream.clone(),
        status: AgentStatus::Idle,
        last_activity: ts,
        parent_id: Some(source.id.clone()),
        idle_timeout_secs: source.idle_timeout_secs,
        system_prompt: source.system_prompt.clone(),
        model: source.model.clone(),
        model_tier: source.model_tier.clone(),
        reasoning_effort: source.reasoning_effort.clone(),
        created_at: ts,
        auto_terminate_after_callback: false,
        spawn_callback_id: None,
        ephemeral_parent_id: None,
        ephemeral_history_snapshot_rowid: None,
        error_message: None,
        is_skill_scout: false,
        skill_scout_model: source.skill_scout_model.clone(),
        skill_scout_reasoning_effort: source.skill_scout_reasoning_effort.clone(),
        avatar_path: source.avatar_path.clone(),
        avatar_source_path: source.avatar_source_path.clone(),
        avatar_transform: source.avatar_transform,
    })
}

/// Mark an ephemeral agent as a skill scout (grants the `create_skill`
/// carve-out at tool dispatch). Idempotent.
pub async fn mark_skill_scout(pool: &SqlitePool, agent_id: &str) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE agents SET is_skill_scout = 1 WHERE id = ?")
        .bind(agent_id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Skill-scout spawn inputs `(model_override, effort_override, agent_effort)`,
/// one fresh read so all three see any mid-turn PUT. `None` model = config
/// default; `None` effort override = inherit `agent_effort`.
pub async fn get_skill_scout_overrides(
    pool: &SqlitePool,
    agent_id: &str,
) -> Result<(Option<String>, Option<String>, Option<String>), sqlx::Error> {
    let row: Option<(Option<String>, Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT skill_scout_model, skill_scout_reasoning_effort, reasoning_effort \
         FROM agents WHERE id = ?",
    )
    .bind(agent_id)
    .fetch_optional(pool)
    .await?;
    Ok(row.unwrap_or((None, None, None)))
}

/// True if a live skill-scout fork exists for this parent — the overlap-skip
/// gate that prevents concurrent scouts; self-releases on scout termination.
pub async fn has_live_skill_scout(pool: &SqlitePool, parent_id: &str) -> Result<bool, sqlx::Error> {
    let row: Option<(i64,)> = sqlx::query_as(
        "SELECT 1 FROM agents WHERE ephemeral_parent_id = ? AND is_skill_scout = 1 \
         AND status != 'terminated' LIMIT 1",
    )
    .bind(parent_id)
    .fetch_optional(pool)
    .await?;
    Ok(row.is_some())
}

/// The runtime-created spawn callback, not the title or inherited prompt, identifies
/// a Tool Scout. No parent authority is conferred after either endpoint closes.
pub async fn live_tool_scout_parent<'e>(
    executor: impl sqlx::Executor<'e, Database = sqlx::Sqlite>,
    scout_id: &str,
) -> Result<Option<String>, sqlx::Error> {
    sqlx::query_scalar("SELECT p.id FROM agents s JOIN agents p ON p.id = s.ephemeral_parent_id
        JOIN callbacks c ON c.id = s.spawn_callback_id
        WHERE s.id = ? AND s.is_skill_scout = 0 AND s.status IN ('idle', 'executing')
        AND p.ephemeral_parent_id IS NULL AND p.status != 'terminated'
        AND c.status = 'pending' AND c.to_agent = s.id AND c.sender_kind = 'system' AND c.purpose = 'tool_scout'")
        .bind(scout_id).fetch_optional(executor).await
}

pub async fn has_live_tool_scout(pool: &SqlitePool, parent_id: &str) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM agents s JOIN callbacks c ON c.id = s.spawn_callback_id
        WHERE s.ephemeral_parent_id = ? AND s.status != 'terminated' AND c.to_agent = s.id
        AND c.sender_kind = 'system' AND c.purpose = 'tool_scout')",
    )
    .bind(parent_id)
    .fetch_one(pool)
    .await
}

/// True iff the agent's shape is revival-compatible: ephemeral forks never
/// are, and a missing agent returns `Ok(false)`.
pub async fn is_revivable(pool: &SqlitePool, agent_id: &str) -> Result<bool, sqlx::Error> {
    let agent = get_agent(pool, agent_id).await?;
    match agent {
        Some(a) => Ok(a.ephemeral_parent_id.is_none()),
        None => Ok(false),
    }
}

/// Pin the spawn callback that triggers auto-termination when it resolves.
pub async fn set_agent_spawn_callback_id<'e, E>(
    executor: E,
    agent_id: &str,
    callback_id: &str,
) -> Result<(), sqlx::Error>
where
    E: sqlx::Executor<'e, Database = sqlx::Sqlite>,
{
    sqlx::query("UPDATE agents SET spawn_callback_id = ? WHERE id = ?")
        .bind(callback_id)
        .bind(agent_id)
        .execute(executor)
        .await?;
    Ok(())
}

/// Find a non-terminated agent by exact title (send-by-title fallback).
pub async fn get_agent_by_title(
    pool: &SqlitePool,
    title: &str,
) -> Result<Option<Agent>, sqlx::Error> {
    // At most one row: a partial unique index enforces title uniqueness across
    // active persistent agents; forks share the title but are excluded here.
    sqlx::query_as::<_, AgentRow>(&format!(
        "SELECT {AGENT_COLUMNS} FROM agents WHERE title = ? AND status != 'terminated' AND ephemeral_parent_id IS NULL LIMIT 1"
    ))
    .bind(title)
    .fetch_optional(pool)
    .await
    .map(|opt| opt.map(row_to_agent))
}

/// Active persistent agents whose ID starts with `prefix` (lowercase), up to `limit`.
pub async fn find_active_agents_by_id_prefix(
    pool: &SqlitePool,
    prefix: &str,
    limit: i64,
) -> Result<Vec<Agent>, sqlx::Error> {
    sqlx::query_as::<_, AgentRow>(&format!(
        "SELECT {AGENT_COLUMNS} FROM agents WHERE substr(id, 1, length(?1)) = ?1 AND status != 'terminated' AND ephemeral_parent_id IS NULL ORDER BY id LIMIT ?2"
    ))
    .bind(prefix)
    .bind(limit)
    .fetch_all(pool)
    .await
    .map(|rows| rows.into_iter().map(row_to_agent).collect())
}

pub async fn get_agent<'e, E>(pool: E, id: &str) -> Result<Option<Agent>, sqlx::Error>
where
    E: sqlx::Executor<'e, Database = sqlx::Sqlite>,
{
    sqlx::query_as::<_, AgentRow>(&format!("SELECT {AGENT_COLUMNS} FROM agents WHERE id = ?"))
        .bind(id)
        .fetch_optional(pool)
        .await
        .map(|opt| opt.map(row_to_agent))
}

/// Just the two ephemeral-fork columns `(parent_id, snapshot_rowid)`, avoiding
/// a full-agent load on hot paths that only need the fork bounds.
pub async fn get_agent_fork_bounds(
    pool: &SqlitePool,
    id: &str,
) -> Result<Option<(Option<String>, Option<i64>)>, sqlx::Error> {
    sqlx::query_as(
        "SELECT ephemeral_parent_id, ephemeral_history_snapshot_rowid FROM agents WHERE id = ?",
    )
    .bind(id)
    .fetch_optional(pool)
    .await
}

/// Atomic status transition; false if the agent wasn't in the `from` state.
pub async fn transition_agent_status(
    pool: &SqlitePool,
    id: &str,
    from: AgentStatus,
    to: AgentStatus,
) -> Result<bool, sqlx::Error> {
    let result =
        sqlx::query("UPDATE agents SET status = ?, last_activity = ? WHERE id = ? AND status = ?")
            .bind(to.as_str())
            .bind(now())
            .bind(id)
            .bind(from.as_str())
            .execute(pool)
            .await?;
    Ok(result.rows_affected() > 0)
}

/// Force `Terminated` from any non-terminated status. Atomic + idempotent:
/// returns false only when the agent was already terminated.
pub async fn force_terminate_agent(pool: &SqlitePool, id: &str) -> Result<bool, sqlx::Error> {
    let result =
        sqlx::query("UPDATE agents SET status = ?, last_activity = ? WHERE id = ? AND status != ?")
            .bind(AgentStatus::Terminated.as_str())
            .bind(now())
            .bind(id)
            .bind(AgentStatus::Terminated.as_str())
            .execute(pool)
            .await?;
    Ok(result.rows_affected() > 0)
}

/// Revive a terminated agent: `terminated` → `idle`, clear stale error, bump
/// `last_activity`, and clear the idle timeout (`idle_timeout_secs = 0`) so a
/// manual restore sticks — an agent the user resurrected is never auto-reaped
/// again. Collisions receive a free numbered title without changing identity.
pub async fn restore_agent(pool: &SqlitePool, id: &str) -> Result<bool, sqlx::Error> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let original: Option<String> = sqlx::query_scalar(
        "SELECT title FROM agents WHERE id = ? AND status = 'terminated' AND ephemeral_parent_id IS NULL",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(original) = original else {
        return Ok(false);
    };
    let mut title = original.clone();
    let mut suffix = 0u64;
    while !agent_name_available_on(&mut tx, &title, Some(id)).await? {
        suffix += 1;
        let ending = format!(" ({suffix})");
        let budget = MAX_AGENT_TITLE_LEN.saturating_sub(ending.len());
        let mut end = original.len().min(budget);
        while !original.is_char_boundary(end) {
            end -= 1;
        }
        title = format!("{}{}", original[..end].trim_end(), ending);
    }
    let result = sqlx::query(
        "UPDATE agents SET title = ?, status = 'idle', error_message = NULL, last_activity = ?,
             idle_timeout_secs = 0 WHERE id = ? AND status = 'terminated'",
    )
    .bind(title)
    .bind(now())
    .bind(id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(result.rows_affected() > 0)
}

/// Halt into `Errored` and persist the message. Only from a mid-turn status
/// (`Executing`/`Reconnecting`), so it can't race a concurrent terminate.
pub async fn set_agent_errored(
    pool: &SqlitePool,
    id: &str,
    error_message: &str,
) -> Result<bool, sqlx::Error> {
    let result = sqlx::query(
        "UPDATE agents SET status = 'errored', error_message = ?, last_activity = ?
         WHERE id = ? AND status IN ('executing', 'reconnecting')",
    )
    .bind(error_message)
    .bind(now())
    .bind(id)
    .execute(pool)
    .await?;
    Ok(result.rows_affected() > 0)
}

/// Clear errored state on operator retry; no-op unless status is `Errored`.
pub async fn clear_agent_error(pool: &SqlitePool, id: &str) -> Result<bool, sqlx::Error> {
    let result = sqlx::query(
        "UPDATE agents SET status = 'idle', error_message = NULL, last_activity = ?
         WHERE id = ? AND status = 'errored'",
    )
    .bind(now())
    .bind(id)
    .execute(pool)
    .await?;
    Ok(result.rows_affected() > 0)
}

pub async fn set_agent_workstream(
    pool: &SqlitePool,
    id: &str,
    workstream: Option<&str>,
) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE agents SET workstream = ?, last_activity = ? WHERE id = ?")
        .bind(workstream)
        .bind(now())
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Count agents currently mid-turn (`executing` or `reconnecting`); a
/// reconnecting agent still occupies its dispatch-concurrency slot.
pub async fn count_executing_agents(pool: &SqlitePool) -> Result<i64, sqlx::Error> {
    let row: (i64,) =
        sqlx::query_as("SELECT COUNT(*) FROM agents WHERE status IN ('executing', 'reconnecting')")
            .fetch_one(pool)
            .await?;
    Ok(row.0)
}

/// Reset agents stuck mid-turn ('executing'/'reconnecting') to 'idle' on
/// process resume (interrupted by a process death); returns the reset count.
pub async fn reset_stuck_executing_agents(pool: &SqlitePool) -> Result<u64, sqlx::Error> {
    let result = sqlx::query(
        "UPDATE agents SET status = 'idle', last_activity = ? \
         WHERE status IN ('executing', 'reconnecting')",
    )
    .bind(now())
    .execute(pool)
    .await?;
    Ok(result.rows_affected())
}

/// Turn-end flip to `Idle` from either mid-turn status; `false` means the
/// agent left the turn some other way (terminated or errored).
pub async fn transition_turn_end_to_idle(pool: &SqlitePool, id: &str) -> Result<bool, sqlx::Error> {
    let result = sqlx::query(
        "UPDATE agents SET status = 'idle', last_activity = ? \
         WHERE id = ? AND status IN ('executing', 'reconnecting')",
    )
    .bind(now())
    .bind(id)
    .execute(pool)
    .await?;
    Ok(result.rows_affected() > 0)
}

/// Skill-fork ids with a still-pending spawn callback: restart orphans (the
/// in-memory `use_skill` waiter died) that boot reap fails cleanly. Matched
/// structurally (fork + spawn_callback_id + `skill:` marker), not question text.
pub async fn pending_skill_fork_ids(pool: &SqlitePool) -> Result<Vec<String>, sqlx::Error> {
    let rows: Vec<(String,)> = sqlx::query_as(
        "SELECT DISTINCT c.to_agent \
         FROM callbacks c \
         JOIN agents a ON a.id = c.to_agent \
         WHERE c.status = 'pending' \
           AND c.question LIKE 'skill:%' \
           AND a.spawn_callback_id = c.id \
           AND a.ephemeral_parent_id IS NOT NULL",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(|(id,)| id).collect())
}

/// Ephemeral forks whose spawn-callback auto-termination can never fire:
/// errored (forks are never redispatched or retried), spawn callback never
/// pinned, spawn callback already resolved, or idle with nothing left to
/// dispatch — a fork only answers by taking a turn, and nothing pings one.
/// Boot-only: assumes stuck-executing reset ran and no fork setup is in flight.
pub async fn list_orphaned_forks(pool: &SqlitePool) -> Result<Vec<Agent>, sqlx::Error> {
    sqlx::query_as::<_, AgentRow>(&format!(
        "SELECT {AGENT_COLUMNS_A}
         FROM agents a
         WHERE a.ephemeral_parent_id IS NOT NULL
           AND a.status != 'terminated'
           AND (a.status = 'errored'
                OR a.spawn_callback_id IS NULL
                OR NOT EXISTS (
                    SELECT 1 FROM callbacks c
                    WHERE c.id = a.spawn_callback_id AND c.status = 'pending')
                OR (a.status = 'idle'
                    AND NOT EXISTS (
                        SELECT 1 FROM messages m
                        WHERE m.to_agent = a.id AND m.processed = 0)
                    AND NOT EXISTS (
                        SELECT 1 FROM callbacks o
                        WHERE o.sender_kind = 'agent' AND o.sender_id = a.id
                          AND o.status = 'pending')))"
    ))
    .fetch_all(pool)
    .await
    .map(|rows| rows.into_iter().map(row_to_agent).collect())
}

fn row_to_ready_agent(r: ReadyAgentRow) -> ReadyAgent {
    ReadyAgent {
        agent: row_to_agent(r.agent),
        user_priority: r.user_priority != 0,
    }
}

/// Find idle agents with a qualifying unprocessed message. Urgent/callback/
/// system messages bypass the workstream filter; otherwise workstream-tagged
/// agents only take messages matching their workstream. Must mirror
/// `get_next_message`'s eligibility, else ready agents dispatch to no-ops.
/// Ordered for slot contention: user-priority first (cap bypass), then any
/// urgent, then oldest-waiting message; flags aggregate eligible rows only.
fn ready_agent_query(columns: &str) -> String {
    format!(
        "SELECT {columns},
                MAX(m.urgency = 'priority' AND m.sender_kind = 'user') AS user_priority
         FROM agents a
         INNER JOIN messages m ON m.to_agent = a.id AND m.processed = 0
         WHERE a.status = 'idle'
           AND (
               m.urgency = 'priority'
               OR m.msg_type IN ('callback_response', 'callback_failed', 'callback_request', 'system')
               OR a.workstream IS NULL
               OR m.workstream = a.workstream
           )
         GROUP BY a.id
         ORDER BY user_priority DESC, MAX(m.urgency = 'priority') DESC, MIN(m.created_at) ASC"
    )
}

/// Minimal contention scan: prompts and other per-agent metadata are hydrated
/// only after selecting this tick's capped/user-priority candidate batch.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct ReadyAgentCandidate {
    pub id: String,
    pub user_priority: bool,
}

pub async fn list_ready_agent_candidates(
    pool: &SqlitePool,
) -> Result<Vec<ReadyAgentCandidate>, sqlx::Error> {
    sqlx::query_as(&ready_agent_query("a.id"))
        .fetch_all(pool)
        .await
}

pub async fn list_ready_agents(pool: &SqlitePool) -> Result<Vec<ReadyAgent>, sqlx::Error> {
    sqlx::query_as::<_, ReadyAgentRow>(&ready_agent_query(AGENT_COLUMNS_A))
        .fetch_all(pool)
        .await
        .map(|rows| rows.into_iter().map(row_to_ready_agent).collect())
}

/// Find agents eligible for auto-termination: idle past the timeout, no
/// workstream, no pending callbacks either direction, empty inbox.
pub async fn list_agents_for_termination(
    pool: &SqlitePool,
    idle_timeout_secs: u64,
) -> Result<Vec<Agent>, sqlx::Error> {
    let ts = now();
    let global_timeout = idle_timeout_secs as i64;

    // idle_timeout_secs: NULL = global default (COALESCE), 0 = immortal.
    // Callbacks are sacred: pending obligations block termination, closing the
    // processed-CallbackRequest-but-not-yet-responded race.
    sqlx::query_as::<_, AgentRow>(&format!(
        "SELECT {AGENT_COLUMNS_A}
         FROM agents a
         WHERE a.status = 'idle'
           AND a.workstream IS NULL
           AND COALESCE(a.idle_timeout_secs, ?) > 0
           AND a.last_activity < (? - COALESCE(a.idle_timeout_secs, ?))
           AND NOT EXISTS (SELECT 1 FROM messages m WHERE m.to_agent = a.id AND m.processed = 0)
           AND NOT EXISTS (SELECT 1 FROM callbacks c WHERE c.sender_kind = 'agent' AND c.sender_id = a.id AND c.status = 'pending')
           AND NOT EXISTS (SELECT 1 FROM callbacks c WHERE c.to_agent = a.id AND c.status = 'pending')"
    ))
    .bind(global_timeout)
    .bind(ts)
    .bind(global_timeout)
    .fetch_all(pool)
    .await
    .map(|rows| rows.into_iter().map(row_to_agent).collect())
}

/// Recheck the complete idle-expiry predicate while holding SQLite's writer
/// boundary. A stale scan is never permission to terminate a newly busy agent.
pub async fn claim_idle_agent_expiry(
    pool: &SqlitePool,
    id: &str,
    idle_timeout_secs: u64,
) -> Result<bool, sqlx::Error> {
    let ts = now();
    let global_timeout = idle_timeout_secs as i64;
    let result = sqlx::query(
        "UPDATE agents SET status = 'terminated', last_activity = ?
         WHERE id = ? AND status = 'idle'
           AND workstream IS NULL
           AND COALESCE(idle_timeout_secs, ?) > 0
           AND last_activity < (? - COALESCE(idle_timeout_secs, ?))
           AND NOT EXISTS (SELECT 1 FROM messages m WHERE m.to_agent = agents.id AND m.processed = 0)
           AND NOT EXISTS (SELECT 1 FROM callbacks c WHERE c.sender_kind = 'agent' AND c.sender_id = agents.id AND c.status = 'pending')
           AND NOT EXISTS (SELECT 1 FROM callbacks c WHERE c.to_agent = agents.id AND c.status = 'pending')"
    ).bind(ts).bind(id).bind(global_timeout).bind(ts).bind(global_timeout).execute(pool).await?;
    Ok(result.rows_affected() != 0)
}

/// Search live persistent agents by title/role, excluding the caller.
pub async fn search_agents(
    pool: &SqlitePool,
    title_query: Option<&str>,
    role_filter: Option<&str>,
    exclude_id: Option<&str>,
    limit: i64,
) -> Result<Vec<Agent>, sqlx::Error> {
    // Always exclude ephemeral forks: they share the target's title/role but
    // are answer-only — messages to them get lost on auto-terminate.
    let mut sql = format!(
        "SELECT {AGENT_COLUMNS} FROM agents WHERE status != 'terminated' AND ephemeral_parent_id IS NULL"
    );

    if exclude_id.is_some() {
        sql.push_str(" AND id != ?");
    }
    if title_query.is_some() {
        sql.push_str(" AND title LIKE '%' || ? || '%'");
    }
    if role_filter.is_some() {
        sql.push_str(" AND role = ?");
    }
    sql.push_str(" ORDER BY created_at DESC LIMIT ?");

    let mut query = sqlx::query_as::<_, AgentRow>(&sql);
    if let Some(id) = exclude_id {
        query = query.bind(id);
    }
    if let Some(q) = title_query {
        query = query.bind(q);
    }
    if let Some(r) = role_filter {
        query = query.bind(r);
    }
    query = query.bind(limit);

    query
        .fetch_all(pool)
        .await
        .map(|rows| rows.into_iter().map(row_to_agent).collect())
}

/// List agents by optional status filter; `None` = all non-terminated
/// (unless `include_terminated`).
pub async fn list_agents(
    pool: &SqlitePool,
    status_filter: Option<AgentStatus>,
    include_terminated: bool,
) -> Result<Vec<Agent>, sqlx::Error> {
    match status_filter {
        Some(status) => sqlx::query_as::<_, AgentRow>(&format!(
            "SELECT {AGENT_COLUMNS} FROM agents WHERE status = ? ORDER BY created_at DESC"
        ))
        .bind(status.as_str())
        .fetch_all(pool)
        .await
        .map(|rows| rows.into_iter().map(row_to_agent).collect()),
        None if include_terminated => sqlx::query_as::<_, AgentRow>(&format!(
            "SELECT {AGENT_COLUMNS} FROM agents ORDER BY created_at DESC"
        ))
        .fetch_all(pool)
        .await
        .map(|rows| rows.into_iter().map(row_to_agent).collect()),
        None => sqlx::query_as::<_, AgentRow>(&format!(
            "SELECT {AGENT_COLUMNS} FROM agents WHERE status != 'terminated' ORDER BY created_at DESC"
        ))
        .fetch_all(pool)
        .await
        .map(|rows| rows.into_iter().map(row_to_agent).collect()),
    }
}

/// Every agent row, terminated included — zero means an empty canvas, not a
/// canvas whose agents are all gone.
pub async fn count_agents(pool: &SqlitePool) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM agents")
        .fetch_one(pool)
        .await
}

/// Ids of every non-terminated agent — the keep-set for workspace reaping.
pub async fn list_live_agent_ids(pool: &SqlitePool) -> Result<Vec<String>, sqlx::Error> {
    sqlx::query_scalar::<_, String>("SELECT id FROM agents WHERE status != 'terminated'")
        .fetch_all(pool)
        .await
}

/// Fields for partial agent update. Only `Some` fields are written.
/// Double-Option fields: outer None = unchanged, Some(None) = clear to NULL.
pub struct UpdateAgentFields {
    pub title: Option<String>,
    pub role: Option<String>,
    pub idle_timeout_secs: Option<i64>,
    pub system_prompt: Option<String>,
    pub model: Option<Option<String>>,
    pub reasoning_effort: Option<Option<String>>,
    pub skill_scout_model: Option<Option<String>>,
    pub skill_scout_reasoning_effort: Option<Option<String>>,
    pub avatar_path: Option<Option<String>>,
    pub avatar_source_path: Option<Option<String>>,
    pub avatar_transform: Option<Option<AvatarTransform>>,
}

pub async fn update_agent(
    pool: &SqlitePool,
    id: &str,
    fields: &UpdateAgentFields,
) -> Result<Option<Agent>, sqlx::Error> {
    update_agent_with_model_tier(pool, id, fields, None).await
}

pub async fn update_agent_with_model_tier(
    pool: &SqlitePool,
    id: &str,
    fields: &UpdateAgentFields,
    model_tier: Option<Option<String>>,
) -> Result<Option<Agent>, sqlx::Error> {
    // A legacy explicit model write replaces any new tier binding atomically.
    let model_tier = model_tier.or_else(|| fields.model.as_ref().map(|_| None));
    let mut sets = Vec::new();
    if fields.title.is_some() {
        sets.push("title = ?");
    }
    if fields.role.is_some() {
        sets.push("role = ?");
    }
    if fields.idle_timeout_secs.is_some() {
        sets.push("idle_timeout_secs = ?");
    }
    if fields.system_prompt.is_some() {
        sets.push("system_prompt = ?");
    }
    if fields.model.is_some() {
        sets.push("model = ?");
    }
    if model_tier.is_some() {
        sets.push("model_tier = ?");
    }
    if fields.reasoning_effort.is_some() {
        sets.push("reasoning_effort = ?");
    }
    if fields.skill_scout_model.is_some() {
        sets.push("skill_scout_model = ?");
    }
    if fields.skill_scout_reasoning_effort.is_some() {
        sets.push("skill_scout_reasoning_effort = ?");
    }
    if fields.avatar_path.is_some() {
        sets.push("avatar_path = ?");
    }
    if fields.avatar_source_path.is_some() {
        sets.push("avatar_source_path = ?");
    }
    if fields.avatar_transform.is_some() {
        sets.push("avatar_transform = ?");
    }

    if sets.is_empty() {
        return get_agent(pool, id).await;
    }

    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    if let Some(title) = fields.title.as_deref() {
        let persistent: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM agents WHERE id = ? AND status != 'terminated' AND ephemeral_parent_id IS NULL)",
        ).bind(id).fetch_one(&mut *tx).await?;
        if persistent && !agent_name_available_on(&mut tx, title, Some(id)).await? {
            return Err(name_collision());
        }
    }
    let sql = format!("UPDATE agents SET {} WHERE id = ?", sets.join(", "));
    let mut query = sqlx::query(&sql);
    if let Some(t) = &fields.title {
        query = query.bind(t);
    }
    if let Some(r) = &fields.role {
        query = query.bind(r);
    }
    if let Some(t) = &fields.idle_timeout_secs {
        query = query.bind(t);
    }
    if let Some(s) = &fields.system_prompt {
        query = query.bind(s);
    }
    if let Some(inner) = &fields.model {
        query = query.bind(inner.clone());
    }
    if let Some(inner) = &model_tier {
        query = query.bind(inner.clone());
    }
    if let Some(inner) = &fields.reasoning_effort {
        query = query.bind(inner.clone());
    }
    if let Some(inner) = &fields.skill_scout_model {
        query = query.bind(inner.clone());
    }
    if let Some(inner) = &fields.skill_scout_reasoning_effort {
        query = query.bind(inner.clone());
    }
    if let Some(inner) = &fields.avatar_path {
        query = query.bind(inner.clone());
    }
    if let Some(inner) = &fields.avatar_source_path {
        query = query.bind(inner.clone());
    }
    if let Some(inner) = &fields.avatar_transform {
        // Inner None binds SQL NULL; serialization of {x,y,zoom} cannot fail.
        query = query.bind(
            inner
                .as_ref()
                .map(|t| serde_json::to_string(t).unwrap_or_default()),
        );
    }
    query = query.bind(id);

    let result = query.execute(&mut *tx).await?;
    tx.commit().await?;
    if result.rows_affected() == 0 {
        return Ok(None);
    }
    get_agent(pool, id).await
}
