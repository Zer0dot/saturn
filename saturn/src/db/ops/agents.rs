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
        reasoning_effort: r.reasoning_effort,
        created_at: r.created_at,
        auto_terminate_after_callback: r.auto_terminate_after_callback != 0,
        spawn_callback_id: r.spawn_callback_id,
        ephemeral_parent_id: r.ephemeral_parent_id,
        ephemeral_history_snapshot_rowid: r.ephemeral_history_snapshot_rowid,
        error_message: r.error_message,
        is_skill_scout: r.is_skill_scout != 0,
    }
}

// =============================================================================
// Agent Operations
// =============================================================================

pub(super) const AGENT_COLUMNS: &str = "id, title, role, workstream, status, last_activity, parent_id, idle_timeout_secs, system_prompt, model, reasoning_effort, created_at, auto_terminate_after_callback, spawn_callback_id, ephemeral_parent_id, ephemeral_history_snapshot_rowid, error_message, is_skill_scout";

pub(super) const AGENT_COLUMNS_A: &str = "a.id, a.title, a.role, a.workstream, a.status, a.last_activity, a.parent_id, a.idle_timeout_secs, a.system_prompt, a.model, a.reasoning_effort, a.created_at, a.auto_terminate_after_callback, a.spawn_callback_id, a.ephemeral_parent_id, a.ephemeral_history_snapshot_rowid, a.error_message, a.is_skill_scout";

/// Max length for agent titles + user display names. Caps chat-visible labels at
/// a sane size so the visualizer can render them in a single line.
pub const MAX_AGENT_TITLE_LEN: usize = 64;

/// Pure validation for agent titles + user display names. Rejects empty,
/// whitespace-only, oversize, and control characters (newlines, null bytes,
/// tabs). Doesn't check uniqueness — that lives in
/// `check_agent_name_available`.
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

/// Check the agent-name namespace for a collision. Returns `Ok(())` if the
/// name is free (no active non-fork agent has it, no user has it), else a
/// descriptive error. Race-safe enough — the partial unique index on agents
/// catches concurrent agent-side duplicates at INSERT time, and `users.display_name`'s
/// existing UNIQUE constraint catches the user side. This fn provides clean
/// error messages BEFORE the SQL constraint fires.
pub async fn check_agent_name_available(pool: &SqlitePool, name: &str) -> Result<(), String> {
    // Reserve the `system` name (case-insensitive). The sentinel system
    // user owns BYOK provider-key credentials; letting an agent shadow
    // its display_name would confuse senders and break the cross-namespace
    // invariant the user-name path also enforces.
    if name.eq_ignore_ascii_case(SYSTEM_USER_ID) {
        return Err("'system' is a reserved name".to_string());
    }
    // Active non-fork agent collision.
    let agent_exists: Option<(String,)> = sqlx::query_as(
        "SELECT id FROM agents
         WHERE title = ?
           AND status != 'terminated'
           AND ephemeral_parent_id IS NULL
         LIMIT 1",
    )
    .bind(name)
    .fetch_optional(pool)
    .await
    .map_err(|e| format!("db error checking agent-name availability: {}", e))?;
    if agent_exists.is_some() {
        return Err(format!(
            "an active agent named '{}' already exists; pick a different name",
            name
        ));
    }
    // User collision (cross-namespace).
    let user_exists: Option<(String,)> =
        sqlx::query_as("SELECT id FROM users WHERE display_name = ? LIMIT 1")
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

/// Availability counterpart to `check_agent_name_available` that returns a bool
/// and reserves `Err` for genuine DB failures. Callers in a retry loop (e.g.
/// auto-deriving a unique continuation title) need to distinguish "name taken,
/// try the next candidate" from "the database errored, bail" — which the
/// `Result<(), String>` shape of `check_agent_name_available` collapses into one
/// `Err`. Same three namespaces (reserved `system`, active non-fork agents,
/// user display names).
pub async fn is_agent_name_available(pool: &SqlitePool, name: &str) -> Result<bool, sqlx::Error> {
    if name.eq_ignore_ascii_case(SYSTEM_USER_ID) {
        return Ok(false);
    }
    let agent_exists: Option<(String,)> = sqlx::query_as(
        "SELECT id FROM agents
         WHERE title = ? AND status != 'terminated' AND ephemeral_parent_id IS NULL
         LIMIT 1",
    )
    .bind(name)
    .fetch_optional(pool)
    .await?;
    if agent_exists.is_some() {
        return Ok(false);
    }
    let user_exists: Option<(String,)> =
        sqlx::query_as("SELECT id FROM users WHERE display_name = ? LIMIT 1")
            .bind(name)
            .fetch_optional(pool)
            .await?;
    Ok(user_exists.is_none())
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
    let id = new_id();
    let ts = now();

    sqlx::query(
        "INSERT INTO agents (id, title, role, workstream, status, last_activity, parent_id, idle_timeout_secs, system_prompt, model, reasoning_effort, created_at, auto_terminate_after_callback)
         VALUES (?, ?, ?, NULL, 'idle', ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(title)
    .bind(role)
    .bind(ts)
    .bind(parent_id)
    .bind(idle_timeout_secs)
    .bind(system_prompt)
    .bind(model)
    .bind(reasoning_effort)
    .bind(ts)
    .bind(auto_terminate_after_callback as i64)
    .execute(pool)
    .await?;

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
        reasoning_effort: reasoning_effort.map(String::from),
        created_at: ts,
        auto_terminate_after_callback,
        spawn_callback_id: None,
        ephemeral_parent_id: None,
        ephemeral_history_snapshot_rowid: None,
        error_message: None,
        is_skill_scout: false,
    })
}

/// Count live persistent agents — what the global cap enforces against.
/// "Live" = not terminated; "persistent" = not an ephemeral fork. Ephemeral
/// forks come and go in milliseconds; counting them would make the cap behavior
/// unpredictable from the operator's perspective.
pub async fn count_persistent_agents(pool: &SqlitePool) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT COUNT(*) FROM agents WHERE ephemeral_parent_id IS NULL AND status != 'terminated'",
    )
    .fetch_one(pool)
    .await
}

/// Check whether one more persistent agent fits under the configured cap.
/// Race window: another caller can insert between this check and the spawn's
/// `create_agent`. SQLite is single-writer so the window is small; in closed
/// beta the cap is a soft rail, not a hard transactional invariant.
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

/// Create an ephemeral fork of an existing agent. The fork inherits the parent's
/// history virtually via `ephemeral_history_snapshot_rowid` (which bounds the parent
/// rows it sees) and auto-terminates when its spawn callback resolves
/// (fulfilled OR failed — see `lifecycle::maybe_auto_terminate_after_callback`).
///
/// `idle_timeout_secs` is forced to `Some(0)` (immortal — never idle-times-out).
/// `auto_terminate_after_callback` is forced to `true`. Caller must set
/// `spawn_callback_id` separately via `set_agent_spawn_callback_id` after
/// creating the spawn callback.
pub async fn create_ephemeral_agent(
    pool: &SqlitePool,
    title: &str,
    role: Option<&str>,
    parent_id: Option<&str>,
    system_prompt: Option<&str>,
    model: Option<&str>,
    reasoning_effort: Option<&str>,
    workstream: Option<&str>,
    ephemeral_parent_id: &str,
    ephemeral_history_snapshot_rowid: Option<i64>,
) -> Result<Agent, sqlx::Error> {
    let id = new_id();
    let ts = now();

    sqlx::query(
        "INSERT INTO agents (id, title, role, workstream, status, last_activity, parent_id, idle_timeout_secs, system_prompt, model, reasoning_effort, created_at, auto_terminate_after_callback, ephemeral_parent_id, ephemeral_history_snapshot_rowid)
         VALUES (?, ?, ?, ?, 'idle', ?, ?, 0, ?, ?, ?, ?, 1, ?, ?)",
    )
    .bind(&id)
    .bind(title)
    .bind(role)
    .bind(workstream)
    .bind(ts)
    .bind(parent_id)
    .bind(system_prompt)
    .bind(model)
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
        reasoning_effort: reasoning_effort.map(String::from),
        created_at: ts,
        auto_terminate_after_callback: true,
        spawn_callback_id: None,
        ephemeral_parent_id: Some(ephemeral_parent_id.to_string()),
        ephemeral_history_snapshot_rowid,
        error_message: None,
        is_skill_scout: false,
    })
}

/// Materialize a brand-new *persistent* agent from an ephemeral fork, copying
/// the fork's effective conversation into the new agent's own history rows. The
/// result is fully independent of `fork` and its source: a normal canvas
/// citizen (no `ephemeral_parent_id`, no auto-terminate, owns every history
/// row) that the user can keep chatting with.
///
/// History copied (in order), mirroring the fork's virtual view from
/// `get_history_messages` but preserving `from_label`:
/// 1. Source rows where `rowid <= fork.ephemeral_history_snapshot_rowid`, with
///    the same trailing-non-self trim the fork's read path applies.
/// 2. The fork's own rows, verbatim — including its creation-time guidance
///    marker, kept as provenance. A final `from_label='system'` continuation
///    notice (`fork_guidance::CONTINUATION_NOTICE`) is appended to supersede the
///    marker's now-false "you will terminate" framing, rather than deleting
///    history (which would also risk dropping a compaction summary).
///
/// Copied rows get fresh ids and `message_id = NULL`: they are settled history,
/// not references to live inbox messages, so a future fork-of-this-agent's
/// in-flight snapshot logic must not treat them as anchors.
///
/// Config (`role`, `workstream`, `system_prompt` addendum, `model`,
/// `reasoning_effort`) is taken from the **live source's current state**, not
/// the fork's ask-time snapshot — the source may have been re-configured after
/// the ask, and the continuation should match the agent as it is now. Falls back
/// to the fork's snapshot only when the source row is gone (hard-deleted).
///
/// `parent_id` is set to the fork's source (its `ephemeral_parent_id`) for
/// lineage — the visualizer draws a spawn edge source→new. `idle_timeout_secs`
/// is `0` (immortal), matching UI-created agents. The caller is responsible for
/// the revivable-shape check (fork must have `ephemeral_parent_id` set) and
/// name-availability before calling.
pub async fn materialize_persistent_fork(
    pool: &SqlitePool,
    fork: &Agent,
    new_title: &str,
) -> Result<Agent, sqlx::Error> {
    let new_agent_id = new_id();
    let ts = now();
    let source_id = fork.ephemeral_parent_id.as_deref();

    // Config (persona/model/role/workstream) comes from the source's CURRENT
    // state, not the fork's ask-time snapshot — the user may have edited the
    // source's system-prompt addendum or model after the ask was taken, and the
    // continuation should reflect the agent as it is now. The source row
    // survives termination (soft-delete), so a terminated source still yields
    // its config; only a hard-deleted source falls back to the fork snapshot.
    let source = match source_id {
        Some(sid) => get_agent(pool, sid).await?,
        None => None,
    };
    let cfg = source.as_ref().unwrap_or(fork);

    let mut tx = pool.begin().await?;

    // The new persistent agent. parent_id = the source agent (lineage), NOT the
    // dead fork. idle_timeout 0 = immortal. auto_terminate_after_callback = 0.
    sqlx::query(
        "INSERT INTO agents (id, title, role, workstream, status, last_activity, parent_id, idle_timeout_secs, system_prompt, model, reasoning_effort, created_at, auto_terminate_after_callback)
         VALUES (?, ?, ?, ?, 'idle', ?, ?, 0, ?, ?, ?, ?, 0)",
    )
    .bind(&new_agent_id)
    .bind(new_title)
    .bind(&cfg.role)
    .bind(&cfg.workstream)
    .bind(ts)
    .bind(source_id)
    .bind(&cfg.system_prompt)
    .bind(&cfg.model)
    .bind(&cfg.reasoning_effort)
    .bind(ts)
    .execute(&mut *tx)
    .await?;

    // (1) Source rows up to the snapshot, trimmed of any trailing non-self
    // dangling prompt (same rule as `get_history_messages`).
    let mut rows: Vec<(String, Option<String>, i64)> = Vec::new();
    if let (Some(src), Some(snap)) = (source_id, fork.ephemeral_history_snapshot_rowid) {
        let mut parent_rows: Vec<(String, Option<String>, i64)> = sqlx::query_as(
            "SELECT message_json, from_label, created_at FROM agent_history
             WHERE agent_id = ? AND rowid <= ? ORDER BY rowid ASC",
        )
        .bind(src)
        .bind(snap)
        .fetch_all(&mut *tx)
        .await?;
        while let Some((_, label, _)) = parent_rows.last() {
            match label.as_deref() {
                Some("self") | Some("system") => break,
                _ => {
                    parent_rows.pop();
                }
            }
        }
        rows.append(&mut parent_rows);
    }

    // (2) The fork's own rows, dropping the creation-time ephemeral-guidance
    // marker (its first row). We drop ONLY that exact marker, never any
    // `system` row: a fork that compacted mid-turn collapses its whole turn
    // into a single `from_label='system'` summary row, and dropping that would
    // lose the question + answer entirely. The marker is matched by text via
    // `fork_guidance::is_marker`, which a summary never matches.
    let own_rows: Vec<(String, Option<String>, i64)> = sqlx::query_as(
        "SELECT message_json, from_label, created_at FROM agent_history
         WHERE agent_id = ? ORDER BY rowid ASC",
    )
    .bind(&fork.id)
    .fetch_all(&mut *tx)
    .await?;
    rows.extend(own_rows);

    // (3) Append the continuation notice as the final `system` row so it lands
    // most-recent (highest rowid AND latest created_at, since copied rows all
    // predate `ts`). It supersedes the inherited "you will terminate" guidance.
    let notice = ChatMessage {
        role: ChatRole::System,
        content: MessageContent::from_text(crate::fork_guidance::CONTINUATION_NOTICE),
        options: None,
    };
    let notice_json = serde_json::to_string(&notice).map_err(|e| {
        sqlx::Error::Protocol(format!("continuation notice serialization failed: {e}"))
    })?;
    rows.push((notice_json, Some("system".to_string()), ts));

    for (json, from_label, created_at) in rows {
        sqlx::query(
            "INSERT INTO agent_history (id, agent_id, message_json, message_id, from_label, created_at)
             VALUES (?, ?, ?, NULL, ?, ?)",
        )
        .bind(new_id())
        .bind(&new_agent_id)
        .bind(&json)
        .bind(&from_label)
        .bind(created_at)
        .execute(&mut *tx)
        .await?;
    }

    tx.commit().await?;

    Ok(Agent {
        id: new_agent_id,
        title: new_title.to_string(),
        role: cfg.role.clone(),
        workstream: cfg.workstream.clone(),
        status: AgentStatus::Idle,
        last_activity: ts,
        parent_id: source_id.map(String::from),
        idle_timeout_secs: Some(0),
        system_prompt: cfg.system_prompt.clone(),
        model: cfg.model.clone(),
        reasoning_effort: cfg.reasoning_effort.clone(),
        created_at: ts,
        auto_terminate_after_callback: false,
        spawn_callback_id: None,
        ephemeral_parent_id: None,
        ephemeral_history_snapshot_rowid: None,
        error_message: None,
        is_skill_scout: false,
    })
}

/// Mark an (ephemeral) agent as a skill scout. Set immediately after the
/// scout fork is created; grants the narrow `create_skill` carve-out at tool
/// dispatch. No-op-safe to call once per scout.
pub async fn mark_skill_scout(pool: &SqlitePool, agent_id: &str) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE agents SET is_skill_scout = 1 WHERE id = ?")
        .bind(agent_id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Per-agent skill-scout model override (migration 002 column). `None` =
/// fall back to `config.skills.scout.default_model`. A lightweight single-column
/// read so the scout-fire path doesn't need the column on every `Agent`.
pub async fn get_skill_scout_model(
    pool: &SqlitePool,
    agent_id: &str,
) -> Result<Option<String>, sqlx::Error> {
    let row: Option<(Option<String>,)> =
        sqlx::query_as("SELECT skill_scout_model FROM agents WHERE id = ?")
            .bind(agent_id)
            .fetch_optional(pool)
            .await?;
    Ok(row.and_then(|(m,)| m))
}

/// Overlap-skip check for the scout fire path: is there already a live
/// (non-terminated) skill-scout fork for this parent? Avoids piling up
/// concurrent scouts. Self-correcting — once the scout terminates this returns
/// false again, so no termination hook is needed to "release" the slot.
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

/// Returns true iff `agent_id` is revivable by a future "revive terminated
/// agent" feature. Ephemeral forks are NEVER revivable — they exist to answer
/// one question and die, by contract.
///
/// Returns Ok(false) if the agent doesn't exist (revival of nothing is not
/// meaningful; the caller should fetch the agent first if it cares about
/// existence). The contract is purely: "is this agent shape compatible with
/// revival?" — and ephemeral shape is not.
pub async fn is_revivable(pool: &SqlitePool, agent_id: &str) -> Result<bool, sqlx::Error> {
    let agent = get_agent(pool, agent_id).await?;
    match agent {
        Some(a) => Ok(a.ephemeral_parent_id.is_none()),
        None => Ok(false),
    }
}

/// Pin the spawn callback that will trigger auto-termination when fulfilled.
/// Called immediately after `create_callback` when spawning with
/// `auto_terminate_after_callback=true`.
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

/// Find non-terminated agents by exact title match.
/// Used as fallback when send_message receives a title instead of ID.
pub async fn get_agent_by_title(
    pool: &SqlitePool,
    title: &str,
) -> Result<Option<Agent>, sqlx::Error> {
    // Returns at most one row by construction: `idx_agents_title_active`
    // (partial unique index on title WHERE status != 'terminated' AND
    // ephemeral_parent_id IS NULL) enforces uniqueness across active
    // persistent agents. Forks inherit the target's title byte-identically
    // but are excluded from the index + from this lookup.
    sqlx::query_as::<_, AgentRow>(&format!(
        "SELECT {AGENT_COLUMNS} FROM agents WHERE title = ? AND status != 'terminated' AND ephemeral_parent_id IS NULL LIMIT 1"
    ))
    .bind(title)
    .fetch_optional(pool)
    .await
    .map(|opt| opt.map(row_to_agent))
}

pub async fn get_agent(pool: &SqlitePool, id: &str) -> Result<Option<Agent>, sqlx::Error> {
    sqlx::query_as::<_, AgentRow>(&format!("SELECT {AGENT_COLUMNS} FROM agents WHERE id = ?"))
        .bind(id)
        .fetch_optional(pool)
        .await
        .map(|opt| opt.map(row_to_agent))
}

/// Atomically transition an agent from one status to another.
/// Returns true if the transition succeeded, false if the agent was not in the expected state.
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

/// Force an agent to `Terminated` from any non-terminated status. Unlike
/// `transition_agent_status`, it isn't pinned to a specific `from`, so a forced
/// terminate succeeds whether the agent is idle, executing, or errored. The
/// `status != 'terminated'` guard keeps it atomic + idempotent: it returns false
/// only when the agent was already terminated, preserving already-terminated
/// semantics for callers.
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

/// Bring a terminated agent back to life: flip `terminated` → `idle`, clear any
/// stale error message, and bump `last_activity` so the idle-timeout clock
/// restarts from now (a long-dead agent shouldn't auto-terminate on its first
/// dispatcher tick). Only transitions from `terminated`, so it's atomic +
/// idempotent against a concurrent caller: returns false when the agent was
/// not terminated. Caller is responsible for the revivable-shape + name-
/// availability checks before calling.
pub async fn restore_agent(pool: &SqlitePool, id: &str) -> Result<bool, sqlx::Error> {
    let result = sqlx::query(
        "UPDATE agents SET status = 'idle', error_message = NULL, last_activity = ?
         WHERE id = ? AND status = 'terminated'",
    )
    .bind(now())
    .bind(id)
    .execute(pool)
    .await?;
    Ok(result.rows_affected() > 0)
}

/// Halt an agent into the Errored state and persist the error message. Only
/// transitions from `Executing` — race-safe against a concurrent terminate or
/// turn-completion. Returns whether the row was updated.
pub async fn set_agent_errored(
    pool: &SqlitePool,
    id: &str,
    error_message: &str,
) -> Result<bool, sqlx::Error> {
    let result = sqlx::query(
        "UPDATE agents SET status = 'errored', error_message = ?, last_activity = ?
         WHERE id = ? AND status = 'executing'",
    )
    .bind(error_message)
    .bind(now())
    .bind(id)
    .execute(pool)
    .await?;
    Ok(result.rows_affected() > 0)
}

/// Clear an agent's errored state on operator retry. Only transitions from
/// `Errored` — calling on any other status is a no-op. Returns whether the
/// row was updated.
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

/// Count how many agents are currently executing.
pub async fn count_executing_agents(pool: &SqlitePool) -> Result<i64, sqlx::Error> {
    let row: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM agents WHERE status = 'executing'")
        .fetch_one(pool)
        .await?;
    Ok(row.0)
}

/// Reset agents stuck in 'executing' status to 'idle' on process resume.
/// This handles agents that were interrupted when the process died.
/// Returns the count of agents that were reset.
pub async fn reset_stuck_executing_agents(pool: &SqlitePool) -> Result<u64, sqlx::Error> {
    let result = sqlx::query(
        "UPDATE agents SET status = 'idle', last_activity = ? WHERE status = 'executing'",
    )
    .bind(now())
    .execute(pool)
    .await?;
    Ok(result.rows_affected())
}

/// Fork ids of skill-execution forks whose spawn callback is still pending.
/// On startup these are orphans: a synchronous `use_skill` caller's in-memory
/// wait does not survive a restart and the fork's trigger was already consumed,
/// so the callback would stay pending forever — and a pending obligation blocks
/// the fork's auto-termination, leaving a permanent zombie. The boot reap
/// terminates each, which fails the callback cleanly.
///
/// Identified structurally so a stray callback can't be swept on free text
/// alone: the responder must be an ephemeral fork (`ephemeral_parent_id IS NOT
/// NULL`) pinned to THIS callback as its spawn callback (`spawn_callback_id =
/// c.id`), and the callback must carry the skill marker `skill:<name>` in
/// `question` (set by `skills::run::spawn_skill_fork`). Without the structural
/// join, any pending callback whose user-supplied question happened to start
/// "skill:" (e.g. an `ask_agent` to a fork) would be reaped.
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

/// Find all agents ready to be dispatched.
///
/// An agent is ready if:
/// 1. Status is 'idle' (not already executing)
/// 2. Has at least one unprocessed message that qualifies:
///    - Priority or CallbackResponse → always qualifies (bypass workstream)
///    - No workstream set → any message qualifies
///    - Workstream set → only messages with matching workstream tag
pub async fn list_ready_agents(pool: &SqlitePool) -> Result<Vec<Agent>, sqlx::Error> {
    sqlx::query_as::<_, AgentRow>(&format!(
        "SELECT DISTINCT {AGENT_COLUMNS_A}
         FROM agents a
         INNER JOIN messages m ON m.to_agent = a.id AND m.processed = 0
         WHERE a.status = 'idle'
           AND (
               m.msg_type IN ('priority', 'callback_response', 'callback_failed', 'system')
               OR a.workstream IS NULL
               OR m.workstream = a.workstream
           )"
    ))
    .fetch_all(pool)
    .await
    .map(|rows| rows.into_iter().map(row_to_agent).collect())
}

/// Find agents eligible for auto-termination.
///
/// An agent is eligible if ALL conditions are met:
/// 1. Status is 'idle' (not executing or already terminated)
/// 2. Not in a workstream
/// 3. Has no awaiting callbacks (not waiting for replies from others)
/// 4. Has no pending obligations (callbacks it must fulfill for others)
/// 5. Has no unprocessed messages in inbox
/// 6. Has been idle longer than the timeout (last_activity + timeout < now)
pub async fn list_agents_for_termination(
    pool: &SqlitePool,
    idle_timeout_secs: u64,
) -> Result<Vec<Agent>, sqlx::Error> {
    let ts = now();
    let global_timeout = idle_timeout_secs as i64;

    // Per-agent idle_timeout_secs: NULL = use global default, 0 = immortal (never terminate).
    // COALESCE picks the per-agent value when set, otherwise the global fallback.
    //
    // Callbacks are sacred: an agent with pending obligations (callbacks it must fulfill)
    // cannot be terminated. This prevents the race where an agent processes a CallbackRequest
    // but hasn't responded yet.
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

/// Search for agents by title (substring) and/or role (exact match).
/// Excludes the calling agent from results.
pub async fn search_agents(
    pool: &SqlitePool,
    title_query: Option<&str>,
    role_filter: Option<&str>,
    exclude_id: Option<&str>,
    limit: i64,
) -> Result<Vec<Agent>, sqlx::Error> {
    // Build query dynamically based on provided filters. Always exclude
    // ephemeral forks: they share the target's title/role for prompt-cache
    // stability, but agents shouldn't be able to discover or send to them —
    // forks are answer-only and short-lived; messages to them get lost on
    // auto-terminate. The asker already has the fork_id from `ask_agent`'s
    // return value and doesn't need to search.
    let mut sql =
        format!("SELECT {AGENT_COLUMNS} FROM agents WHERE 1=1 AND ephemeral_parent_id IS NULL");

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

    // Bind parameters in order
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

// =============================================================================
// API Query Operations
// =============================================================================

/// List agents with optional status filter.
/// If status_filter is None, returns all non-terminated agents.
/// If status_filter is Some, returns only agents with that status.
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

// =============================================================================
// Agent Update
// =============================================================================

/// Fields for partial agent update. Only `Some` fields are written.
pub struct UpdateAgentFields {
    pub title: Option<String>,
    pub role: Option<String>,
    pub idle_timeout_secs: Option<i64>,
    pub system_prompt: Option<String>,
    pub model: Option<String>,
    pub reasoning_effort: Option<String>,
}

pub async fn update_agent(
    pool: &SqlitePool,
    id: &str,
    fields: &UpdateAgentFields,
) -> Result<Option<Agent>, sqlx::Error> {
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
    if fields.reasoning_effort.is_some() {
        sets.push("reasoning_effort = ?");
    }

    if sets.is_empty() {
        return get_agent(pool, id).await;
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
    if let Some(m) = &fields.model {
        query = query.bind(m);
    }
    if let Some(e) = &fields.reasoning_effort {
        query = query.bind(e);
    }
    query = query.bind(id);

    let result = query.execute(pool).await?;
    if result.rows_affected() == 0 {
        return Ok(None);
    }
    get_agent(pool, id).await
}
