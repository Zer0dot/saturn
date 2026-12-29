use crate::config::SkillsConfig;
use crate::context::calibration;
use crate::db::models::*;
use crate::db::returning_row;
use genai::chat::{ChatMessage, ChatRole, MessageContent};
use sqlx::sqlite::SqliteRow;
use sqlx::{FromRow, SqlitePool};
use std::collections::BTreeSet;
use std::str::FromStr;
use tracing::warn;

use super::history::{insert_notice, sent_rows, settled_rows, HistoryRevisionRow};
use super::users::SYSTEM_USER_ID;
use super::{new_id, now};
use crate::prefix::{facts, notice::tag, replay, NoticeKind};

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
        tool_scout_model: r.tool_scout_model,
        tool_scout_reasoning_effort: r.tool_scout_reasoning_effort,
        approval_scout_model: r.approval_scout_model,
        approval_scout_reasoning_effort: r.approval_scout_reasoning_effort,
        avatar_path: r.avatar_path,
        avatar_source_path: r.avatar_source_path,
        avatar_transform: r
            .avatar_transform
            .as_deref()
            .and_then(|s| serde_json::from_str(s).ok()),
    }
}

impl<'r> FromRow<'r, SqliteRow> for Agent {
    fn from_row(row: &'r SqliteRow) -> Result<Self, sqlx::Error> {
        AgentRow::from_row(row).map(row_to_agent)
    }
}

pub(super) const AGENT_COLUMNS: &str = "id, title, role, workstream, status, last_activity, parent_id, idle_timeout_secs, system_prompt, model, model_tier, reasoning_effort, created_at, auto_terminate_after_callback, spawn_callback_id, ephemeral_parent_id, ephemeral_history_snapshot_rowid, error_message, is_skill_scout, skill_scout_model, skill_scout_reasoning_effort, tool_scout_model, tool_scout_reasoning_effort, approval_scout_model, approval_scout_reasoning_effort, avatar_path, avatar_source_path, avatar_transform";

pub(super) const AGENT_COLUMNS_A: &str = "a.id, a.title, a.role, a.workstream, a.status, a.last_activity, a.parent_id, a.idle_timeout_secs, a.system_prompt, a.model, a.model_tier, a.reasoning_effort, a.created_at, a.auto_terminate_after_callback, a.spawn_callback_id, a.ephemeral_parent_id, a.ephemeral_history_snapshot_rowid, a.error_message, a.is_skill_scout, a.skill_scout_model, a.skill_scout_reasoning_effort, a.tool_scout_model, a.tool_scout_reasoning_effort, a.approval_scout_model, a.approval_scout_reasoning_effort, a.avatar_path, a.avatar_source_path, a.avatar_transform";

/// Max length for agent titles + user display names (single-line render cap).
pub const MAX_AGENT_TITLE_LEN: usize = 64;

/// Append a suffix within the title limit without slicing a UTF-8 codepoint.
pub fn suffixed_agent_title(base: &str, suffix: &str) -> String {
    let end = base.floor_char_boundary(MAX_AGENT_TITLE_LEN.saturating_sub(suffix.len()));
    format!("{}{}", base[..end].trim_end(), suffix)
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

/// True iff an active non-fork agent holds this title (ASCII case-insensitive).
pub(super) async fn active_agent_title_taken(
    pool: &SqlitePool,
    name: &str,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM agents
         WHERE title = ? COLLATE NOCASE AND status != 'terminated' AND ephemeral_parent_id IS NULL)",
    )
    .bind(name)
    .fetch_one(pool)
    .await
}

enum NameConflict {
    Reserved,
    Agent,
    User,
}

/// First collision in the shared agent/user namespace: reserved `system`,
/// active non-fork agents (minus `exclude_id`), then user display names.
async fn agent_name_conflict_on(
    connection: &mut sqlx::SqliteConnection,
    name: &str,
    exclude_id: Option<&str>,
) -> Result<Option<NameConflict>, sqlx::Error> {
    if name.eq_ignore_ascii_case(SYSTEM_USER_ID) {
        return Ok(Some(NameConflict::Reserved));
    }
    let code: i64 = sqlx::query_scalar(
        "SELECT CASE
           WHEN EXISTS(SELECT 1 FROM agents WHERE title = ? COLLATE NOCASE
             AND status != 'terminated' AND ephemeral_parent_id IS NULL
             AND (? IS NULL OR id != ?)) THEN 1
           WHEN EXISTS(SELECT 1 FROM users WHERE display_name = ? COLLATE NOCASE) THEN 2
           ELSE 0 END",
    )
    .bind(name)
    .bind(exclude_id)
    .bind(exclude_id)
    .bind(name)
    .fetch_one(connection)
    .await?;
    Ok(match code {
        1 => Some(NameConflict::Agent),
        2 => Some(NameConflict::User),
        _ => None,
    })
}

/// Descriptive pre-check of the shared agent/user namespace; writers recheck
/// under their own transaction.
pub async fn check_agent_name_available(pool: &SqlitePool, name: &str) -> Result<(), String> {
    check_agent_name_available_except(pool, name, None).await
}

pub async fn check_agent_name_available_except(
    pool: &SqlitePool,
    name: &str,
    exclude_id: Option<&str>,
) -> Result<(), String> {
    let db_err = |e: sqlx::Error| format!("db error checking agent-name availability: {}", e);
    let mut conn = pool.acquire().await.map_err(db_err)?;
    let conflict = agent_name_conflict_on(&mut conn, name, exclude_id)
        .await
        .map_err(db_err)?;
    match conflict {
        None => Ok(()),
        Some(NameConflict::Reserved) => Err("'system' is a reserved name".to_string()),
        Some(NameConflict::Agent) => Err(format!(
            "an active agent named '{}' already exists; pick a different name",
            name
        )),
        Some(NameConflict::User) => Err(format!(
            "a user named '{}' exists; agent names must not collide with user display names",
            name
        )),
    }
}

/// Like `check_agent_name_available`, keeping "taken" apart from DB errors.
pub async fn is_agent_name_available(pool: &SqlitePool, name: &str) -> Result<bool, sqlx::Error> {
    let mut conn = pool.acquire().await?;
    agent_name_available_on(&mut conn, name, None).await
}

pub(super) async fn agent_name_available_on(
    connection: &mut sqlx::SqliteConnection,
    name: &str,
    exclude_id: Option<&str>,
) -> Result<bool, sqlx::Error> {
    Ok(agent_name_conflict_on(connection, name, exclude_id)
        .await?
        .is_none())
}

fn name_collision() -> sqlx::Error {
    super::users::name_collision("agents.title")
}

pub struct NewAgent<'a> {
    pub title: &'a str,
    pub role: Option<&'a str>,
    pub parent_id: Option<&'a str>,
    pub idle_timeout_secs: Option<i64>,
    pub system_prompt: Option<&'a str>,
    pub model: Option<&'a str>,
    pub model_tier: Option<&'a str>,
    pub reasoning_effort: Option<&'a str>,
    pub auto_terminate_after_callback: bool,
}

impl<'a> NewAgent<'a> {
    pub fn new(title: &'a str) -> Self {
        Self {
            title,
            role: None,
            parent_id: None,
            idle_timeout_secs: None,
            system_prompt: None,
            model: None,
            model_tier: None,
            reasoning_effort: None,
            auto_terminate_after_callback: false,
        }
    }
}

pub async fn create_agent(pool: &SqlitePool, agent: NewAgent<'_>) -> Result<Agent, sqlx::Error> {
    let NewAgent {
        title,
        role,
        parent_id,
        idle_timeout_secs,
        system_prompt,
        model,
        model_tier,
        reasoning_effort,
        auto_terminate_after_callback,
    } = agent;
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    if !agent_name_available_on(&mut tx, title, None).await? {
        return Err(name_collision());
    }
    let ts = now();
    let agent = sqlx::query_as(&format!(
        "INSERT INTO agents (id, title, role, workstream, status, last_activity, parent_id, idle_timeout_secs, system_prompt, model, model_tier, reasoning_effort, created_at, auto_terminate_after_callback)
         VALUES (?, ?, ?, NULL, 'idle', ?, ?, ?, ?, ?, ?, ?, ?, ?) RETURNING {AGENT_COLUMNS}"
    ))
    .bind(new_id())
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
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(agent)
}

/// Live persistent agents: what the cap counts (forks never do).
pub(super) const COUNT_PERSISTENT_AGENTS: &str =
    "SELECT COUNT(*) FROM agents WHERE ephemeral_parent_id IS NULL AND status != 'terminated'";

pub async fn count_persistent_agents(pool: &SqlitePool) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar(COUNT_PERSISTENT_AGENTS)
        .fetch_one(pool)
        .await
}

/// Whether one more persistent agent fits under the cap. Soft rail: not
/// transactional with `create_agent`.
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

/// Create an ephemeral fork that sees the parent's history up to the snapshot
/// rowid and auto-terminates on its spawn callback, which the caller pins.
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
    E: sqlx::Acquire<'e, Database = sqlx::Sqlite>,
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
    E: sqlx::Acquire<'e, Database = sqlx::Sqlite>,
{
    let ts = now();
    let sql = format!(
        "INSERT INTO agents (id, title, role, workstream, status, last_activity, parent_id, idle_timeout_secs, system_prompt, model, model_tier, reasoning_effort, created_at, auto_terminate_after_callback, ephemeral_parent_id, ephemeral_history_snapshot_rowid)
         VALUES (?, ?, ?, ?, 'idle', ?, ?, 0, ?, ?, ?, ?, ?, 1, ?, ?) RETURNING {AGENT_COLUMNS}"
    );
    let insert = sqlx::query_as(&sql)
        .bind(new_id())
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
        .bind(ephemeral_history_snapshot_rowid);
    let mut tx = pool.begin().await?;
    let fork: Agent = returning_row(insert, &mut *tx)
        .await?
        .ok_or(sqlx::Error::RowNotFound)?;
    // Isolated runs and public Ask projections inherit no private replay.
    if ephemeral_history_snapshot_rowid.is_some() {
        super::thinking_exclusions::inherit(&mut tx, ephemeral_parent_id, &fork.id).await?;
    }
    tx.commit().await?;
    Ok(fork)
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
fn strip_one_turn_sentence(message_json: &str, runtime_seed: bool) -> Option<String> {
    use crate::fork_guidance::{SCOUT_BRIEF_EPHEMERAL_LINE, SKILL_SEED_EPHEMERAL_LINE};

    let Ok(mut msg) = serde_json::from_str::<ChatMessage>(message_json) else {
        return None;
    };
    // Scout seeds use the conversational role on the wire. Never rewrite
    // actual inbound messages, even if they quote the same procedure.
    if !(msg.role == ChatRole::System || (runtime_seed && msg.role == ChatRole::User)) {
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

/// Materialize an ephemeral fork into a persistent agent with its effective
/// conversation copied into owned rows. Caller pre-checks shape and name.
pub async fn materialize_persistent_fork(
    pool: &SqlitePool,
    config: &SkillsConfig,
    fork: &Agent,
    new_title: &str,
) -> Result<Agent, sqlx::Error> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let agent = materialize_fork_on(&mut tx, config, fork, new_title, false).await?;
    tx.commit().await?;
    Ok(agent)
}

/// Continues the epoch of `from` in its copy `to`, so that the prompt sent
/// stays as it is, unless an edit of its instructions has ended it. Returns
/// what that prompt does not say of `to`'s instructions, for a notice.
pub(super) async fn continue_prefix(
    conn: &mut sqlx::SqliteConnection,
    from: &str,
    to: &str,
) -> Result<String, sqlx::Error> {
    let stored: Option<String> =
        sqlx::query_scalar("SELECT instructions_digest FROM agent_prefix WHERE agent_id = ?")
            .bind(from)
            .fetch_optional(&mut *conn)
            .await?;
    let sent = super::prefix_instructions(&mut *conn, from).await?;
    if stored != Some(sent.digest()) || !super::copy_prefix_on(conn, from, to).await? {
        return Ok(String::new());
    }
    let own = super::prefix_instructions(&mut *conn, to).await?;
    if own == sent {
        return Ok(String::new());
    }
    sqlx::query("UPDATE agent_prefix SET instructions_digest = ? WHERE agent_id = ?")
        .bind(own.digest())
        .bind(to)
        .execute(conn)
        .await?;
    Ok(format!("\n\n{}", facts::instructed(&own.agent)))
}

/// Appends `rows` as they are, then `notice`, to the new agent's history.
/// Returns the seq of the notice.
async fn copy_history_rows(
    conn: &mut sqlx::SqliteConnection,
    new_agent_id: &str,
    rows: Vec<HistoryRevisionRow>,
    notice: String,
) -> Result<i64, sqlx::Error> {
    for row in rows {
        row.copied().store(conn, new_agent_id).await?;
    }
    let notice = ChatMessage::system(notice);
    let tag = tag(NoticeKind::Identity.as_str(), &serde_json::Value::Null);
    let row = insert_notice(conn, &new_id(), new_agent_id, &notice, Some(&tag)).await?;
    Ok(row.seq)
}

/// Persistent agents resolve integrations/skills by their own id (no
/// ephemeral-parent lookup), so attachments must be real copied rows.
/// Tool kinds only: triggers (schedule/webhook/watcher) fire every attached
/// agent, so copying them would double autonomous fires and spend.
async fn copy_tool_attachments(
    conn: &mut sqlx::SqliteConnection,
    src: &str,
    dst: &str,
    ts: i64,
) -> Result<(), sqlx::Error> {
    let integration_ids: Vec<(String,)> = sqlx::query_as(
        "SELECT ai.integration_id FROM agent_integrations ai
         JOIN integrations i ON i.id = ai.integration_id
         WHERE ai.agent_id = ? AND i.kind IN ('http', 'mcp')",
    )
    .bind(src)
    .fetch_all(&mut *conn)
    .await?;
    for (integration_id,) in integration_ids {
        sqlx::query(
            "INSERT INTO agent_integrations (id, agent_id, integration_id, created_at)
             VALUES (?, ?, ?, ?)",
        )
        .bind(new_id())
        .bind(dst)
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
    .bind(dst)
    .bind(src)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

pub(super) async fn materialize_fork_on(
    conn: &mut sqlx::SqliteConnection,
    config: &SkillsConfig,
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

    // What its parent cut off after it ended: only a promotion scans for that.
    if let (AgentStatus::Terminated, Some(src), Some(snap)) = (
        &fork.status,
        source_id,
        fork.ephemeral_history_snapshot_rowid,
    ) {
        let cut: Option<i64> = sqlx::query_scalar(
            "SELECT CASE
               WHEN EXISTS (SELECT 1 FROM agent_prefix WHERE agent_id = ? AND reason = 'cut') THEN ?
               ELSE (SELECT MAX(seq) FROM agent_history
                     WHERE agent_id = ? AND seq <= ? AND origin = 'compaction') END",
        )
        .bind(&fork.id)
        .bind(i64::MAX)
        .bind(src)
        .bind(snap)
        .fetch_one(&mut *conn)
        .await?;
        if let Some(cut) = cut {
            let excluded = super::thinking_exclusions::before_summary(conn, &fork.id, cut).await?;
            super::thinking_exclusions::record(&mut *conn, &new_agent_id, &excluded).await?;
        }
    }

    let mut rows = sent_rows(conn, &fork.id).await?;
    if !super::has_prefix(&mut *conn, &fork.id).await? {
        // No later request extends one with these rows.
        rows.retain(|row| !is_fork_notice(&row.message_json));
        for row in &mut rows {
            let label = row.from_label.as_deref();
            let runtime_seed = row.message_id.is_none() && label == Some("system");
            if let Some(cut) = strip_one_turn_sentence(&row.message_json, runtime_seed) {
                row.message_json = cut;
            }
        }
    }
    let source_title = source.as_ref().map(|source| source.title.as_str());
    let mut notice = facts::promoted(source_title, new_title);
    notice.push_str(&continue_prefix(conn, &fork.id, &new_agent_id).await?);
    if !rows.is_empty() {
        super::thinking_exclusions::inherit(conn, &fork.id, &new_agent_id).await?;
    }
    calibration::copy_reading(conn, fork, &new_agent_id).await?;
    let copied = copy_history_rows(conn, &new_agent_id, rows, notice).await?;

    if same_level {
        copy_tool_attachments(&mut *conn, &cfg.id, &new_agent_id, ts).await?;
    }
    if let Some(source_id) = source_id {
        let snapshot = fork.ephemeral_history_snapshot_rowid;
        let after = snapshot.map_or(0, |seq| seq + 1);
        let lost = replay::lost_from(conn, &config.canvas_id, source_id, after, true).await?;
        replay::replay_on(conn, config, &new_agent_id, copied, &lost, true).await?;
    }

    get_agent(&mut *conn, &new_agent_id)
        .await?
        .ok_or(sqlx::Error::RowNotFound)
}

/// Duplicate a live persistent agent: config, settled history up to
/// `up_to_seq` (all when `None`), a duplicate notice and tool attachments.
/// Caller pre-checks shape and name.
pub async fn duplicate_persistent_agent(
    pool: &SqlitePool,
    config: &SkillsConfig,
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

    // Config binds from the caller's fetched struct so the row written and
    // the caller's view agree even if the source is updated mid-request.
    sqlx::query(
        "INSERT INTO agents (id, title, role, workstream, status, last_activity, parent_id, idle_timeout_secs, system_prompt, model, model_tier, reasoning_effort, created_at, auto_terminate_after_callback, skill_scout_model, skill_scout_reasoning_effort, tool_scout_model, tool_scout_reasoning_effort, approval_scout_model, approval_scout_reasoning_effort, avatar_path, avatar_source_path, avatar_transform)
         VALUES (?, ?, ?, ?, 'idle', ?, ?, ?, ?, ?, ?, ?, ?, 0, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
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
    .bind(&source.tool_scout_model)
    .bind(&source.tool_scout_reasoning_effort)
    .bind(&source.approval_scout_model)
    .bind(&source.approval_scout_reasoning_effort)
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

    let rows = settled_rows(&mut tx, &source.id, up_to_seq.unwrap_or(i64::MAX)).await?;
    let after = rows.last().map_or(0, |row| row.seq + 1);
    let lost = replay::lost_from(&mut tx, &config.canvas_id, &source.id, after, true).await?;
    let mut notice = facts::copied(&source.title, new_title);
    notice.push_str(&continue_prefix(&mut tx, &source.id, &new_agent_id).await?);
    if !rows.is_empty() {
        super::thinking_exclusions::inherit(&mut tx, &source.id, &new_agent_id).await?;
    }
    calibration::copy_reading(&mut tx, source, &new_agent_id).await?;
    let copied = copy_history_rows(&mut tx, &new_agent_id, rows, notice).await?;
    copy_tool_attachments(&mut tx, &source.id, &new_agent_id, ts).await?;
    replay::replay_on(&mut tx, config, &new_agent_id, copied, &lost, true).await?;

    let agent = get_agent(&mut *tx, &new_agent_id)
        .await?
        .ok_or(sqlx::Error::RowNotFound)?;
    tx.commit().await?;
    Ok(agent)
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

/// True if a live skill-scout fork exists for this parent — the overlap-skip
/// gate that prevents concurrent scouts; self-releases on scout termination.
pub async fn has_live_skill_scout(pool: &SqlitePool, parent_id: &str) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM agents WHERE ephemeral_parent_id = ? AND is_skill_scout = 1 \
         AND status != 'terminated')",
    )
    .bind(parent_id)
    .fetch_one(pool)
    .await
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
    Ok(agent.is_some_and(|a| a.ephemeral_parent_id.is_none()))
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
    sqlx::query_as(&format!(
        "SELECT {AGENT_COLUMNS} FROM agents WHERE title = ? AND status != 'terminated' AND ephemeral_parent_id IS NULL LIMIT 1"
    ))
    .bind(title)
    .fetch_optional(pool)
    .await
}

/// Active persistent agents whose ID starts with `prefix` (lowercase), up to `limit`.
pub async fn find_active_agents_by_id_prefix(
    pool: &SqlitePool,
    prefix: &str,
    limit: i64,
) -> Result<Vec<Agent>, sqlx::Error> {
    sqlx::query_as(&format!(
        "SELECT {AGENT_COLUMNS} FROM agents WHERE substr(id, 1, length(?1)) = ?1 AND status != 'terminated' AND ephemeral_parent_id IS NULL ORDER BY id LIMIT ?2"
    ))
    .bind(prefix)
    .bind(limit)
    .fetch_all(pool)
    .await
}

/// The subset of `ids` that name an agent of this canvas, in any status.
pub(crate) async fn existing_agent_ids(
    pool: &SqlitePool,
    ids: &BTreeSet<String>,
) -> Result<BTreeSet<String>, sqlx::Error> {
    let found: Vec<String> =
        sqlx::query_scalar("SELECT id FROM agents WHERE id IN (SELECT value FROM json_each(?))")
            .bind(sqlx::types::Json(ids))
            .fetch_all(pool)
            .await?;
    Ok(found.into_iter().collect())
}

/// Existence only, including terminated agents and ephemeral forks.
pub(crate) async fn agent_exists(pool: &SqlitePool, id: &str) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM agents WHERE id = ?)")
        .bind(id)
        .fetch_one(pool)
        .await
}

pub async fn get_agent<'e, E>(pool: E, id: &str) -> Result<Option<Agent>, sqlx::Error>
where
    E: sqlx::Executor<'e, Database = sqlx::Sqlite>,
{
    sqlx::query_as(&format!("SELECT {AGENT_COLUMNS} FROM agents WHERE id = ?"))
        .bind(id)
        .fetch_optional(pool)
        .await
}

/// Status column only; avoids a full-agent load on polling paths.
pub async fn get_agent_status(
    pool: &SqlitePool,
    id: &str,
) -> Result<Option<AgentStatus>, sqlx::Error> {
    let status: Option<String> = sqlx::query_scalar("SELECT status FROM agents WHERE id = ?")
        .bind(id)
        .fetch_optional(pool)
        .await?;
    Ok(status.map(|s| {
        AgentStatus::from_str(&s).unwrap_or_else(|_| {
            warn!(id = %id, status = %s, "Invalid agent status, defaulting to Idle");
            AgentStatus::Idle
        })
    }))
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

/// Revive a terminated agent as idle and immortal (`idle_timeout_secs = 0`);
/// a taken title gets the first free numbered suffix.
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
        title = suffixed_agent_title(&original, &format!(" ({suffix})"));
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
    sqlx::query_scalar("SELECT COUNT(*) FROM agents WHERE status IN ('executing', 'reconnecting')")
        .fetch_one(pool)
        .await
}

/// Reset agents stuck mid-turn ('executing'/'reconnecting') to 'idle' on
/// process resume (interrupted by a process death); returns the reset count.
pub async fn reset_stuck_executing_agents(pool: &SqlitePool) -> Result<u64, sqlx::Error> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    sqlx::query("DELETE FROM authorization_turns")
        .execute(&mut *tx)
        .await?;
    let result = sqlx::query(
        "UPDATE agents SET status = 'idle', last_activity = ? \
         WHERE status IN ('executing', 'reconnecting')",
    )
    .bind(now())
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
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
    sqlx::query_scalar(
        "SELECT DISTINCT c.to_agent \
         FROM callbacks c \
         JOIN agents a ON a.id = c.to_agent \
         WHERE c.status = 'pending' \
           AND c.question LIKE 'skill:%' \
           AND a.spawn_callback_id = c.id \
           AND a.ephemeral_parent_id IS NOT NULL",
    )
    .fetch_all(pool)
    .await
}

/// Ephemeral forks whose auto-termination can never fire: errored, spawn
/// callback unpinned or resolved, or idle with nothing to dispatch.
/// Boot-only: assumes stuck-executing reset ran and no fork setup is in flight.
pub async fn list_orphaned_forks(pool: &SqlitePool) -> Result<Vec<Agent>, sqlx::Error> {
    sqlx::query_as(&format!(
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
}

/// Idle agents with an eligible unprocessed message; must mirror
/// `get_next_message`. Ordered user-priority, then urgent, then oldest.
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
    sqlx::query_as(&ready_agent_query(AGENT_COLUMNS_A))
        .fetch_all(pool)
        .await
}

/// Idle past the timeout (`?1` = global default; NULL = default, 0 = immortal),
/// no workstream, empty inbox, no pending callbacks either direction. `?2` = now.
/// Pending callbacks block expiry: a processed request may be unanswered.
const IDLE_EXPIRY: &str = "a.status = 'idle'
    AND a.workstream IS NULL
    AND COALESCE(a.idle_timeout_secs, ?1) > 0
    AND a.last_activity < (?2 - COALESCE(a.idle_timeout_secs, ?1))
    AND NOT EXISTS (SELECT 1 FROM messages m WHERE m.to_agent = a.id AND m.processed = 0)
    AND NOT EXISTS (SELECT 1 FROM callbacks c WHERE c.sender_kind = 'agent' AND c.sender_id = a.id AND c.status = 'pending')
    AND NOT EXISTS (SELECT 1 FROM callbacks c WHERE c.to_agent = a.id AND c.status = 'pending')";

/// Find agents eligible for auto-termination under [`IDLE_EXPIRY`].
pub async fn list_agents_for_termination(
    pool: &SqlitePool,
    idle_timeout_secs: u64,
) -> Result<Vec<Agent>, sqlx::Error> {
    sqlx::query_as(&format!(
        "SELECT {AGENT_COLUMNS_A} FROM agents a WHERE {IDLE_EXPIRY}"
    ))
    .bind(idle_timeout_secs as i64)
    .bind(now())
    .fetch_all(pool)
    .await
}

/// Recheck the complete idle-expiry predicate while holding SQLite's writer
/// boundary. A stale scan is never permission to terminate a newly busy agent.
pub async fn claim_idle_agent_expiry(
    pool: &SqlitePool,
    id: &str,
    idle_timeout_secs: u64,
) -> Result<bool, sqlx::Error> {
    let result = sqlx::query(&format!(
        "UPDATE agents AS a SET status = 'terminated', last_activity = ?2
         WHERE a.id = ?3 AND {IDLE_EXPIRY}"
    ))
    .bind(idle_timeout_secs as i64)
    .bind(now())
    .bind(id)
    .execute(pool)
    .await?;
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

    let mut query = sqlx::query_as(&sql);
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

    query.fetch_all(pool).await
}

/// List agents by optional status filter; `None` = all non-terminated
/// (unless `include_terminated`).
pub async fn list_agents(
    pool: &SqlitePool,
    status_filter: Option<AgentStatus>,
    include_terminated: bool,
) -> Result<Vec<Agent>, sqlx::Error> {
    let filter = match status_filter {
        Some(_) => "WHERE status = ?",
        None if include_terminated => "",
        None => "WHERE status != 'terminated'",
    };
    let sql = format!("SELECT {AGENT_COLUMNS} FROM agents {filter} ORDER BY created_at DESC");
    let mut query = sqlx::query_as(&sql);
    if let Some(status) = status_filter {
        query = query.bind(status.as_str());
    }
    query.fetch_all(pool).await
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
    pub tool_scout_model: Option<Option<String>>,
    pub tool_scout_reasoning_effort: Option<Option<String>>,
    pub approval_scout_model: Option<Option<String>>,
    pub approval_scout_reasoning_effort: Option<Option<String>>,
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
    fn nullable(value: &Option<Option<String>>) -> Option<Option<&str>> {
        value.as_ref().map(Option::as_deref)
    }
    // A legacy explicit model write replaces any new tier binding atomically.
    let model_tier = model_tier.or_else(|| fields.model.as_ref().map(|_| None));
    // Inner None binds SQL NULL; serialization of {x,y,zoom} cannot fail.
    let avatar_transform = fields.avatar_transform.as_ref().map(|transform| {
        transform
            .as_ref()
            .map(|t| serde_json::to_string(t).unwrap_or_default())
    });
    let columns = [
        ("title", fields.title.as_deref().map(Some)),
        ("role", fields.role.as_deref().map(Some)),
        ("system_prompt", fields.system_prompt.as_deref().map(Some)),
        ("model", nullable(&fields.model)),
        ("model_tier", nullable(&model_tier)),
        ("reasoning_effort", nullable(&fields.reasoning_effort)),
        ("skill_scout_model", nullable(&fields.skill_scout_model)),
        (
            "skill_scout_reasoning_effort",
            nullable(&fields.skill_scout_reasoning_effort),
        ),
        ("tool_scout_model", nullable(&fields.tool_scout_model)),
        (
            "tool_scout_reasoning_effort",
            nullable(&fields.tool_scout_reasoning_effort),
        ),
        (
            "approval_scout_model",
            nullable(&fields.approval_scout_model),
        ),
        (
            "approval_scout_reasoning_effort",
            nullable(&fields.approval_scout_reasoning_effort),
        ),
        ("avatar_path", nullable(&fields.avatar_path)),
        ("avatar_source_path", nullable(&fields.avatar_source_path)),
        ("avatar_transform", nullable(&avatar_transform)),
    ];
    if fields.idle_timeout_secs.is_none() && columns.iter().all(|(_, value)| value.is_none()) {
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
    if let Some(edited) = fields.system_prompt.as_deref() {
        let bound_to_parent: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM agents WHERE id = ? AND COALESCE(system_prompt, '') != ?
             AND ephemeral_history_snapshot_rowid IS NOT NULL)",
        )
        .bind(id)
        .bind(edited)
        .fetch_one(&mut *tx)
        .await?;
        // While a fork inherits rows, its parent's instructions bind it.
        if bound_to_parent {
            super::history::own_inherited_rows(&mut tx, id, None).await?;
        }
    }
    let mut query = sqlx::QueryBuilder::new("UPDATE agents SET ");
    let mut sets = query.separated(", ");
    if let Some(secs) = fields.idle_timeout_secs {
        sets.push("idle_timeout_secs = ")
            .push_bind_unseparated(secs);
    }
    for (column, value) in columns {
        if let Some(value) = value {
            sets.push(format_args!("{column} = "))
                .push_bind_unseparated(value);
        }
    }
    query.push(" WHERE id = ").push_bind(id);

    let result = query.build().execute(&mut *tx).await?;
    tx.commit().await?;
    if result.rows_affected() == 0 {
        return Ok(None);
    }
    get_agent(pool, id).await
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn idle_since_epoch(pool: &SqlitePool, title: &str, timeout: Option<i64>) -> String {
        let agent = crate::test_support::agent(pool, title).await;
        sqlx::query("UPDATE agents SET last_activity = 0, idle_timeout_secs = ? WHERE id = ?")
            .bind(timeout)
            .bind(&agent.id)
            .execute(pool)
            .await
            .unwrap();
        agent.id
    }

    async fn status(pool: &SqlitePool, id: &str) -> AgentStatus {
        get_agent(pool, id).await.unwrap().unwrap().status
    }

    #[tokio::test]
    async fn idle_expiry_claims_only_the_target_and_honours_the_global_default() {
        let pool = crate::test_support::pool().await;
        let target = idle_since_epoch(&pool, "target", Some(1)).await;
        let bystander = idle_since_epoch(&pool, "bystander", Some(1)).await;
        let defaulted = idle_since_epoch(&pool, "defaulted", None).await;

        let listed = |agents: Vec<Agent>| agents.into_iter().any(|a| a.id == defaulted);
        let immortal = list_agents_for_termination(&pool, 0).await.unwrap();
        assert!(!listed(immortal), "global 0 makes NULL immortal");
        assert!(!claim_idle_agent_expiry(&pool, &defaulted, 0).await.unwrap());
        assert_eq!(status(&pool, &defaulted).await, AgentStatus::Idle);
        let expiring = list_agents_for_termination(&pool, 1).await.unwrap();
        assert!(listed(expiring), "NULL takes the global default");
        assert!(claim_idle_agent_expiry(&pool, &defaulted, 1).await.unwrap());
        assert_eq!(status(&pool, &defaulted).await, AgentStatus::Terminated);

        assert!(claim_idle_agent_expiry(&pool, &target, 1).await.unwrap());
        assert_eq!(status(&pool, &target).await, AgentStatus::Terminated);
        assert_eq!(status(&pool, &bystander).await, AgentStatus::Idle);
    }
}
