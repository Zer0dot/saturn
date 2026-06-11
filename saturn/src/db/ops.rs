//! Database operations for agents, messages, and callbacks.
//!
//! All state changes go through these functions. SQLite is the single source of truth.
//!
//! `clippy::too_many_arguments` is allowed module-wide: `create_agent`,
//! `create_message`, `create_callback`, `create_integration` mirror their
//! tables' columns 1:1. Grouping into a struct just relocates the same N
//! field assignments to the call site without clarity — the alternative
//! ("bind N values to a row") is the actual operation.
//!
//! `clippy::type_complexity` similarly: a one-off SELECT tuple here is
//! shorter and clearer than a fresh `#[derive(FromRow)]` struct used once.

#![allow(clippy::too_many_arguments, clippy::type_complexity)]

use super::models::*;
use sqlx::SqlitePool;
use std::str::FromStr;
use tracing::warn;
use uuid::Uuid;

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

fn new_id() -> String {
    Uuid::new_v4().to_string()
}

fn row_to_agent(r: AgentRow) -> Agent {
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

fn row_to_message(r: MessageRow) -> Message {
    let msg_type = MessageType::from_str(&r.msg_type).unwrap_or_else(|_| {
        warn!(id = %r.id, msg_type = %r.msg_type, "Invalid message type, defaulting to Standard");
        MessageType::Standard
    });
    let sender = match (r.sender_kind.as_str(), r.sender_id) {
        ("agent", Some(id)) => MessageSender::Agent(id),
        ("user", Some(id)) => MessageSender::User(id),
        ("user", None) => MessageSender::User("unknown".to_string()), // legacy data
        ("system", _) => MessageSender::System,
        (kind, _) => {
            warn!(id = %r.id, sender_kind = %kind, "Unknown sender_kind, defaulting to System");
            MessageSender::System
        }
    };
    Message {
        id: r.id,
        sender,
        to_agent: r.to_agent,
        msg_type,
        workstream: r.workstream,
        payload: r.payload,
        callback_id: r.callback_id,
        processed: r.processed != 0,
        created_at: r.created_at,
        attachments: r
            .attachments
            .as_deref()
            .and_then(|s| serde_json::from_str(s).ok()),
    }
}

/// Classify a callback by what it IS. Precedence: a credential-collection
/// callback (a `purpose` is set) and a system-asker signal are not "questions",
/// so they're classified before `Ask`; everything else with no question is a
/// bare `Spawn` request-callback. Single source for the two construction sites
/// (`row_to_callback` + `create_callback`) so they can't drift.
fn classify_callback_kind(
    asker: &MessageSender,
    purpose: Option<&str>,
    question: Option<&str>,
) -> CallbackKind {
    if purpose.is_some() {
        CallbackKind::Credential
    } else if matches!(asker, MessageSender::System) {
        CallbackKind::Signal
    } else if question.is_some() {
        CallbackKind::Ask
    } else {
        CallbackKind::Spawn
    }
}

fn row_to_callback(r: CallbackRow) -> Callback {
    let status = CallbackStatus::from_str(&r.status).unwrap_or_else(|_| {
        warn!(id = %r.id, status = %r.status, "Invalid callback status, defaulting to Pending");
        CallbackStatus::Pending
    });
    let asker = match (r.sender_kind.as_str(), r.sender_id) {
        ("agent", Some(id)) => MessageSender::Agent(id),
        ("user", Some(id)) => MessageSender::User(id),
        ("system", _) => MessageSender::System,
        (kind, _) => {
            warn!(id = %r.id, sender_kind = %kind, "Unknown callback sender_kind, defaulting to System");
            MessageSender::System
        }
    };
    let kind = classify_callback_kind(&asker, r.purpose.as_deref(), r.question.as_deref());
    Callback {
        id: r.id,
        asker,
        to_agent: r.to_agent,
        status,
        created_at: r.created_at,
        expected_wait_secs: r.expected_wait_secs,
        last_pinged_at: r.last_pinged_at,
        target_user_id: r.target_user_id,
        question: r.question,
        options: r
            .options
            .as_deref()
            .and_then(|s| serde_json::from_str(s).ok()),
        purpose: r.purpose,
        purpose_ref: r.purpose_ref,
        response_payload: r.response_payload,
        resolved_at: r.resolved_at,
        fail_reason: r.fail_reason,
        target_id: r.target_id,
        kind,
    }
}

// =============================================================================
// User Operations
// =============================================================================

const USER_COLUMNS: &str = "id, display_name, timezone, created_at";

fn row_to_user(r: UserRow) -> User {
    User {
        id: r.id,
        display_name: r.display_name,
        timezone: r.timezone,
        created_at: r.created_at,
    }
}

/// Create a new user with the given display name. Errors if the name already exists.
pub async fn create_user(pool: &SqlitePool, display_name: &str) -> Result<User, sqlx::Error> {
    let id = new_id();
    let ts = now();

    sqlx::query("INSERT INTO users (id, display_name, created_at) VALUES (?, ?, ?)")
        .bind(&id)
        .bind(display_name)
        .bind(ts)
        .execute(pool)
        .await?;

    Ok(User {
        id,
        display_name: display_name.to_string(),
        timezone: None,
        created_at: ts,
    })
}

pub async fn get_user(pool: &SqlitePool, id: &str) -> Result<Option<User>, sqlx::Error> {
    let sql = format!("SELECT {USER_COLUMNS} FROM users WHERE id = ?");
    let row = sqlx::query_as::<_, UserRow>(&sql)
        .bind(id)
        .fetch_optional(pool)
        .await?;
    Ok(row.map(row_to_user))
}

pub async fn get_user_by_name(
    pool: &SqlitePool,
    display_name: &str,
) -> Result<Option<User>, sqlx::Error> {
    let sql = format!("SELECT {USER_COLUMNS} FROM users WHERE display_name = ?");
    let row = sqlx::query_as::<_, UserRow>(&sql)
        .bind(display_name)
        .fetch_optional(pool)
        .await?;
    Ok(row.map(row_to_user))
}

/// Sentinel user id used to own globally-scoped credentials (BYOK provider
/// API keys set via the `/api/v1/provider-keys` UI). The matching row is
/// seeded at startup by `ensure_system_user` and filtered out of `list_users`
/// so it never appears as an assignable canvas participant. The display_name
/// is reserved (case-insensitive) at the login + name-availability layer so
/// no human user can shadow it.
pub const SYSTEM_USER_ID: &str = "system";

/// Seed the sentinel system user row if missing. Idempotent — `INSERT OR
/// IGNORE` makes repeat calls cheap no-ops. The row owns globally-scoped
/// credentials (BYOK provider API keys) via the existing
/// `credentials.owner_user_id` FK without needing a schema change.
pub async fn ensure_system_user(pool: &SqlitePool) -> Result<(), sqlx::Error> {
    let ts = now();
    sqlx::query("INSERT OR IGNORE INTO users (id, display_name, created_at) VALUES (?, ?, ?)")
        .bind(SYSTEM_USER_ID)
        .bind(SYSTEM_USER_ID)
        .bind(ts)
        .execute(pool)
        .await?;
    Ok(())
}

/// Outcome of `create_user_with_id` callers need to discriminate. The
/// `display_name` collision case is the one the middleware recovers from by
/// retrying with a hash-derived fallback name.
#[derive(Debug, thiserror::Error)]
pub enum CreateUserWithIdError {
    /// `display_name` collides with an existing row's `display_name` (UNIQUE
    /// constraint). Caller should retry with a disambiguating name.
    #[error("display_name '{0}' is already taken")]
    DisplayNameTaken(String),
    /// Caller passed the sentinel `SYSTEM_USER_ID`.
    #[error("refusing to create user with sentinel SYSTEM_USER_ID")]
    SentinelId,
    /// Any other database error.
    #[error(transparent)]
    Db(#[from] sqlx::Error),
}

/// Insert a user row with a caller-supplied id. Used by `require_auth` when
/// the edge mints a signed `saturn_session` carrying a Google sub for which
/// no row exists yet — the HMAC verification at the cookie boundary is the
/// trust anchor, so honoring the supplied id is no weaker than the existing
/// edge-OAuth → cookie path.
///
/// Distinct from `create_user` (auto-generates id) and
/// `create_or_get_user_by_name` (keyed on display_name with upsert semantics).
///
/// Race-safe: a concurrent first-request race for the same fresh sub yields
/// the winner's row on the loser side (re-select on `users.id` UNIQUE).
/// `display_name` UNIQUE collisions surface as
/// `CreateUserWithIdError::DisplayNameTaken` so the caller can retry with a
/// fallback name.
///
/// Rejects the sentinel `SYSTEM_USER_ID` (case-insensitive, matching the
/// middleware's fence) as defense-in-depth — the middleware is the primary
/// fence so a forged-or-coincident cookie cannot reach this code with a
/// sentinel id anyway.
pub async fn create_user_with_id(
    pool: &SqlitePool,
    id: &str,
    display_name: &str,
) -> Result<User, CreateUserWithIdError> {
    if id.eq_ignore_ascii_case(SYSTEM_USER_ID) {
        return Err(CreateUserWithIdError::SentinelId);
    }
    let ts = now();
    match sqlx::query("INSERT INTO users (id, display_name, created_at) VALUES (?, ?, ?)")
        .bind(id)
        .bind(display_name)
        .bind(ts)
        .execute(pool)
        .await
    {
        Ok(_) => Ok(User {
            id: id.to_string(),
            display_name: display_name.to_string(),
            timezone: None,
            created_at: ts,
        }),
        Err(sqlx::Error::Database(e)) if e.message().contains("users.id") => {
            // Concurrent insert won the race for this id. Return their row.
            get_user(pool, id)
                .await?
                .ok_or_else(|| CreateUserWithIdError::Db(sqlx::Error::RowNotFound))
        }
        Err(sqlx::Error::Database(e)) if e.message().contains("users.display_name") => Err(
            CreateUserWithIdError::DisplayNameTaken(display_name.to_string()),
        ),
        Err(e) => Err(CreateUserWithIdError::Db(e)),
    }
}

/// Update a user's display_name. Returns true if a row was affected.
/// Caller is responsible for input validation + UNIQUE-collision pre-checks;
/// a raw UNIQUE constraint violation from sqlx is surfaced as-is so the API
/// layer can map it to 409.
pub async fn set_user_display_name(
    pool: &SqlitePool,
    user_id: &str,
    display_name: &str,
) -> Result<bool, sqlx::Error> {
    let result = sqlx::query("UPDATE users SET display_name = ? WHERE id = ?")
        .bind(display_name)
        .bind(user_id)
        .execute(pool)
        .await?;
    Ok(result.rows_affected() > 0)
}

/// Look up a user by display name, creating one if it doesn't exist.
/// Atomic: uses `INSERT ... ON CONFLICT DO NOTHING` followed by SELECT to
/// avoid TOCTOU races between concurrent first-time logins for the same name.
pub async fn create_or_get_user_by_name(
    pool: &SqlitePool,
    display_name: &str,
) -> Result<User, sqlx::Error> {
    let id = new_id();
    let ts = now();
    sqlx::query(
        "INSERT INTO users (id, display_name, created_at) VALUES (?, ?, ?) \
         ON CONFLICT(display_name) DO NOTHING",
    )
    .bind(&id)
    .bind(display_name)
    .bind(ts)
    .execute(pool)
    .await?;
    get_user_by_name(pool, display_name)
        .await?
        .ok_or(sqlx::Error::RowNotFound)
}

pub async fn list_users(pool: &SqlitePool) -> Result<Vec<User>, sqlx::Error> {
    // Exclude the sentinel `system` user row — it owns BYOK provider-key
    // credentials but is never an assignable canvas participant.
    let sql = format!("SELECT {USER_COLUMNS} FROM users WHERE id != ? ORDER BY created_at ASC");
    let rows = sqlx::query_as::<_, UserRow>(&sql)
        .bind(SYSTEM_USER_ID)
        .fetch_all(pool)
        .await?;
    Ok(rows.into_iter().map(row_to_user).collect())
}

/// Set or clear a user's IANA timezone string. Caller must validate the
/// string against `chrono_tz::Tz` before passing — the DB column is opaque.
/// Pass `None` to clear.
pub async fn set_user_timezone(
    pool: &SqlitePool,
    user_id: &str,
    timezone: Option<&str>,
) -> Result<bool, sqlx::Error> {
    let result = sqlx::query("UPDATE users SET timezone = ? WHERE id = ?")
        .bind(timezone)
        .bind(user_id)
        .execute(pool)
        .await?;
    Ok(result.rows_affected() > 0)
}

// =============================================================================
// Agent Operations
// =============================================================================

const AGENT_COLUMNS: &str = "id, title, role, workstream, status, last_activity, parent_id, idle_timeout_secs, system_prompt, model, reasoning_effort, created_at, auto_terminate_after_callback, spawn_callback_id, ephemeral_parent_id, ephemeral_history_snapshot_rowid, error_message, is_skill_scout";
const AGENT_COLUMNS_A: &str = "a.id, a.title, a.role, a.workstream, a.status, a.last_activity, a.parent_id, a.idle_timeout_secs, a.system_prompt, a.model, a.reasoning_effort, a.created_at, a.auto_terminate_after_callback, a.spawn_callback_id, a.ephemeral_parent_id, a.ephemeral_history_snapshot_rowid, a.error_message, a.is_skill_scout";
const MESSAGE_COLUMNS: &str = "id, sender_kind, sender_id, to_agent, msg_type, workstream, payload, callback_id, processed, created_at, attachments";
const CALLBACK_COLUMNS: &str = "id, sender_kind, sender_id, to_agent, status, created_at, expected_wait_secs, last_pinged_at, target_user_id, question, options, purpose, purpose_ref, response_payload, resolved_at, fail_reason";

/// `fail_reason` wire string set when a callback fails because its asker (not
/// its responder) went away — matches the `CallbackFailed.reason` the lifecycle
/// cascade emits. Bound (not inlined) so the two fail-paths stay in lockstep.
const ASKER_TERMINATED_REASON: &str = "asker_terminated";

/// SELECT for callback reads that need the derived `target_id` (the persistent
/// target behind a responder fork). Columns are `c.`-qualified because the
/// `agents` join shares names (`id`/`status`/`created_at`); `target_id` is the
/// `COALESCE` of the fork's parent and the raw `to_agent`. Append a `WHERE`.
const CALLBACK_SELECT_WITH_TARGET: &str = "SELECT c.id, c.sender_kind, c.sender_id, c.to_agent, c.status, c.created_at, c.expected_wait_secs, c.last_pinged_at, c.target_user_id, c.question, c.options, c.purpose, c.purpose_ref, c.response_payload, c.resolved_at, c.fail_reason, COALESCE(a.ephemeral_parent_id, c.to_agent) AS target_id FROM callbacks c LEFT JOIN agents a ON a.id = c.to_agent";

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

/// Check the user-display-name namespace for a cross-namespace agent collision.
/// `users.display_name`'s UNIQUE constraint already catches user-side dups; this
/// covers the agent side. Active non-fork agents only.
pub async fn check_user_name_available(pool: &SqlitePool, name: &str) -> Result<(), String> {
    // Reserve the `system` name (case-insensitive). See
    // `check_agent_name_available` for the rationale — the sentinel user
    // owns globally-scoped credentials and must not be shadowable.
    if name.eq_ignore_ascii_case(SYSTEM_USER_ID) {
        return Err("'system' is a reserved name".to_string());
    }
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
    .map_err(|e| format!("db error checking agent-name collision: {}", e))?;
    if agent_exists.is_some() {
        return Err(format!(
            "an active agent named '{}' exists; user display names must not collide with agent titles",
            name
        ));
    }
    Ok(())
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
pub async fn set_agent_spawn_callback_id(
    pool: &SqlitePool,
    agent_id: &str,
    callback_id: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE agents SET spawn_callback_id = ? WHERE id = ?")
        .bind(callback_id)
        .bind(agent_id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Find non-terminated agents by exact title match.
/// Used as fallback when send_message receives a title instead of ID.
pub async fn find_agent_by_title(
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
pub async fn find_ready_agents(pool: &SqlitePool) -> Result<Vec<Agent>, sqlx::Error> {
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
pub async fn find_agents_for_termination(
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

/// Find idle agents with pending callbacks that are due for a ping.
///
/// Three-branch timing:
/// 1. First ping, no outbound pending → fire now (zombie short-circuit; agent
///    has come to rest with no delegated work and an unfulfilled obligation).
/// 2. First ping, outbound pending → wait `expected_wait_secs` (legitimate
///    delegator grace; child gets time to respond before we eat a turn
///    asking the parent to send a status update).
/// 3. Subsequent ping → throttled by `last_pinged_at + ping_interval_secs`.
pub async fn find_agents_needing_callback_ping(
    pool: &SqlitePool,
    ping_interval_secs: u64,
) -> Result<Vec<Agent>, sqlx::Error> {
    let ts = now();
    sqlx::query_as::<_, AgentRow>(&format!(
        "SELECT DISTINCT {AGENT_COLUMNS_A}
         FROM agents a
         WHERE a.status = 'idle'
           AND EXISTS (
             SELECT 1 FROM callbacks c
             WHERE c.to_agent = a.id AND c.status = 'pending'
               AND (
                 (c.last_pinged_at IS NULL AND NOT EXISTS (
                     SELECT 1 FROM callbacks o
                     WHERE o.sender_kind = 'agent' AND o.sender_id = a.id AND o.status = 'pending'
                 ))
                 OR (c.last_pinged_at IS NULL AND c.created_at + c.expected_wait_secs <= ?)
                 OR (c.last_pinged_at IS NOT NULL AND c.last_pinged_at + ? <= ?)
               )
           )
           AND NOT EXISTS (SELECT 1 FROM messages m WHERE m.to_agent = a.id AND m.processed = 0)"
    ))
    .bind(ts)
    .bind(ping_interval_secs as i64)
    .bind(ts)
    .fetch_all(pool)
    .await
    .map(|rows| rows.into_iter().map(row_to_agent).collect())
}

/// Get pending callback details for an agent that are due for a ping.
/// Returns: callback ID, requester name, and original message.
/// Same three-branch timing as `find_agents_needing_callback_ping`.
pub async fn get_pending_callback_details(
    pool: &SqlitePool,
    agent_id: &str,
    ping_interval_secs: u64,
) -> Result<Vec<(String, String, String)>, sqlx::Error> {
    let ts = now();
    // Join callbacks → messages (to get original payload) and agents (to get requester name)
    let rows: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT c.id, COALESCE(a.title, 'unknown'), COALESCE(m.payload, 'no message found')
         FROM callbacks c
         LEFT JOIN agents a ON c.sender_kind = 'agent' AND a.id = c.sender_id
         LEFT JOIN messages m ON m.callback_id = c.id AND m.msg_type = 'callback_request'
         WHERE c.to_agent = ? AND c.status = 'pending'
           AND (
             (c.last_pinged_at IS NULL AND NOT EXISTS (
                 SELECT 1 FROM callbacks o
                 WHERE o.sender_kind = 'agent' AND o.sender_id = ? AND o.status = 'pending'
             ))
             OR (c.last_pinged_at IS NULL AND c.created_at + c.expected_wait_secs <= ?)
             OR (c.last_pinged_at IS NOT NULL AND c.last_pinged_at + ? <= ?)
           )",
    )
    .bind(agent_id)
    .bind(agent_id)
    .bind(ts)
    .bind(ping_interval_secs as i64)
    .bind(ts)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

/// Update `last_pinged_at` for the given callback IDs to the current time.
pub async fn mark_callbacks_pinged(
    pool: &SqlitePool,
    callback_ids: &[String],
) -> Result<(), sqlx::Error> {
    if callback_ids.is_empty() {
        return Ok(());
    }
    let ts = now();
    let placeholders = "?,".repeat(callback_ids.len());
    let placeholders = placeholders.trim_end_matches(',');
    let sql = format!("UPDATE callbacks SET last_pinged_at = ? WHERE id IN ({placeholders})");
    let mut q = sqlx::query(&sql).bind(ts);
    for id in callback_ids {
        q = q.bind(id);
    }
    q.execute(pool).await?;
    Ok(())
}

// =============================================================================
// Message Operations
// =============================================================================

/// Create a message from any sender type to an agent.
///
/// Attachments are stored as a JSON array of file paths — the executor resolves
/// them to binary/text ContentParts at processing time.
pub async fn create_message(
    pool: &SqlitePool,
    sender: &MessageSender,
    to_agent: &str,
    msg_type: MessageType,
    workstream: Option<&str>,
    payload: &str,
    callback_id: Option<&str>,
    attachments: Option<&[String]>,
) -> Result<Message, sqlx::Error> {
    let id = new_id();
    let ts = now();
    let attachments_json = attachments.map(|a| serde_json::to_string(a).unwrap());

    sqlx::query(
        "INSERT INTO messages (id, to_agent, msg_type, workstream, payload, callback_id, processed, created_at, attachments, sender_kind, sender_id)
         VALUES (?, ?, ?, ?, ?, ?, 0, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(to_agent)
    .bind(msg_type.as_str())
    .bind(workstream)
    .bind(payload)
    .bind(callback_id)
    .bind(ts)
    .bind(&attachments_json)
    .bind(sender.kind_str())
    .bind(sender.id())
    .execute(pool)
    .await?;

    Ok(Message {
        id,
        sender: sender.clone(),
        to_agent: to_agent.to_string(),
        msg_type,
        workstream: workstream.map(String::from),
        payload: payload.to_string(),
        callback_id: callback_id.map(String::from),
        processed: false,
        created_at: ts,
        attachments: attachments.map(|a| a.to_vec()),
    })
}

/// Get the oldest unprocessed message for an agent.
///
/// Priority ordering:
/// 1. Priority messages (bypass workstream filter, FIFO)
/// 2. CallbackResponse messages (bypass workstream filter - guaranteed delivery)
/// 3. CallbackFailed messages (bypass workstream filter - guaranteed delivery)
/// 4. Regular messages (respects workstream filter, FIFO)
pub async fn get_next_message(
    pool: &SqlitePool,
    agent_id: &str,
    workstream: Option<&str>,
) -> Result<Option<Message>, sqlx::Error> {
    // Consolidated single query using UNION ALL with priority ordering
    // Priority: priority (1) > callback_response (2) > callback_failed (3) > system (4) > regular (5)
    let row = match workstream {
        Some(ws) => {
            sqlx::query_as::<_, MessageRow>(&format!(
                "SELECT {MESSAGE_COLUMNS} FROM (
                    SELECT *, 1 as priority FROM messages
                    WHERE to_agent = ? AND processed = 0 AND msg_type = 'priority'
                    UNION ALL
                    SELECT *, 2 as priority FROM messages
                    WHERE to_agent = ? AND processed = 0 AND msg_type = 'callback_response'
                    UNION ALL
                    SELECT *, 3 as priority FROM messages
                    WHERE to_agent = ? AND processed = 0 AND msg_type = 'callback_failed'
                    UNION ALL
                    SELECT *, 4 as priority FROM messages
                    WHERE to_agent = ? AND processed = 0 AND msg_type = 'system'
                    UNION ALL
                    SELECT *, 5 as priority FROM messages
                    WHERE to_agent = ? AND processed = 0 AND workstream = ?
                ) ORDER BY priority ASC, created_at ASC LIMIT 1"
            ))
            .bind(agent_id)
            .bind(agent_id)
            .bind(agent_id)
            .bind(agent_id)
            .bind(agent_id)
            .bind(ws)
            .fetch_optional(pool)
            .await?
        }
        None => {
            sqlx::query_as::<_, MessageRow>(&format!(
                "SELECT {MESSAGE_COLUMNS} FROM (
                    SELECT *, 1 as priority FROM messages
                    WHERE to_agent = ? AND processed = 0 AND msg_type = 'priority'
                    UNION ALL
                    SELECT *, 2 as priority FROM messages
                    WHERE to_agent = ? AND processed = 0 AND msg_type = 'callback_response'
                    UNION ALL
                    SELECT *, 3 as priority FROM messages
                    WHERE to_agent = ? AND processed = 0 AND msg_type = 'callback_failed'
                    UNION ALL
                    SELECT *, 4 as priority FROM messages
                    WHERE to_agent = ? AND processed = 0 AND msg_type = 'system'
                    UNION ALL
                    SELECT *, 5 as priority FROM messages
                    WHERE to_agent = ? AND processed = 0
                ) ORDER BY priority ASC, created_at ASC LIMIT 1"
            ))
            .bind(agent_id)
            .bind(agent_id)
            .bind(agent_id)
            .bind(agent_id)
            .bind(agent_id)
            .fetch_optional(pool)
            .await?
        }
    };
    Ok(row.map(row_to_message))
}

pub async fn mark_message_processed(pool: &SqlitePool, id: &str) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE messages SET processed = 1 WHERE id = ?")
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}

// =============================================================================
// Callback Operations
// =============================================================================

/// Create a callback obligation.
///
/// - `asker` carries the originator identity. Agent and user asks set
///   `MessageSender::{Agent,User}(id)`; ephemeral-schedule fork spawn callbacks
///   set `MessageSender::System`.
/// - `to_agent: None` = user-facing callback (from `ask_user`); `Some(id)` = agent-to-agent.
/// - `target_user: Some(id)` restricts which user can fulfill (strict targeting).
///   Only meaningful when `to_agent` is `None`. If `None`, any authenticated user can answer.
///
/// Sacred invariant: agents cannot be auto-terminated while they hold pending obligations.
pub async fn create_callback(
    pool: &SqlitePool,
    asker: &MessageSender,
    to_agent: Option<&str>,
    expected_wait_secs: u64,
    target_user: Option<&str>,
    question: Option<&str>,
    options: Option<&[String]>,
    purpose: Option<&str>,
    purpose_ref: Option<&str>,
) -> Result<Callback, sqlx::Error> {
    let id = new_id();
    let ts = now();
    let options_json = options.map(|o| serde_json::to_string(o).unwrap());
    let sender_kind = asker.kind_str();
    let sender_id = asker.id();

    sqlx::query(
        "INSERT INTO callbacks (id, sender_kind, sender_id, to_agent, status, created_at, expected_wait_secs, target_user_id, question, options, purpose, purpose_ref)
         VALUES (?, ?, ?, ?, 'pending', ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(sender_kind)
    .bind(sender_id)
    .bind(to_agent)
    .bind(ts)
    .bind(expected_wait_secs as i64)
    .bind(target_user)
    .bind(question)
    .bind(&options_json)
    .bind(purpose)
    .bind(purpose_ref)
    .execute(pool)
    .await?;

    Ok(Callback {
        id,
        asker: asker.clone(),
        to_agent: to_agent.map(String::from),
        status: CallbackStatus::Pending,
        created_at: ts,
        expected_wait_secs: expected_wait_secs as i64,
        last_pinged_at: None,
        target_user_id: target_user.map(String::from),
        question: question.map(String::from),
        options: options.map(|o| o.to_vec()),
        purpose: purpose.map(String::from),
        purpose_ref: purpose_ref.map(String::from),
        response_payload: None,
        resolved_at: None,
        fail_reason: None,
        // Freshly created; the persistent target is re-derived on read surfaces.
        target_id: None,
        kind: classify_callback_kind(asker, purpose, question),
    })
}

/// Persist the responder's answer on the callback row. Called from
/// `send_message`'s fulfill path before flipping the callback to `fulfilled`,
/// for every asker kind. Originally user-only (users have no inbox, so the
/// column was the delivery channel); broadened to all askers so a future
/// `GET /agents/{id}/asked-questions` endpoint can backfill SSE-missed
/// callback responses by column lookup rather than joining through
/// `messages`. `GET /callbacks/asked` still reads it for user-askers.
pub async fn set_callback_response_payload(
    pool: &SqlitePool,
    callback_id: &str,
    response_payload: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE callbacks SET response_payload = ? WHERE id = ?")
        .bind(response_payload)
        .bind(callback_id)
        .execute(pool)
        .await?;
    Ok(())
}

/// User's outbound callbacks — pending and recently-fulfilled with response.
/// Strictly filtered by user-asker rows so multiplayer users only see their own asks.
pub async fn get_user_asked_callbacks(
    pool: &SqlitePool,
    user_id: &str,
) -> Result<Vec<Callback>, sqlx::Error> {
    sqlx::query_as::<_, CallbackRow>(&format!(
        "SELECT {CALLBACK_COLUMNS}
         FROM callbacks
         WHERE sender_kind = 'user' AND sender_id = ?
         ORDER BY created_at DESC"
    ))
    .bind(user_id)
    .fetch_all(pool)
    .await
    .map(|rows| rows.into_iter().map(row_to_callback).collect())
}

pub async fn fulfill_callback(pool: &SqlitePool, id: &str) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE callbacks SET status = 'fulfilled', resolved_at = ? WHERE id = ?")
        .bind(now())
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}

pub async fn fail_callback(pool: &SqlitePool, id: &str, reason: &str) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE callbacks SET status = 'failed', resolved_at = ?, fail_reason = ? WHERE id = ?",
    )
    .bind(now())
    .bind(reason)
    .bind(id)
    .execute(pool)
    .await?;
    Ok(())
}

/// Get callbacks that this agent must fulfill (obligations).
/// Agents cannot terminate while they have pending obligations.
pub async fn get_pending_obligations(
    pool: &SqlitePool,
    agent_id: &str,
) -> Result<Vec<Callback>, sqlx::Error> {
    sqlx::query_as::<_, CallbackRow>(&format!(
        "SELECT {CALLBACK_COLUMNS}
         FROM callbacks WHERE to_agent = ? AND status = 'pending'"
    ))
    .bind(agent_id)
    .fetch_all(pool)
    .await
    .map(|rows| rows.into_iter().map(row_to_callback).collect())
}

/// Get a callback by ID (for validation).
pub async fn get_callback(pool: &SqlitePool, id: &str) -> Result<Option<Callback>, sqlx::Error> {
    sqlx::query_as::<_, CallbackRow>(&format!(
        "SELECT {CALLBACK_COLUMNS}
         FROM callbacks WHERE id = ?"
    ))
    .bind(id)
    .fetch_optional(pool)
    .await
    .map(|opt| opt.map(row_to_callback))
}

/// Get callbacks this agent is waiting for (sent CallbackRequest, awaiting response).
/// Agents cannot terminate while awaiting callbacks.
pub async fn get_awaiting_callbacks(
    pool: &SqlitePool,
    agent_id: &str,
) -> Result<Vec<Callback>, sqlx::Error> {
    sqlx::query_as::<_, CallbackRow>(&format!(
        "SELECT {CALLBACK_COLUMNS}
         FROM callbacks WHERE sender_kind = 'agent' AND sender_id = ? AND status = 'pending'"
    ))
    .bind(agent_id)
    .fetch_all(pool)
    .await
    .map(|rows| rows.into_iter().map(row_to_callback).collect())
}

/// Outbound pending callback with the target agent's title and status joined in.
/// Used by the `list_pending_callbacks` tool so agents can see who they're waiting on
/// — and whether that agent is still alive — before spawning a replacement.
///
/// `response_queued` is true when the callback has already been fulfilled by
/// the responder but the response message is still sitting in the caller's
/// inbox unprocessed. This happens when many siblings reply near-simultaneously:
/// Saturn processes one message per turn, so responses #2..N wait. Without this
/// flag, the caller sees those callbacks "drop off" the pending list and may
/// wrongly respawn agents whose answers are already on the way.
#[derive(Debug, Clone)]
pub struct OutboundPendingCallback {
    pub id: String,
    pub to_agent_id: Option<String>,
    pub to_agent_title: Option<String>,
    pub to_agent_status: Option<String>,
    pub created_at: i64,
    pub expected_wait_secs: i64,
    pub last_pinged_at: Option<i64>,
    pub question: Option<String>,
    pub response_queued: bool,
}

pub async fn list_outbound_pending_callbacks(
    pool: &SqlitePool,
    from_agent: &str,
) -> Result<Vec<OutboundPendingCallback>, sqlx::Error> {
    // Two buckets unioned:
    //   1. status = 'pending' — responder hasn't replied yet (response_queued = 0).
    //   2. status = 'fulfilled' AND a corresponding callback_response message is
    //      still unprocessed in the caller's inbox (response_queued = 1).
    // Both are "open from the caller's perspective" — the caller hasn't seen
    // the answer in history yet, so listing them prevents duplicate respawns.
    let rows: Vec<(String, Option<String>, Option<String>, Option<String>, i64, i64, Option<i64>, Option<String>, i64)> = sqlx::query_as(
        "SELECT * FROM (
           SELECT c.id, c.to_agent, a.title, a.status, c.created_at, c.expected_wait_secs, c.last_pinged_at, c.question, 0 as response_queued
           FROM callbacks c
           LEFT JOIN agents a ON a.id = c.to_agent
           WHERE c.sender_kind = 'agent' AND c.sender_id = ? AND c.status = 'pending'
           UNION ALL
           SELECT c.id, c.to_agent, a.title, a.status, c.created_at, c.expected_wait_secs, c.last_pinged_at, c.question, 1 as response_queued
           FROM callbacks c
           LEFT JOIN agents a ON a.id = c.to_agent
           WHERE c.sender_kind = 'agent' AND c.sender_id = ? AND c.status = 'fulfilled'
             AND EXISTS (
               SELECT 1 FROM messages m
               WHERE m.callback_id = c.id
                 AND m.to_agent = c.sender_id
                 AND m.msg_type = 'callback_response'
                 AND m.processed = 0
             )
         ) ORDER BY created_at ASC",
    )
    .bind(from_agent)
    .bind(from_agent)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(
            |(
                id,
                to_agent_id,
                to_agent_title,
                to_agent_status,
                created_at,
                expected_wait_secs,
                last_pinged_at,
                question,
                response_queued,
            )| {
                OutboundPendingCallback {
                    id,
                    to_agent_id,
                    to_agent_title,
                    to_agent_status,
                    created_at,
                    expected_wait_secs,
                    last_pinged_at,
                    question,
                    response_queued: response_queued != 0,
                }
            },
        )
        .collect())
}

/// Inbound pending obligation: a callback this agent owes a response on,
/// joined with the requester's title for display. Mirrors `OutboundPendingCallback`
/// so the `list_pending_callbacks` tool can surface both directions symmetrically.
#[derive(Debug, Clone)]
pub struct InboundPendingObligation {
    pub id: String,
    pub from_agent_id: Option<String>,
    pub from_agent_title: Option<String>,
    pub created_at: i64,
    pub expected_wait_secs: i64,
    pub last_pinged_at: Option<i64>,
    pub question: Option<String>,
}

pub async fn list_inbound_pending_obligations(
    pool: &SqlitePool,
    to_agent: &str,
) -> Result<Vec<InboundPendingObligation>, sqlx::Error> {
    // LEFT JOIN keyed on agent-asker rows only — user/system askers join NULL
    // and the consumer renders them via the (None, None) display arm.
    let rows: Vec<(
        String,
        Option<String>,
        Option<String>,
        i64,
        i64,
        Option<i64>,
        Option<String>,
    )> = sqlx::query_as(
        "SELECT c.id,
                CASE WHEN c.sender_kind = 'agent' THEN c.sender_id ELSE NULL END,
                a.title,
                c.created_at, c.expected_wait_secs, c.last_pinged_at, c.question
         FROM callbacks c
         LEFT JOIN agents a ON c.sender_kind = 'agent' AND a.id = c.sender_id
         WHERE c.to_agent = ? AND c.status = 'pending'
         ORDER BY c.created_at ASC",
    )
    .bind(to_agent)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(
            |(
                id,
                from_agent_id,
                from_agent_title,
                created_at,
                expected_wait_secs,
                last_pinged_at,
                question,
            )| {
                InboundPendingObligation {
                    id,
                    from_agent_id,
                    from_agent_title,
                    created_at,
                    expected_wait_secs,
                    last_pinged_at,
                    question,
                }
            },
        )
        .collect())
}

// =============================================================================
// Agent History Operations (Structured ChatMessage storage)
// =============================================================================

use genai::chat::ChatMessage;

/// Append a ChatMessage to agent's conversation history.
/// Stores the full structured message as JSON.
pub async fn append_history_message(
    pool: &SqlitePool,
    agent_id: &str,
    message: &ChatMessage,
    message_id: Option<&str>,
    from_label: Option<&str>,
) -> Result<(), sqlx::Error> {
    let id = new_id();
    let ts = now();
    let json = serde_json::to_string(message)
        .map_err(|e| sqlx::Error::Protocol(format!("ChatMessage serialization failed: {}", e)))?;

    sqlx::query(
        "INSERT INTO agent_history (id, agent_id, message_json, message_id, from_label, created_at)
         VALUES (?, ?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(agent_id)
    .bind(&json)
    .bind(message_id)
    .bind(from_label)
    .bind(ts)
    .execute(pool)
    .await?;

    Ok(())
}

/// Check if a history entry already exists for a given message ID.
/// Used for idempotent user message append on re-dispatch after executor failure.
pub async fn has_history_for_message(
    pool: &SqlitePool,
    agent_id: &str,
    message_id: &str,
) -> Result<bool, sqlx::Error> {
    let row: (i64,) =
        sqlx::query_as("SELECT COUNT(*) FROM agent_history WHERE agent_id = ? AND message_id = ?")
            .bind(agent_id)
            .bind(message_id)
            .fetch_one(pool)
            .await?;
    Ok(row.0 > 0)
}

/// Parent's max `agent_history.rowid` at fork time, used as the upper bound on
/// inherited rows. SQLite ROWID is monotonic so this gives correct
/// insertion-order bounds (agent_history.id is a UUIDv4 and is NOT sortable —
/// see the `ephemeral_history_snapshot_rowid` column comment in the migration).
/// Returns None if the target has no history rows yet.
pub async fn get_latest_history_rowid(
    pool: &SqlitePool,
    agent_id: &str,
) -> Result<Option<i64>, sqlx::Error> {
    // MAX over an empty set returns NULL; sqlx surfaces that as None.
    let row: Option<(Option<i64>,)> =
        sqlx::query_as("SELECT MAX(rowid) FROM agent_history WHERE agent_id = ?")
            .bind(agent_id)
            .fetch_optional(pool)
            .await?;
    Ok(row.and_then(|(r,)| r))
}

/// Snapshot rowid for an ephemeral fork that should start from the target's
/// last settled turn rather than from whatever turn the target happens to be
/// mid-way through. The executor appends the inbound message's user-row to
/// `agent_history` at turn start (`build_message_history`) and the partial
/// assistant/tool rows as the turn proceeds, so `get_latest_history_rowid`
/// taken while the target is replying would seed the fork with that
/// half-finished turn. Instead we snapshot just before the in-flight turn's
/// first row.
///
/// The in-flight turn's anchor is the history row whose `message_id` references
/// a message that is still `processed = 0`. Only inbound user-rows carry a
/// non-null `message_id`, and `post_turn_cleanup` marks the message processed
/// at turn end — including on interrupt — so such a row exists ONLY during a
/// genuine in-flight turn, and at most one (turns serialize per agent; a queued
/// message gets its history row only when its own turn starts). `MIN` is
/// defensive. Returns `anchor - 1` so `rowid <= snapshot` excludes the whole
/// in-flight turn; falls back to `get_latest_history_rowid` when the target is
/// idle (no in-flight row, or the inbound row isn't written yet).
pub async fn get_pre_inflight_snapshot_rowid(
    pool: &SqlitePool,
    agent_id: &str,
) -> Result<Option<i64>, sqlx::Error> {
    let row: Option<(Option<i64>,)> = sqlx::query_as(
        "SELECT MIN(h.rowid) FROM agent_history h
         JOIN messages m ON m.id = h.message_id
         WHERE h.agent_id = ? AND m.processed = 0",
    )
    .bind(agent_id)
    .fetch_optional(pool)
    .await?;
    if let Some((Some(anchor),)) = row {
        // Inherit everything strictly before the in-flight turn's anchor row.
        return Ok(Some(anchor - 1));
    }
    get_latest_history_rowid(pool, agent_id).await
}

/// Walk back from the end of inherited parent rows and drop any whose
/// `from_label` is neither `'self'` nor `'system'`. The motivation is the
/// "dangling user prompt" case: target was mid-turn or had queued messages at
/// fork time, so its last row is an incoming `'user'` / `'<agent_id>:...'`
/// message with no answering `'self'` row. Without this trim, the fork's
/// history ends in two consecutive user-role messages (parent's dangling
/// prompt + fork's own incoming question) and the LLM gets confused about
/// which one to answer.
fn trim_trailing_non_self(rows: &mut Vec<(String, Option<String>)>) {
    while let Some((_, label)) = rows.last() {
        match label.as_deref() {
            Some("self") | Some("system") => break,
            _ => {
                rows.pop();
            }
        }
    }
}

/// Load all history messages for an agent, ordered by creation time.
/// Returns structured ChatMessage objects.
///
/// For ephemeral forks (`agent.ephemeral_parent_id IS NOT NULL`), the history
/// is the union of:
/// 1. Parent's rows where `rowid <= ephemeral_history_snapshot_rowid`, with the
///    trailing-non-self trim applied.
/// 2. The fork's own rows.
///
/// This is the "virtual history seeding" mechanism — see spec
/// `(private notes)`.
pub async fn get_history_messages(
    pool: &SqlitePool,
    agent_id: &str,
) -> Result<Vec<ChatMessage>, sqlx::Error> {
    let agent = get_agent(pool, agent_id).await?;

    let mut parent_rows: Vec<(String, Option<String>)> = Vec::new();
    if let Some(a) = &agent {
        if let (Some(parent_id), Some(snap)) = (
            a.ephemeral_parent_id.as_deref(),
            a.ephemeral_history_snapshot_rowid,
        ) {
            parent_rows = sqlx::query_as(
                "SELECT message_json, from_label FROM agent_history
                 WHERE agent_id = ? AND rowid <= ? ORDER BY rowid ASC",
            )
            .bind(parent_id)
            .bind(snap)
            .fetch_all(pool)
            .await?;
            trim_trailing_non_self(&mut parent_rows);
        }
    }

    let own_rows: Vec<(String,)> = sqlx::query_as(
        "SELECT message_json FROM agent_history
         WHERE agent_id = ? ORDER BY rowid ASC",
    )
    .bind(agent_id)
    .fetch_all(pool)
    .await?;

    let mut out = Vec::with_capacity(parent_rows.len() + own_rows.len());
    for (json, _) in parent_rows {
        if let Ok(m) = serde_json::from_str(&json).map_err(|e| {
            warn!(agent_id = %agent_id, error = %e, "Corrupted inherited history entry, skipping");
            e
        }) {
            out.push(m);
        }
    }
    for (json,) in own_rows {
        if let Ok(m) = serde_json::from_str(&json).map_err(|e| {
            warn!(agent_id = %agent_id, error = %e, "Corrupted history entry, skipping");
            e
        }) {
            out.push(m);
        }
    }
    Ok(out)
}

/// Get raw history entries with timestamps for API exposure.
/// Returns each entry as a JSON value (parsed ChatMessage) with created_at added.
pub async fn get_history_entries(
    pool: &SqlitePool,
    agent_id: &str,
    limit: i64,
    offset: i64,
    order: HistoryOrder,
) -> Result<Vec<serde_json::Value>, sqlx::Error> {
    let query_str = match order {
        HistoryOrder::Asc => {
            "SELECT message_json, created_at, from_label FROM agent_history
             WHERE agent_id = ? ORDER BY created_at ASC LIMIT ? OFFSET ?"
        }
        HistoryOrder::Desc => {
            "SELECT message_json, created_at, from_label FROM agent_history
             WHERE agent_id = ? ORDER BY created_at DESC LIMIT ? OFFSET ?"
        }
    };
    let rows: Vec<(String, i64, Option<String>)> = sqlx::query_as(query_str)
        .bind(agent_id)
        .bind(limit)
        .bind(offset)
        .fetch_all(pool)
        .await?;

    Ok(rows
        .into_iter()
        .filter_map(|(json, created_at, from_label)| {
            let mut val: serde_json::Value = serde_json::from_str(&json)
                .map_err(|e| {
                    warn!(agent_id = %agent_id, error = %e, "Corrupted history entry, skipping");
                    e
                })
                .ok()?;
            if let Some(obj) = val.as_object_mut() {
                obj.insert("created_at".to_string(), serde_json::json!(created_at));
                if let Some(from) = from_label {
                    obj.insert("from".to_string(), serde_json::json!(from));
                }
            }
            Some(val)
        })
        .collect())
}

/// Replace all history for an agent with a single compacted summary.
/// Used during auto-compaction to reduce context size.
pub async fn replace_history_with_summary(
    pool: &SqlitePool,
    agent_id: &str,
    summary_message: &ChatMessage,
) -> Result<(), sqlx::Error> {
    let id = new_id();
    let ts = now();
    let json = serde_json::to_string(summary_message)
        .map_err(|e| sqlx::Error::Protocol(format!("ChatMessage serialization failed: {}", e)))?;

    let mut tx = pool.begin().await?;

    // Delete all existing history for this agent
    sqlx::query("DELETE FROM agent_history WHERE agent_id = ?")
        .bind(agent_id)
        .execute(&mut *tx)
        .await?;

    // Insert the summary as the new history
    sqlx::query(
        "INSERT INTO agent_history (id, agent_id, message_json, message_id, from_label, created_at)
         VALUES (?, ?, ?, NULL, 'system', ?)",
    )
    .bind(&id)
    .bind(agent_id)
    .bind(&json)
    .bind(ts)
    .execute(&mut *tx)
    .await?;

    tx.commit().await?;

    Ok(())
}

/// Replace the *prefix* of an agent's history (rows with `rowid < tail_start_rowid`)
/// with a single summary, keeping the tail rows verbatim and preserving their
/// ordering. The summary lands at the start of the resulting history.
///
/// Implementation: read tail rows + metadata, delete every row, insert the
/// summary first, then re-insert each tail row in its original order. The
/// re-inserts get fresh (ascending) rowids so `ORDER BY rowid ASC` reads
/// summary-then-tail correctly; original `id` / `message_id` / `from_label` /
/// `created_at` per tail row are preserved.
pub async fn replace_history_prefix_with_summary(
    pool: &SqlitePool,
    agent_id: &str,
    summary_message: &ChatMessage,
    tail_start_rowid: i64,
) -> Result<(), sqlx::Error> {
    if tail_start_rowid <= 0 {
        // Callers always derive this from an existing rowid (≥ 1). A zero or
        // negative value means caller's index → rowid translation is broken;
        // proceeding would either replace nothing (whole history becomes tail)
        // or behave like `replace_history_with_summary`. Refuse and let the
        // caller surface a clearer error.
        return Err(sqlx::Error::Protocol(format!(
            "replace_history_prefix_with_summary called with non-positive tail_start_rowid {} for agent {}",
            tail_start_rowid, agent_id
        )));
    }
    let summary_id = new_id();
    let summary_json = serde_json::to_string(summary_message)
        .map_err(|e| sqlx::Error::Protocol(format!("ChatMessage serialization failed: {}", e)))?;

    let mut tx = pool.begin().await?;

    let tail_rows: Vec<(String, String, Option<String>, Option<String>, i64)> = sqlx::query_as(
        "SELECT id, message_json, message_id, from_label, created_at
         FROM agent_history
         WHERE agent_id = ? AND rowid >= ?
         ORDER BY rowid ASC",
    )
    .bind(agent_id)
    .bind(tail_start_rowid)
    .fetch_all(&mut *tx)
    .await?;

    // Summary timestamp must sort BEFORE the earliest preserved tail row so
    // the public `GET /agents/:id/history` endpoint (which orders by
    // `created_at`, not rowid) shows summary first. Using `now()` would put
    // it after the tail under ASC ordering, scrambling the API view. Fall
    // back to `now()` only when the tail is empty (degenerate case).
    let summary_ts = tail_rows
        .iter()
        .map(|(_, _, _, _, ts)| *ts)
        .min()
        .map(|earliest| earliest.saturating_sub(1))
        .unwrap_or_else(now);

    sqlx::query("DELETE FROM agent_history WHERE agent_id = ?")
        .bind(agent_id)
        .execute(&mut *tx)
        .await?;

    sqlx::query(
        "INSERT INTO agent_history (id, agent_id, message_json, message_id, from_label, created_at)
         VALUES (?, ?, ?, NULL, 'system', ?)",
    )
    .bind(&summary_id)
    .bind(agent_id)
    .bind(&summary_json)
    .bind(summary_ts)
    .execute(&mut *tx)
    .await?;

    for (id, json, message_id, from_label, created_at) in tail_rows {
        sqlx::query(
            "INSERT INTO agent_history (id, agent_id, message_json, message_id, from_label, created_at)
             VALUES (?, ?, ?, ?, ?, ?)",
        )
        .bind(&id)
        .bind(agent_id)
        .bind(&json)
        .bind(&message_id)
        .bind(&from_label)
        .bind(created_at)
        .execute(&mut *tx)
        .await?;
    }

    tx.commit().await?;

    Ok(())
}

/// Read each history row's `rowid` (ascending) along with its position in the
/// in-memory ChatMessage view returned by `get_history_messages`. Used by
/// compaction to translate a tail-start *message index* into a tail-start
/// *rowid* for `replace_history_prefix_with_summary`.
///
/// Only own rows are returned. Inherited ephemeral-parent rows live in a
/// different agent_id and are not deletable from here.
pub async fn get_own_history_rowids(
    pool: &SqlitePool,
    agent_id: &str,
) -> Result<Vec<i64>, sqlx::Error> {
    let rows: Vec<(i64,)> =
        sqlx::query_as("SELECT rowid FROM agent_history WHERE agent_id = ? ORDER BY rowid ASC")
            .bind(agent_id)
            .fetch_all(pool)
            .await?;
    Ok(rows.into_iter().map(|(r,)| r).collect())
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

/// Handle forced termination: mark pending obligations as failed, send CallbackFailed messages.
/// Wrapped in a transaction to avoid partial failure (some callbacks failed, others orphaned).
pub async fn fail_pending_obligations(
    pool: &SqlitePool,
    dead_agent_id: &str,
    reason: ObligationFailReason,
) -> Result<Vec<Callback>, sqlx::Error> {
    let mut tx = pool.begin().await?;

    // Read obligations INSIDE the transaction to avoid race conditions
    let obligations: Vec<Callback> = sqlx::query_as::<_, CallbackRow>(&format!(
        "SELECT {CALLBACK_COLUMNS}
         FROM callbacks WHERE to_agent = ? AND to_agent IS NOT NULL AND status = 'pending'"
    ))
    .bind(dead_agent_id)
    .fetch_all(&mut *tx)
    .await?
    .into_iter()
    .map(row_to_callback)
    .collect();

    if obligations.is_empty() {
        tx.commit().await?;
        return Ok(obligations);
    }

    for callback in &obligations {
        sqlx::query(
            "UPDATE callbacks SET status = 'failed', resolved_at = ?, fail_reason = ? WHERE id = ?",
        )
        .bind(now())
        .bind(reason.as_str())
        .bind(&callback.id)
        .execute(&mut *tx)
        .await?;

        // Notify the asker via their inbox — but only for agent-asker
        // callbacks. User/system askers have no inbox; the lifecycle layer
        // emits `UserCallbackFailed` SSE for user askers when it reads the
        // returned Vec<Callback>, and system askers need no notification.
        if let MessageSender::Agent(asker_agent) = &callback.asker {
            let msg_id = new_id();
            let ts = now();
            // Raw insert (mid-transaction; create_message takes only &SqlitePool).
            // Sender attribution via (sender_kind, sender_id); omitting them
            // would default to 'user' + NULL and misattribute the cascade
            // message as from a phantom unknown user.
            sqlx::query(
                "INSERT INTO messages (id, to_agent, msg_type, workstream, payload, callback_id, processed, created_at, attachments, sender_kind, sender_id)
                 VALUES (?, ?, 'callback_failed', NULL, ?, ?, 0, ?, NULL, 'agent', ?)",
            )
            .bind(&msg_id)
            .bind(asker_agent)
            .bind(reason.cascade_inbox_payload())
            .bind(&callback.id)
            .bind(ts)
            .bind(dead_agent_id)
            .execute(&mut *tx)
            .await?;
        }
    }

    tx.commit().await?;

    Ok(obligations)
}

/// Fail callbacks where this agent is the asker (agent-asker rows matching
/// `dead_agent_id`) and an agent — not the user — is the responder. Used for
/// the ephemeral cascade: when an ephemeral fork terminates, any outstanding
/// asks it made should fail so downstream ephemeral forks (that were going to
/// answer this agent) can cascade-terminate via their own
/// `auto_terminate_after_callback` hooks.
///
/// Returns the failed callbacks so the caller can both emit `CallbackFailed`
/// SSE events and fire `lifecycle::maybe_auto_terminate_after_callback` for each
/// `to_agent` — that's the cascade engine. Wrapped in a transaction to avoid
/// partial failure. Mirrors `fail_pending_obligations` but inverse-direction.
pub async fn fail_outgoing_asks(
    pool: &SqlitePool,
    dead_agent_id: &str,
) -> Result<Vec<Callback>, sqlx::Error> {
    let mut tx = pool.begin().await?;

    let asks: Vec<Callback> = sqlx::query_as::<_, CallbackRow>(&format!(
        "SELECT {CALLBACK_COLUMNS}
         FROM callbacks WHERE sender_kind = 'agent' AND sender_id = ? AND to_agent IS NOT NULL AND status = 'pending'"
    ))
    .bind(dead_agent_id)
    .fetch_all(&mut *tx)
    .await?
    .into_iter()
    .map(row_to_callback)
    .collect();

    if asks.is_empty() {
        tx.commit().await?;
        return Ok(asks);
    }

    for callback in &asks {
        sqlx::query(
            "UPDATE callbacks SET status = 'failed', resolved_at = ?, fail_reason = ? WHERE id = ?",
        )
        .bind(now())
        .bind(ASKER_TERMINATED_REASON)
        .bind(&callback.id)
        .execute(&mut *tx)
        .await?;

        if let Some(to) = &callback.to_agent {
            let msg_id = new_id();
            let ts = now();
            sqlx::query(
                "INSERT INTO messages (id, to_agent, msg_type, workstream, payload, callback_id, processed, created_at, attachments, sender_kind, sender_id)
                 VALUES (?, ?, 'callback_failed', NULL, ?, ?, 0, ?, NULL, 'agent', ?)",
            )
            .bind(&msg_id)
            .bind(to)
            .bind("Asker terminated before receiving response")
            .bind(&callback.id)
            .bind(ts)
            .bind(dead_agent_id)
            .execute(&mut *tx)
            .await?;
        }
    }

    tx.commit().await?;

    Ok(asks)
}

/// Cancel pending user-facing callbacks (from ask_user) when the asking agent is
/// terminated. Returns the IDs of the callbacks that were failed so callers can
/// emit matching SSE events.
pub async fn fail_awaiting_user_callbacks(
    pool: &SqlitePool,
    agent_id: &str,
) -> Result<Vec<String>, sqlx::Error> {
    let mut tx = pool.begin().await?;
    let ids: Vec<(String,)> = sqlx::query_as(
        "SELECT id FROM callbacks
         WHERE sender_kind = 'agent' AND sender_id = ? AND to_agent IS NULL AND status = 'pending'",
    )
    .bind(agent_id)
    .fetch_all(&mut *tx)
    .await?;
    for (id,) in &ids {
        sqlx::query(
            "UPDATE callbacks SET status = 'failed', resolved_at = ?, fail_reason = ? WHERE id = ?",
        )
        .bind(now())
        .bind(ASKER_TERMINATED_REASON)
        .bind(id)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(ids.into_iter().map(|(id,)| id).collect())
}

/// Get all pending user-facing callbacks this user can answer: untargeted (any
/// user) plus those specifically targeted at this user. Excludes callbacks
/// targeted at other users. Used by `GET /callbacks/pending` to prepopulate
/// questions when a user logs in.
pub async fn get_pending_user_callbacks(
    pool: &SqlitePool,
    user_id: &str,
) -> Result<Vec<Callback>, sqlx::Error> {
    sqlx::query_as::<_, CallbackRow>(&format!(
        "SELECT {CALLBACK_COLUMNS}
         FROM callbacks
         WHERE to_agent IS NULL AND status = 'pending'
           AND (target_user_id IS NULL OR target_user_id = ?)
         ORDER BY created_at ASC"
    ))
    .bind(user_id)
    .fetch_all(pool)
    .await
    .map(|rows| rows.into_iter().map(row_to_callback).collect())
}

/// Every question asked OF an agent: callbacks whose responder is an ephemeral
/// fork of `agent_id`, across ALL asker kinds (agent / user / system). Canvas-
/// shared (no per-user scoping) — backs the visualizer's Asked tab on refresh.
/// Paginated, newest first.
pub async fn get_asked_questions_for_agent(
    pool: &SqlitePool,
    agent_id: &str,
    limit: i64,
    offset: i64,
) -> Result<Vec<Callback>, sqlx::Error> {
    sqlx::query_as::<_, CallbackRow>(&format!(
        "{CALLBACK_SELECT_WITH_TARGET}
         WHERE a.ephemeral_parent_id = ?
         ORDER BY c.created_at DESC
         LIMIT ? OFFSET ?"
    ))
    .bind(agent_id)
    .bind(limit)
    .bind(offset)
    .fetch_all(pool)
    .await
    .map(|rows| rows.into_iter().map(row_to_callback).collect())
}

/// A single callback visible to `user_id`. Agent/system callbacks are canvas-
/// shared (visible to any authed user, matching `/agents/{id}/callbacks`); a
/// user-asker callback is private to its asker or its targeted answerer.
/// Returns `None` (→ 404) otherwise, so a caller can't probe others' asks.
pub async fn get_callback_visible_to_user(
    pool: &SqlitePool,
    id: &str,
    user_id: &str,
) -> Result<Option<Callback>, sqlx::Error> {
    sqlx::query_as::<_, CallbackRow>(&format!(
        "{CALLBACK_SELECT_WITH_TARGET}
         WHERE c.id = ?
           AND (c.sender_kind != 'user' OR c.sender_id = ? OR c.target_user_id = ?)"
    ))
    .bind(id)
    .bind(user_id)
    .bind(user_id)
    .fetch_optional(pool)
    .await
    .map(|opt| opt.map(row_to_callback))
}

/// Unified user-scoped callback list. `role`: `"asked"` (callbacks this user
/// asked) or `"pending"` (user-facing callbacks this user can answer). Optional
/// `agent` filters by the derived persistent target; optional `status` filters
/// lifecycle state. Paginated, newest first. The handler validates `role`.
pub async fn list_callbacks_for_user(
    pool: &SqlitePool,
    user_id: &str,
    role: CallbackRole,
    agent: Option<&str>,
    status: Option<&str>,
    limit: i64,
    offset: i64,
) -> Result<Vec<Callback>, sqlx::Error> {
    // Each role clause carries exactly one `?`, bound first as `user_id` below;
    // the optional agent/status clauses then LIMIT/OFFSET bind in that order.
    let role_clause = match role {
        CallbackRole::Asked => "c.sender_kind = 'user' AND c.sender_id = ?",
        // user-facing, still open, untargeted or targeted at this user.
        CallbackRole::Pending => {
            "c.to_agent IS NULL AND c.status = 'pending' AND (c.target_user_id IS NULL OR c.target_user_id = ?)"
        }
    };
    let mut clauses = vec![role_clause.to_string()];
    if agent.is_some() {
        clauses.push("COALESCE(a.ephemeral_parent_id, c.to_agent) = ?".to_string());
    }
    if status.is_some() {
        clauses.push("c.status = ?".to_string());
    }
    let sql = format!(
        "{CALLBACK_SELECT_WITH_TARGET} WHERE {} ORDER BY c.created_at DESC LIMIT ? OFFSET ?",
        clauses.join(" AND ")
    );
    let mut q = sqlx::query_as::<_, CallbackRow>(&sql).bind(user_id);
    if let Some(a) = agent {
        q = q.bind(a);
    }
    if let Some(s) = status {
        q = q.bind(s);
    }
    q.bind(limit)
        .bind(offset)
        .fetch_all(pool)
        .await
        .map(|rows| rows.into_iter().map(row_to_callback).collect())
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

/// Get messages in an agent's inbox.
pub async fn get_agent_inbox(
    pool: &SqlitePool,
    agent_id: &str,
    include_processed: bool,
) -> Result<Vec<Message>, sqlx::Error> {
    if include_processed {
        sqlx::query_as::<_, MessageRow>(&format!(
            "SELECT {MESSAGE_COLUMNS}
             FROM messages WHERE to_agent = ? ORDER BY created_at ASC"
        ))
        .bind(agent_id)
        .fetch_all(pool)
        .await
        .map(|rows| rows.into_iter().map(row_to_message).collect())
    } else {
        sqlx::query_as::<_, MessageRow>(&format!(
            "SELECT {MESSAGE_COLUMNS}
             FROM messages WHERE to_agent = ? AND processed = 0 ORDER BY created_at ASC"
        ))
        .bind(agent_id)
        .fetch_all(pool)
        .await
        .map(|rows| rows.into_iter().map(row_to_message).collect())
    }
}

/// Get messages sent by an agent (outbox).
pub async fn get_agent_outbox(
    pool: &SqlitePool,
    agent_id: &str,
    limit: i64,
    offset: i64,
) -> Result<Vec<Message>, sqlx::Error> {
    sqlx::query_as::<_, MessageRow>(&format!(
        "SELECT {MESSAGE_COLUMNS}
         FROM messages WHERE sender_kind = 'agent' AND sender_id = ? ORDER BY created_at DESC LIMIT ? OFFSET ?"
    ))
    .bind(agent_id)
    .bind(limit)
    .bind(offset)
    .fetch_all(pool)
    .await
    .map(|rows| rows.into_iter().map(row_to_message).collect())
}

/// Delete an unprocessed message. Returns true if deleted, false if not found or already processed.
pub async fn delete_unprocessed_message(
    pool: &SqlitePool,
    msg_id: &str,
) -> Result<bool, sqlx::Error> {
    let result = sqlx::query("DELETE FROM messages WHERE id = ? AND processed = 0")
        .bind(msg_id)
        .execute(pool)
        .await?;
    Ok(result.rows_affected() > 0)
}

/// Delete every unprocessed inbox message that originated from a given
/// trigger integration (watcher / schedule / webhook). Used by
/// `delete_watcher` / `delete_schedule` so deleting a trigger also
/// purges its already-enqueued-but-unread messages — without this the
/// agent would still process old fires from a deleted watcher on its
/// next dispatch, which contradicts the user's "kill the watcher"
/// intent. Match key is the `[trigger:<kind>:<integration_id>]` prefix
/// the runtime auto-prepends to every fire payload (see
/// `events::build_trigger_prefix`). Already-processed messages stay
/// (they're history; the agent already saw them).
pub async fn delete_pending_trigger_messages(
    pool: &SqlitePool,
    kind: &str,
    integration_id: &str,
) -> Result<u64, sqlx::Error> {
    let prefix = format!("[trigger:{}:{}]", kind, integration_id);
    let pattern = format!("{}%", prefix);
    let result = sqlx::query("DELETE FROM messages WHERE processed = 0 AND payload LIKE ?")
        .bind(pattern)
        .execute(pool)
        .await?;
    Ok(result.rows_affected())
}

/// List active workstreams with agent counts.
pub async fn list_workstreams(pool: &SqlitePool) -> Result<Vec<(String, i64)>, sqlx::Error> {
    sqlx::query_as(
        "SELECT workstream, COUNT(*) FROM agents
         WHERE workstream IS NOT NULL AND status != 'terminated'
         GROUP BY workstream ORDER BY workstream",
    )
    .fetch_all(pool)
    .await
}

/// Get agents in a specific workstream (non-terminated).
pub async fn get_workstream_agents(
    pool: &SqlitePool,
    workstream: &str,
) -> Result<Vec<Agent>, sqlx::Error> {
    sqlx::query_as::<_, AgentRow>(&format!(
        "SELECT {AGENT_COLUMNS} FROM agents WHERE workstream = ? AND status != 'terminated' ORDER BY created_at DESC"
    ))
    .bind(workstream)
    .fetch_all(pool)
    .await
    .map(|rows| rows.into_iter().map(row_to_agent).collect())
}

/// Graph node for visualization (subset of Agent fields).
#[derive(Debug, Clone, serde::Serialize)]
pub struct GraphNode {
    pub id: String,
    pub title: String,
    pub role: Option<String>,
    pub status: AgentStatus,
    pub workstream: Option<String>,
    pub parent_id: Option<String>,
    /// Set on ephemeral forks — points to the persistent agent whose history
    /// was inherited at fork time. The visualizer renders forks as orbital
    /// satellites of this id rather than as ordinary canvas citizens.
    pub ephemeral_parent_id: Option<String>,
}

/// Graph edge for visualization (message flow between agents/users/system).
///
/// `unprocessed_count` and `pending_callback_count` let the visualizer render
/// an edge as "live" regardless of `last_message_at`: as long as there's work
/// in-flight (unread inbox, open callback obligation) the edge stays visible
/// past the client-side 15-min fade TTL.
#[derive(Debug, Clone, serde::Serialize)]
pub struct GraphEdge {
    pub from: String,
    pub to: String,
    pub message_count: i64,
    pub last_message_at: i64,
    /// Messages on this edge still in the recipient's inbox (`processed = 0`).
    pub unprocessed_count: i64,
    /// Agent-to-agent callbacks from `from` → `to` with `status = 'pending'`.
    /// Always 0 for user / system edges — users don't owe callbacks to agents.
    pub pending_callback_count: i64,
    /// Edge kind: `"message"` for the existing message-flow edges, `"asked"` for
    /// transient ephemeral-ask edges (asker → target whose fork is answering).
    /// The visualizer renders "asked" with a dotted style; "message" stays
    /// solid. Defaults to `"message"` on deserialize so old clients/snapshots
    /// stay compatible.
    pub kind: String,
}

#[derive(sqlx::FromRow)]
struct GraphEdgeRow {
    sender_kind: String,
    sender_id: Option<String>,
    to_agent: String,
    message_count: i64,
    last_message_at: i64,
    unprocessed_count: i64,
}

#[derive(sqlx::FromRow)]
struct PendingCallbackCountRow {
    sender_id: String,
    to_agent: String,
    pending_callback_count: i64,
}

/// Get graph data: non-terminated agent nodes and message flow edges.
pub async fn get_graph_data(
    pool: &SqlitePool,
) -> Result<(Vec<GraphNode>, Vec<GraphEdge>), sqlx::Error> {
    let nodes: Vec<GraphNode> = sqlx::query_as::<_, AgentRow>(&format!(
        "SELECT {AGENT_COLUMNS} FROM agents WHERE status != 'terminated'"
    ))
    .fetch_all(pool)
    .await?
    .into_iter()
    .map(|r| {
        let agent = row_to_agent(r);
        GraphNode {
            id: agent.id,
            title: agent.title,
            role: agent.role,
            status: agent.status,
            workstream: agent.workstream,
            parent_id: agent.parent_id,
            ephemeral_parent_id: agent.ephemeral_parent_id,
        }
    })
    .collect();

    let edge_rows = sqlx::query_as::<_, GraphEdgeRow>(
        "SELECT sender_kind,
                sender_id,
                to_agent,
                COUNT(*)                                      AS message_count,
                MAX(created_at)                               AS last_message_at,
                SUM(CASE WHEN processed = 0 THEN 1 ELSE 0 END) AS unprocessed_count
         FROM messages
         GROUP BY sender_kind, sender_id, to_agent",
    )
    .fetch_all(pool)
    .await?;

    // Agent-to-agent pending callbacks only. User-facing (ask_user) callbacks
    // where `to_agent IS NULL` aren't edges in the agent graph — the visualizer
    // tracks those separately. User-asker and system-asker callbacks are
    // excluded via `sender_kind = 'agent'`; `pending_map` is keyed by agent id
    // and only consumed for the `sender_kind == "agent"` lookup below.
    let pending_callbacks = sqlx::query_as::<_, PendingCallbackCountRow>(
        "SELECT sender_id,
                to_agent AS to_agent,
                COUNT(*) AS pending_callback_count
         FROM callbacks
         WHERE status = 'pending'
           AND to_agent IS NOT NULL
           AND sender_kind = 'agent'
           AND sender_id IS NOT NULL
         GROUP BY sender_id, to_agent",
    )
    .fetch_all(pool)
    .await?;

    let pending_map: std::collections::HashMap<(String, String), i64> = pending_callbacks
        .into_iter()
        .map(|r| ((r.sender_id, r.to_agent), r.pending_callback_count))
        .collect();

    let mut edges: Vec<GraphEdge> = edge_rows
        .into_iter()
        .map(|r| {
            let from = match r.sender_kind.as_str() {
                "agent" => r.sender_id.clone().unwrap_or_else(|| "unknown".into()),
                "user" => format!("user:{}", r.sender_id.as_deref().unwrap_or("unknown")),
                "system" => "system".to_string(),
                _ => "unknown".to_string(),
            };
            let pending_callback_count = if r.sender_kind == "agent" {
                r.sender_id
                    .as_ref()
                    .and_then(|sid| pending_map.get(&(sid.clone(), r.to_agent.clone())).copied())
                    .unwrap_or(0)
            } else {
                0
            };
            GraphEdge {
                from,
                to: r.to_agent,
                message_count: r.message_count,
                last_message_at: r.last_message_at,
                unprocessed_count: r.unprocessed_count,
                pending_callback_count,
                kind: "message".to_string(),
            }
        })
        .collect();

    // Ephemeral "asked" edges: in-flight callbacks where the responder is a
    // fork. The edge points asker → fork's `ephemeral_parent_id` (the target
    // whose history was inherited), NOT asker → fork — readers trace cascade
    // chains by following these dotted edges across the canvas. Aggregated
    // per (asker, target) pair so N parallel asks to the same target render
    // as one edge with `pending_callback_count = N`. Handles both agent and
    // user askers — the SELECT computes a normalized asker key
    // (`<agent_id>` or `user:<user_id>`, matching the message-flow edge
    // convention above).
    let asked_rows: Vec<AskedEdgeRow> = sqlx::query_as(
        "SELECT CASE c.sender_kind
                  WHEN 'agent'  THEN c.sender_id
                  WHEN 'user'   THEN 'user:' || c.sender_id
                  WHEN 'system' THEN 'system'
                  ELSE 'unknown'
                END                                                AS asker,
                a.ephemeral_parent_id                              AS target,
                COUNT(*)                                           AS ask_count,
                MAX(c.created_at)                                  AS last_asked_at
         FROM callbacks c
         JOIN agents a ON a.id = c.to_agent
         WHERE c.status = 'pending'
           AND a.ephemeral_parent_id IS NOT NULL
         GROUP BY asker, a.ephemeral_parent_id",
    )
    .fetch_all(pool)
    .await?;

    for r in asked_rows {
        edges.push(GraphEdge {
            from: r.asker,
            to: r.target,
            message_count: 0,
            last_message_at: r.last_asked_at,
            unprocessed_count: 0,
            pending_callback_count: r.ask_count,
            kind: "asked".to_string(),
        });
    }

    Ok((nodes, edges))
}

#[derive(sqlx::FromRow)]
struct AskedEdgeRow {
    asker: String,
    target: String,
    ask_count: i64,
    last_asked_at: i64,
}

/// Get a message by ID (for validation in delete).
pub async fn get_message(pool: &SqlitePool, id: &str) -> Result<Option<Message>, sqlx::Error> {
    sqlx::query_as::<_, MessageRow>(&format!(
        "SELECT {MESSAGE_COLUMNS}
         FROM messages WHERE id = ?"
    ))
    .bind(id)
    .fetch_optional(pool)
    .await
    .map(|opt| opt.map(row_to_message))
}

// =============================================================================
// Settings Operations
// =============================================================================

pub async fn get_setting(pool: &SqlitePool, key: &str) -> Result<Option<String>, sqlx::Error> {
    sqlx::query_scalar("SELECT value FROM settings WHERE key = ?")
        .bind(key)
        .fetch_optional(pool)
        .await
}

pub async fn set_setting(pool: &SqlitePool, key: &str, value: &str) -> Result<(), sqlx::Error> {
    sqlx::query("INSERT OR REPLACE INTO settings (key, value) VALUES (?, ?)")
        .bind(key)
        .bind(value)
        .execute(pool)
        .await?;
    Ok(())
}

pub async fn delete_setting(pool: &SqlitePool, key: &str) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM settings WHERE key = ?")
        .bind(key)
        .execute(pool)
        .await?;
    Ok(())
}

// =============================================================================
// Tier-model settings (DB-overlaid view of `saturn.toml [tiers]`)
// =============================================================================

/// DB setting keys for the tier-model + default-tier surface. Kept centralized
/// so handler/loader/test sites can't drift from each other.
pub const TIER_KEY_CHEAP: &str = "tier_cheap";
pub const TIER_KEY_NORMAL: &str = "tier_normal";
pub const TIER_KEY_POWERFUL: &str = "tier_powerful";
pub const TIER_KEY_DEFAULT: &str = "default_tier";
pub const REASONING_EFFORT_KEY: &str = "default_reasoning_effort";

/// Read tier-model overrides from the `settings` table, fall back to
/// `saturn.toml [tiers]` / compile-time defaults per-key on miss. Any
/// stored alias that no longer resolves (operator removed the `[models.*]`
/// entry, alias was a typo, etc.) emits a `WARN` and falls back to config.
///
/// This is the runtime helper called both at startup (initial load) and on
/// every settings POST/DELETE (re-resolve after a write).
pub async fn load_tier_settings(
    pool: &SqlitePool,
    config: &crate::config::Config,
) -> Result<crate::config::ResolvedTiers, sqlx::Error> {
    let cheap = resolve_or_fallback(pool, TIER_KEY_CHEAP, &config.tiers.cheap, config).await?;
    let normal = resolve_or_fallback(pool, TIER_KEY_NORMAL, &config.tiers.normal, config).await?;
    let powerful =
        resolve_or_fallback(pool, TIER_KEY_POWERFUL, &config.tiers.powerful, config).await?;
    let default_tier = match get_setting(pool, TIER_KEY_DEFAULT).await? {
        Some(v) if matches!(v.as_str(), "cheap" | "normal" | "powerful") => v,
        Some(other) => {
            tracing::warn!(
                "Stored default_tier '{}' is not one of cheap/normal/powerful; falling back to saturn.toml default '{}'",
                other,
                config.dispatcher.default_model
            );
            config.dispatcher.default_model.clone()
        }
        None => config.dispatcher.default_model.clone(),
    };

    let reasoning_effort = match get_setting(pool, REASONING_EFFORT_KEY).await? {
        Some(v) if crate::config::is_valid_reasoning_effort(&v) => v,
        Some(other) => {
            tracing::warn!(
                "Stored default_reasoning_effort '{}' is not one of off/low/medium/high; falling back to saturn.toml default '{}'",
                other,
                config.tiers.default_reasoning_effort
            );
            config.tiers.default_reasoning_effort.clone()
        }
        None => config.tiers.default_reasoning_effort.clone(),
    };

    crate::config::build_resolved_tiers(
        config,
        &cheap,
        &normal,
        &powerful,
        &default_tier,
        &reasoning_effort,
    )
    .map_err(|msg| {
        // build_resolved_tiers only fails on invalid default_tier — and we
        // just validated it above. Treat as a logic error.
        sqlx::Error::Protocol(format!("tier resolution: {}", msg))
    })
}

/// Per-key validate-and-fallback used by `load_tier_settings`. Reads the
/// stored alias for `key`; if absent OR doesn't resolve via the merged
/// models map, returns `config_default`. Logs at WARN on unresolvable
/// stored values so operators can spot stale overrides.
async fn resolve_or_fallback(
    pool: &SqlitePool,
    key: &str,
    config_default: &str,
    config: &crate::config::Config,
) -> Result<String, sqlx::Error> {
    let stored = get_setting(pool, key).await?;
    let alias = match stored {
        Some(value) if config.is_valid_model_value(&value) => value,
        Some(stale) => {
            tracing::warn!(
                "Stored {} = '{}' does not resolve against current models map; falling back to saturn.toml default '{}'",
                key,
                stale,
                config_default
            );
            config_default.to_string()
        }
        None => config_default.to_string(),
    };
    Ok(alias)
}

// =============================================================================
// Workstream Dissolution Operations
// =============================================================================

/// Find workstreams where ALL member agents are idle (no executing agents).
pub async fn find_idle_workstreams(pool: &SqlitePool) -> Result<Vec<String>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT a.workstream FROM agents a
         WHERE a.workstream IS NOT NULL AND a.status != 'terminated'
         GROUP BY a.workstream
         HAVING COUNT(CASE WHEN a.status != 'idle' THEN 1 END) = 0",
    )
    .fetch_all(pool)
    .await
}

/// Clear workstream for all agents in a given workstream.
pub async fn dissolve_workstream(
    pool: &SqlitePool,
    workstream: &str,
) -> Result<Vec<(String, String)>, sqlx::Error> {
    // Return agent ids+titles before clearing (for event emission)
    let agents: Vec<(String, String)> = sqlx::query_as(
        "SELECT id, title FROM agents WHERE workstream = ? AND status != 'terminated'",
    )
    .bind(workstream)
    .fetch_all(pool)
    .await?;

    sqlx::query(
        "UPDATE agents SET workstream = NULL WHERE workstream = ? AND status != 'terminated'",
    )
    .bind(workstream)
    .execute(pool)
    .await?;

    Ok(agents)
}

// =============================================================================
// File Reads Operations (for optimistic concurrency)
// =============================================================================

/// Record or update a file read for an agent.
/// Uses INSERT OR REPLACE to update the hash if the agent reads the same file again.
pub async fn upsert_file_read(
    pool: &SqlitePool,
    agent_id: &str,
    file_path: &str,
    file_hash: &str,
) -> Result<FileRead, sqlx::Error> {
    let ts = now();

    sqlx::query(
        "INSERT OR REPLACE INTO file_reads (agent_id, file_path, file_hash, read_at)
         VALUES (?, ?, ?, ?)",
    )
    .bind(agent_id)
    .bind(file_path)
    .bind(file_hash)
    .bind(ts)
    .execute(pool)
    .await?;

    Ok(FileRead {
        agent_id: agent_id.to_string(),
        file_path: file_path.to_string(),
        file_hash: file_hash.to_string(),
        read_at: ts,
    })
}

/// Get the last read of a file by an agent.
/// Returns None if the agent has never read this file.
pub async fn get_file_read(
    pool: &SqlitePool,
    agent_id: &str,
    file_path: &str,
) -> Result<Option<FileRead>, sqlx::Error> {
    sqlx::query_as::<_, FileReadRow>(
        "SELECT agent_id, file_path, file_hash, read_at
         FROM file_reads
         WHERE agent_id = ? AND file_path = ?",
    )
    .bind(agent_id)
    .bind(file_path)
    .fetch_optional(pool)
    .await
    .map(|opt| {
        opt.map(|row| FileRead {
            agent_id: row.agent_id,
            file_path: row.file_path,
            file_hash: row.file_hash,
            read_at: row.read_at,
        })
    })
}

/// Delete all file reads for an agent (used when agent is terminated).
pub async fn delete_file_reads_for_agent(
    pool: &SqlitePool,
    agent_id: &str,
) -> Result<u64, sqlx::Error> {
    let result = sqlx::query("DELETE FROM file_reads WHERE agent_id = ?")
        .bind(agent_id)
        .execute(pool)
        .await?;
    Ok(result.rows_affected())
}

// =============================================================================
// Integration Operations
// =============================================================================

const INTEGRATION_COLUMNS: &str = "id, kind, node_type, title, config, discoverable, scope, created_by_kind, created_by_id, credential_id, next_fire_at, last_fire_at, created_at, updated_at";
const INTEGRATION_COLUMNS_I: &str = "i.id, i.kind, i.node_type, i.title, i.config, i.discoverable, i.scope, i.created_by_kind, i.created_by_id, i.credential_id, i.next_fire_at, i.last_fire_at, i.created_at, i.updated_at";

fn row_to_integration(r: IntegrationRow) -> Integration {
    let config = match serde_json::from_str(&r.config) {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!(
                integration_id = %r.id,
                error = %e,
                "Integration config JSON failed to parse; falling back to empty object"
            );
            serde_json::Value::default()
        }
    };
    Integration {
        id: r.id,
        kind: r.kind,
        node_type: r.node_type,
        title: r.title,
        config,
        discoverable: r.discoverable != 0,
        scope: r.scope,
        created_by_kind: r.created_by_kind,
        created_by_id: r.created_by_id,
        credential_id: r.credential_id,
        next_fire_at: r.next_fire_at,
        last_fire_at: r.last_fire_at,
        created_at: r.created_at,
        updated_at: r.updated_at,
    }
}

pub async fn create_integration(
    pool: &SqlitePool,
    kind: &str,
    node_type: &str,
    title: &str,
    config: &str,
    discoverable: bool,
    scope: &str,
    created_by_kind: &str,
    created_by_id: &str,
) -> Result<Integration, sqlx::Error> {
    let id = new_id();
    let ts = now();

    sqlx::query(
        "INSERT INTO integrations (id, kind, node_type, title, config, discoverable, scope, created_by_kind, created_by_id, credential_id, next_fire_at, last_fire_at, created_at, updated_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, NULL, NULL, NULL, ?, ?)",
    )
    .bind(&id)
    .bind(kind)
    .bind(node_type)
    .bind(title)
    .bind(config)
    .bind(discoverable as i64)
    .bind(scope)
    .bind(created_by_kind)
    .bind(created_by_id)
    .bind(ts)
    .bind(ts)
    .execute(pool)
    .await?;

    let parsed_config = match serde_json::from_str(config) {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!(
                integration_id = %id,
                error = %e,
                "Integration created with unparseable config JSON; returning empty object"
            );
            serde_json::Value::default()
        }
    };

    Ok(Integration {
        id,
        kind: kind.to_string(),
        node_type: node_type.to_string(),
        title: title.to_string(),
        config: parsed_config,
        discoverable,
        scope: scope.to_string(),
        created_by_kind: created_by_kind.to_string(),
        created_by_id: created_by_id.to_string(),
        credential_id: None,
        next_fire_at: None,
        last_fire_at: None,
        created_at: ts,
        updated_at: ts,
    })
}

pub async fn get_integration(
    pool: &SqlitePool,
    id: &str,
) -> Result<Option<Integration>, sqlx::Error> {
    let sql = format!("SELECT {INTEGRATION_COLUMNS} FROM integrations WHERE id = ?");
    sqlx::query_as::<_, IntegrationRow>(&sql)
        .bind(id)
        .fetch_optional(pool)
        .await
        .map(|opt| opt.map(row_to_integration))
}

pub async fn list_integrations(pool: &SqlitePool) -> Result<Vec<Integration>, sqlx::Error> {
    let sql = format!("SELECT {INTEGRATION_COLUMNS} FROM integrations ORDER BY created_at");
    sqlx::query_as::<_, IntegrationRow>(&sql)
        .fetch_all(pool)
        .await
        .map(|rows| rows.into_iter().map(row_to_integration).collect())
}

pub async fn update_integration(
    pool: &SqlitePool,
    id: &str,
    title: Option<&str>,
    config: Option<&str>,
    discoverable: Option<bool>,
) -> Result<Option<Integration>, sqlx::Error> {
    let ts = now();
    let mut sets = vec!["updated_at = ?"];
    if title.is_some() {
        sets.push("title = ?");
    }
    if config.is_some() {
        sets.push("config = ?");
    }
    if discoverable.is_some() {
        sets.push("discoverable = ?");
    }

    let sql = format!("UPDATE integrations SET {} WHERE id = ?", sets.join(", "));
    let mut query = sqlx::query(&sql).bind(ts);
    if let Some(t) = title {
        query = query.bind(t);
    }
    if let Some(c) = config {
        query = query.bind(c);
    }
    if let Some(d) = discoverable {
        query = query.bind(d as i64);
    }
    query = query.bind(id);

    let result = query.execute(pool).await?;
    if result.rows_affected() == 0 {
        return Ok(None);
    }
    get_integration(pool, id).await
}

/// Search discoverable integrations, scoped so callers only see:
/// - integrations explicitly marked `scope = 'shared'`, OR
/// - integrations the calling agent created themselves
///   (`created_by_kind = 'agent' AND created_by_id = caller_agent_id`).
///
/// Other agents' `self_only` / `pending_review` integrations are hidden.
pub async fn search_integrations(
    pool: &SqlitePool,
    caller_agent_id: &str,
    query: Option<&str>,
    node_type: Option<&str>,
    limit: i64,
) -> Result<Vec<Integration>, sqlx::Error> {
    let mut sql = format!(
        "SELECT {INTEGRATION_COLUMNS} FROM integrations \
         WHERE discoverable = 1 \
           AND (scope = 'shared' OR (created_by_kind = 'agent' AND created_by_id = ?))"
    );
    if query.is_some() {
        sql.push_str(" AND title LIKE '%' || ? || '%'");
    }
    if node_type.is_some() {
        sql.push_str(" AND node_type = ?");
    }
    sql.push_str(" ORDER BY created_at LIMIT ?");

    let mut q = sqlx::query_as::<_, IntegrationRow>(&sql).bind(caller_agent_id);
    if let Some(qry) = query {
        q = q.bind(qry);
    }
    if let Some(nt) = node_type {
        q = q.bind(nt);
    }
    q = q.bind(limit);

    q.fetch_all(pool)
        .await
        .map(|rows| rows.into_iter().map(row_to_integration).collect())
}

/// Persist a credential FK on an integration row and flip the embedded
/// `config.credential_status` from "missing" → "set". Single transaction so
/// readers don't observe an integration with credential_id set but config
/// still saying missing (or vice versa).
///
/// Used by `handle_callback_response` after the user supplies a credential
/// value via `ask_user`.
pub async fn set_integration_credential(
    pool: &SqlitePool,
    integration_id: &str,
    credential_id: &str,
) -> Result<(), sqlx::Error> {
    let mut tx = pool.begin().await?;

    // Read current config JSON so we can patch it.
    let row: Option<(String,)> = sqlx::query_as("SELECT config FROM integrations WHERE id = ?")
        .bind(integration_id)
        .fetch_optional(&mut *tx)
        .await?;
    let Some((config_str,)) = row else {
        return Err(sqlx::Error::RowNotFound);
    };

    // Best-effort patch: if the config doesn't deserialize, log and persist
    // the credential_id anyway — the FK is the source of truth; config status
    // is informational and can be re-derived.
    let patched_config = match serde_json::from_str::<serde_json::Value>(&config_str) {
        Ok(mut v) => {
            if let Some(obj) = v.as_object_mut() {
                obj.insert(
                    "credential_status".to_string(),
                    serde_json::Value::String("set".to_string()),
                );
            }
            serde_json::to_string(&v).unwrap_or(config_str)
        }
        Err(e) => {
            tracing::warn!(
                integration_id,
                error = %e,
                "Integration config unparseable while setting credential — leaving config as-is"
            );
            config_str
        }
    };

    let ts = now();
    sqlx::query(
        "UPDATE integrations SET credential_id = ?, config = ?, updated_at = ? WHERE id = ?",
    )
    .bind(credential_id)
    .bind(&patched_config)
    .bind(ts)
    .bind(integration_id)
    .execute(&mut *tx)
    .await?;

    tx.commit().await?;
    Ok(())
}

/// Set `next_fire_at` for a trigger-kind integration (schedule/watcher).
/// The value is computed by the caller (scheduler::compute_next_fire_at
/// for schedules, `now()` for watchers seeding their first poll) so the
/// DB layer stays cron-agnostic.
pub async fn set_integration_next_fire_at(
    pool: &SqlitePool,
    integration_id: &str,
    next_fire_at: i64,
) -> Result<(), sqlx::Error> {
    let ts = now();
    sqlx::query("UPDATE integrations SET next_fire_at = ?, updated_at = ? WHERE id = ?")
        .bind(next_fire_at)
        .bind(ts)
        .bind(integration_id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Schedule-only: after a fire, advance both timestamps atomically.
/// Called from `scheduler::tick` once the trigger message has been enqueued.
pub async fn advance_schedule_fire(
    pool: &SqlitePool,
    integration_id: &str,
    last_fire_at: i64,
    next_fire_at: i64,
) -> Result<(), sqlx::Error> {
    let ts = now();
    sqlx::query(
        "UPDATE integrations SET last_fire_at = ?, next_fire_at = ?, updated_at = ? WHERE id = ?",
    )
    .bind(last_fire_at)
    .bind(next_fire_at)
    .bind(ts)
    .bind(integration_id)
    .execute(pool)
    .await?;
    Ok(())
}

/// List every integration of `kind` the caller cares about — ones the
/// caller created (`created_by_kind='agent' AND created_by_id=?`) OR ones
/// the caller is currently attached to via `agent_integrations`.
///
/// Used by `list_schedules` (kind="schedule") and `list_watchers`
/// (kind="watcher"). The OR-with-IN (rather than UNION DISTINCT) keeps a
/// row from showing twice when the caller is both creator and target.
pub async fn list_integrations_of_kind_visible_to_agent(
    pool: &SqlitePool,
    kind: &str,
    agent_id: &str,
) -> Result<Vec<Integration>, sqlx::Error> {
    let sql = format!(
        "SELECT {INTEGRATION_COLUMNS} FROM integrations \
         WHERE kind = ? \
           AND ( \
             (created_by_kind = 'agent' AND created_by_id = ?) \
             OR id IN (SELECT integration_id FROM agent_integrations WHERE agent_id = ?) \
           ) \
         ORDER BY created_at"
    );
    sqlx::query_as::<_, IntegrationRow>(&sql)
        .bind(kind)
        .bind(agent_id)
        .bind(agent_id)
        .fetch_all(pool)
        .await
        .map(|rows| rows.into_iter().map(row_to_integration).collect())
}

/// Detach the caller from an integration in a single transaction. If no
/// other agents remain attached after the detach, the integration row is
/// also deleted (mirrors the detach REST endpoint's DELETE semantics).
///
/// Returns the outcome so callers can shape their response and pick the
/// right SSE event (`IntegrationDetached` vs `IntegrationDeleted`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DetachOutcome {
    /// The agent was detached; the integration row stays because other
    /// agents are still attached.
    Detached,
    /// The agent was detached and the integration row was removed because
    /// it had no remaining attachments.
    DetachedAndDeleted,
    /// The agent was not attached in the first place. No row mutated.
    NotAttached,
}

pub async fn detach_or_delete_integration(
    pool: &SqlitePool,
    agent_id: &str,
    integration_id: &str,
) -> Result<DetachOutcome, sqlx::Error> {
    let mut tx = pool.begin().await?;

    let detach_result =
        sqlx::query("DELETE FROM agent_integrations WHERE agent_id = ? AND integration_id = ?")
            .bind(agent_id)
            .bind(integration_id)
            .execute(&mut *tx)
            .await?;
    if detach_result.rows_affected() == 0 {
        tx.commit().await?;
        return Ok(DetachOutcome::NotAttached);
    }

    let remaining: (i64,) =
        sqlx::query_as("SELECT COUNT(*) FROM agent_integrations WHERE integration_id = ?")
            .bind(integration_id)
            .fetch_one(&mut *tx)
            .await?;
    if remaining.0 > 0 {
        tx.commit().await?;
        return Ok(DetachOutcome::Detached);
    }

    sqlx::query("DELETE FROM integrations WHERE id = ?")
        .bind(integration_id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(DetachOutcome::DetachedAndDeleted)
}

/// Webhook-only: write the URL-as-capability token onto an integration row.
/// Called immediately after `create_integration` from `create_inbound_webhook`.
/// Plaintext at rest — same precedent as `github_connection.access_token`,
/// protected by filesystem permissions on `data/`. Never returned in API
/// responses (the token is shown to the agent once, on creation).
pub async fn set_webhook_token(
    pool: &SqlitePool,
    integration_id: &str,
    token: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE integrations SET webhook_token = ?, updated_at = ? WHERE id = ?")
        .bind(token)
        .bind(now())
        .bind(integration_id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Webhook receiver lookup. Resolves a URL token to its integration row.
/// Restricted to `kind = 'webhook'` so a stray token-shaped string can't
/// resolve a different kind (defense in depth — partial unique index already
/// constrains `webhook_token` writes to webhook rows in practice).
pub async fn find_webhook_integration_by_token(
    pool: &SqlitePool,
    token: &str,
) -> Result<Option<Integration>, sqlx::Error> {
    let sql = format!(
        "SELECT {INTEGRATION_COLUMNS} FROM integrations \
         WHERE webhook_token = ? AND kind = 'webhook'"
    );
    sqlx::query_as::<_, IntegrationRow>(&sql)
        .bind(token)
        .fetch_optional(pool)
        .await
        .map(|opt| opt.map(row_to_integration))
}

/// MCP-only: write a status transition into `config.status`, optionally
/// stamping `config.last_error` when transitioning to an error state.
/// Uses SQLite's `json_set` so we don't round-trip the whole JSON shape.
/// Pass `last_error: Some(None)` to clear an existing error on a clean
/// transition (e.g. error → connected on retry success).
pub async fn set_mcp_status(
    pool: &SqlitePool,
    integration_id: &str,
    status: &str,
    last_error: Option<Option<&str>>,
) -> Result<(), sqlx::Error> {
    let ts = now();
    match last_error {
        // Update both status and last_error (set or clear).
        Some(err_opt) => {
            sqlx::query(
                "UPDATE integrations \
                 SET config = json_set(config, '$.status', ?, '$.last_error', ?), updated_at = ? \
                 WHERE id = ?",
            )
            .bind(status)
            // sqlx binds Option::None as JSON null when chained through json_set.
            .bind(err_opt)
            .bind(ts)
            .bind(integration_id)
            .execute(pool)
            .await?;
        }
        // Status only — leave last_error untouched.
        None => {
            sqlx::query(
                "UPDATE integrations \
                 SET config = json_set(config, '$.status', ?), updated_at = ? \
                 WHERE id = ?",
            )
            .bind(status)
            .bind(ts)
            .bind(integration_id)
            .execute(pool)
            .await?;
        }
    }
    Ok(())
}

/// Webhook-only: stamp `config.last_received_at` on a webhook integration row.
/// Uses SQLite's `json_set` so we don't have to round-trip the whole JSON to
/// Rust just to update one field.
pub async fn update_webhook_last_received(
    pool: &SqlitePool,
    integration_id: &str,
    received_at: i64,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE integrations \
         SET config = json_set(config, '$.last_received_at', ?), updated_at = ? \
         WHERE id = ?",
    )
    .bind(received_at)
    .bind(now())
    .bind(integration_id)
    .execute(pool)
    .await?;
    Ok(())
}

/// Schedule-only: list schedule integrations whose `next_fire_at` has elapsed.
/// Caller filters out `enabled=false` rows in code (kept in JSON config) and
/// resolves the target agent via `agent_integrations`.
///
/// Filters on `kind = 'schedule'` AND `next_fire_at <= now`. The partial index
/// on `next_fire_at IS NOT NULL` keeps this O(due) rather than O(all
/// integrations).
pub async fn list_due_schedules(
    pool: &SqlitePool,
    now_secs: i64,
) -> Result<Vec<Integration>, sqlx::Error> {
    let sql = format!(
        "SELECT {INTEGRATION_COLUMNS} FROM integrations \
         WHERE kind = 'schedule' AND next_fire_at IS NOT NULL AND next_fire_at <= ? \
         ORDER BY next_fire_at"
    );
    sqlx::query_as::<_, IntegrationRow>(&sql)
        .bind(now_secs)
        .fetch_all(pool)
        .await
        .map(|rows| rows.into_iter().map(row_to_integration).collect())
}

/// Watcher-only: list watcher integrations whose `next_fire_at` has elapsed.
/// Filters out disabled watchers at the SQL level via `json_extract` so the
/// runtime tick fn never sees them.
///
/// Reuses the `next_fire_at` column + partial index that schedules use —
/// the column is generic ("when this trigger should next fire"), so
/// watchers piggyback on the same index without growing the schema.
pub async fn list_due_watchers(
    pool: &SqlitePool,
    now_secs: i64,
) -> Result<Vec<Integration>, sqlx::Error> {
    let sql = format!(
        "SELECT {INTEGRATION_COLUMNS} FROM integrations \
         WHERE kind = 'watcher' \
           AND next_fire_at IS NOT NULL \
           AND next_fire_at <= ? \
           AND COALESCE(json_extract(config, '$.enabled'), 1) = 1 \
         ORDER BY next_fire_at"
    );
    sqlx::query_as::<_, IntegrationRow>(&sql)
        .bind(now_secs)
        .fetch_all(pool)
        .await
        .map(|rows| rows.into_iter().map(row_to_integration).collect())
}

/// Watcher-only: write the post-poll state in one atomic UPDATE.
///
/// Touches three top-level columns (`next_fire_at`, `last_fire_at`,
/// `updated_at`) and three JSON config fields (`last_polled_at`,
/// `consecutive_errors`, `last_errors`). `last_fire_at` is only advanced
/// when the poll fired (caller passes `Some(now)`); on no-fire it's
/// omitted from the SET so a never-fired watcher's column stays NULL.
///
/// `last_errors` is the ring buffer of recent stderr entries; passed in
/// fully overwritten (caller manages the bounded-size append).
///
/// `set_enabled: Option<bool>`. When `Some(false)`, the watcher's
/// `enabled` JSON field also flips to false in the same atomic UPDATE —
/// used by the auto-disable-at-20-errors path so the runtime can't pick
/// up the watcher between the UPDATE and a separate disable call.
/// `Some(true)` is allowed but currently unused. `None` leaves `enabled`
/// unchanged.
/// Per-poll diagnostic data persisted alongside the existing watcher state.
/// Captured for every poll outcome (fire / no-fire / error / timeout / skip)
/// so agents calling `list_watchers` can self-diagnose silent-stall cases
/// without needing access to the container logs.
#[derive(Debug, Clone, Default)]
pub struct WatcherPollDiag<'a> {
    /// One of: "fired", "no_fire", "error", "timeout", "skipped_no_target",
    /// "config_error", "credential_error".
    pub outcome: &'a str,
    /// Truncated stdout from the poll command (typically last ~2KB). None
    /// for outcomes where no command was run (skip / config error).
    pub output: Option<&'a str>,
    /// Wall-clock duration of the poll command, milliseconds. None for
    /// outcomes where no command was run.
    pub duration_ms: Option<i64>,
}

pub async fn update_watcher_after_poll(
    pool: &SqlitePool,
    integration_id: &str,
    next_fire_at: i64,
    last_fire_at: Option<i64>,
    last_polled_at: i64,
    consecutive_errors: u32,
    last_errors: &serde_json::Value,
    set_enabled: Option<bool>,
    diag: &WatcherPollDiag<'_>,
) -> Result<(), sqlx::Error> {
    let ts = now();
    let last_errors_str = last_errors.to_string();
    // Bake the bool as a SQL literal rather than a binding because
    // sqlx encodes Rust `bool` as integer 0/1, which `json_set` then
    // stores as a JSON integer (`0`/`1`) — and serde deserializes
    // `enabled: bool` as a strict JSON boolean, panicking on the
    // integer. The bool is a closed-set value (no injection risk) so
    // direct interpolation is safe; `json('true')` / `json('false')`
    // forces SQLite to treat the value as a JSON boolean.
    let enabled_clause = match set_enabled {
        Some(true) => ", '$.enabled', json('true')",
        Some(false) => ", '$.enabled', json('false')",
        None => "",
    };

    let sql = if last_fire_at.is_some() {
        format!(
            "UPDATE integrations SET \
                next_fire_at = ?, \
                last_fire_at = ?, \
                config = json_set(config, \
                    '$.last_polled_at', ?, \
                    '$.consecutive_errors', ?, \
                    '$.last_errors', json(?), \
                    '$.last_poll_outcome', ?, \
                    '$.last_poll_output', ?, \
                    '$.last_poll_duration_ms', ?{enabled}), \
                updated_at = ? \
             WHERE id = ?",
            enabled = enabled_clause
        )
    } else {
        format!(
            "UPDATE integrations SET \
                next_fire_at = ?, \
                config = json_set(config, \
                    '$.last_polled_at', ?, \
                    '$.consecutive_errors', ?, \
                    '$.last_errors', json(?), \
                    '$.last_poll_outcome', ?, \
                    '$.last_poll_output', ?, \
                    '$.last_poll_duration_ms', ?{enabled}), \
                updated_at = ? \
             WHERE id = ?",
            enabled = enabled_clause
        )
    };

    let mut q = sqlx::query(&sql).bind(next_fire_at);
    if let Some(lfa) = last_fire_at {
        q = q.bind(lfa);
    }
    q = q
        .bind(last_polled_at)
        .bind(consecutive_errors)
        .bind(&last_errors_str)
        .bind(diag.outcome)
        .bind(diag.output)
        .bind(diag.duration_ms)
        .bind(ts)
        .bind(integration_id);
    q.execute(pool).await?;
    Ok(())
}

/// Persist the http_poll cursor for a watcher. Uses `json_set` so only the
/// `$.http_poll.cursor` key is touched — the surrounding config (request,
/// post_process, diagnostics) is left intact. No-op-safe on a config without
/// an `$.http_poll` object (json_set silently won't create the nested path),
/// but in practice this is only called for watchers that have one.
pub async fn set_watcher_poll_cursor(
    pool: &SqlitePool,
    integration_id: &str,
    cursor: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE integrations \
         SET config = json_set(config, '$.http_poll.cursor', ?), updated_at = ? \
         WHERE id = ?",
    )
    .bind(cursor)
    .bind(now())
    .bind(integration_id)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn delete_integration(pool: &SqlitePool, id: &str) -> Result<bool, sqlx::Error> {
    // Cascade-delete connections and the integration row atomically: a crash
    // between the two statements would otherwise orphan agent_integrations rows.
    let mut tx = pool.begin().await?;

    sqlx::query("DELETE FROM agent_integrations WHERE integration_id = ?")
        .bind(id)
        .execute(&mut *tx)
        .await?;

    let result = sqlx::query("DELETE FROM integrations WHERE id = ?")
        .bind(id)
        .execute(&mut *tx)
        .await?;

    tx.commit().await?;
    Ok(result.rows_affected() > 0)
}

/// Delete several integration rows (and their `agent_integrations` links) in a
/// single transaction. Backs the atomic catalog uninstall so a multi-half
/// integration is torn down all at once — there's no window where one half is
/// gone and the other lingers (which strands the shared credential and trips
/// the install pre-flight on the survivor). Returns the rows deleted.
pub async fn delete_integrations_atomic(
    pool: &SqlitePool,
    ids: &[String],
) -> Result<u64, sqlx::Error> {
    let mut tx = pool.begin().await?;
    let mut deleted = 0u64;
    for id in ids {
        sqlx::query("DELETE FROM agent_integrations WHERE integration_id = ?")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        let result = sqlx::query("DELETE FROM integrations WHERE id = ?")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        deleted += result.rows_affected();
    }
    tx.commit().await?;
    Ok(deleted)
}

// =============================================================================
// Agent-Integration Connection Operations
// =============================================================================

pub async fn create_agent_integration(
    pool: &SqlitePool,
    agent_id: &str,
    integration_id: &str,
) -> Result<AgentIntegration, sqlx::Error> {
    let id = new_id();
    let ts = now();

    sqlx::query(
        "INSERT INTO agent_integrations (id, agent_id, integration_id, created_at)
         VALUES (?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(agent_id)
    .bind(integration_id)
    .bind(ts)
    .execute(pool)
    .await?;

    Ok(AgentIntegration {
        id,
        agent_id: agent_id.to_string(),
        integration_id: integration_id.to_string(),
        created_at: ts,
    })
}

pub async fn delete_agent_integration_by_pair(
    pool: &SqlitePool,
    agent_id: &str,
    integration_id: &str,
) -> Result<bool, sqlx::Error> {
    let result =
        sqlx::query("DELETE FROM agent_integrations WHERE agent_id = ? AND integration_id = ?")
            .bind(agent_id)
            .bind(integration_id)
            .execute(pool)
            .await?;
    Ok(result.rows_affected() > 0)
}

pub async fn get_integrations_for_agent(
    pool: &SqlitePool,
    agent_id: &str,
) -> Result<Vec<Integration>, sqlx::Error> {
    sqlx::query_as::<_, IntegrationRow>(&format!(
        "SELECT {INTEGRATION_COLUMNS_I} \
         FROM integrations i \
         JOIN agent_integrations ai ON ai.integration_id = i.id \
         WHERE ai.agent_id = ?"
    ))
    .bind(agent_id)
    .fetch_all(pool)
    .await
    .map(|rows| rows.into_iter().map(row_to_integration).collect())
}

/// Single-query variant of `get_integrations_for_agent` that also resolves the
/// creator's user `display_name` for any integration with `created_by_kind = 'user'`.
///
/// Each tuple is `(integration, creator_display_name)` where the second element
/// is `Some(display_name)` when the creator is a known user, and `None` otherwise
/// (agent-created integrations, or user rows that have since been deleted).
///
/// Replaces the N+1 pattern of "fetch integrations, then call get_user per row".
#[derive(sqlx::FromRow)]
struct IntegrationWithCreatorRow {
    id: String,
    kind: String,
    node_type: String,
    title: String,
    config: String,
    discoverable: i64,
    scope: String,
    created_by_kind: String,
    created_by_id: String,
    credential_id: Option<String>,
    next_fire_at: Option<i64>,
    last_fire_at: Option<i64>,
    created_at: i64,
    updated_at: i64,
    creator_display_name: Option<String>,
}

pub async fn get_integrations_with_creators_for_agent(
    pool: &SqlitePool,
    agent_id: &str,
) -> Result<Vec<(Integration, Option<String>)>, sqlx::Error> {
    let rows = sqlx::query_as::<_, IntegrationWithCreatorRow>(&format!(
        "SELECT {INTEGRATION_COLUMNS_I}, u.display_name AS creator_display_name \
         FROM integrations i \
         JOIN agent_integrations ai ON ai.integration_id = i.id \
         LEFT JOIN users u ON i.created_by_kind = 'user' AND u.id = i.created_by_id \
         WHERE ai.agent_id = ?"
    ))
    .bind(agent_id)
    .fetch_all(pool)
    .await?;

    Ok(rows
        .into_iter()
        .map(|r| {
            let integration_row = IntegrationRow {
                id: r.id,
                kind: r.kind,
                node_type: r.node_type,
                title: r.title,
                config: r.config,
                discoverable: r.discoverable,
                scope: r.scope,
                created_by_kind: r.created_by_kind,
                created_by_id: r.created_by_id,
                credential_id: r.credential_id,
                next_fire_at: r.next_fire_at,
                last_fire_at: r.last_fire_at,
                created_at: r.created_at,
                updated_at: r.updated_at,
            };
            (row_to_integration(integration_row), r.creator_display_name)
        })
        .collect())
}

pub async fn get_agents_for_integration(
    pool: &SqlitePool,
    integration_id: &str,
) -> Result<Vec<Agent>, sqlx::Error> {
    sqlx::query_as::<_, AgentRow>(&format!(
        "SELECT {AGENT_COLUMNS_A}
         FROM agents a
         JOIN agent_integrations ai ON ai.agent_id = a.id
         WHERE ai.integration_id = ?"
    ))
    .bind(integration_id)
    .fetch_all(pool)
    .await
    .map(|rows| rows.into_iter().map(row_to_agent).collect())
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

// =============================================================================
// GitHub connection (singleton)
// =============================================================================

/// Fetch the current GitHub connection, if any. At most one row ever exists.
pub async fn get_github_connection(
    pool: &SqlitePool,
) -> Result<Option<GithubConnection>, sqlx::Error> {
    let row = sqlx::query_as::<
        _,
        (
            String,
            String,
            String,
            Option<String>,
            Option<String>,
            Option<String>,
            i64,
        ),
    >(
        "SELECT access_token, scopes, github_login, github_name, github_email, \
                connected_by_user_id, created_at \
         FROM github_connection WHERE id = 1",
    )
    .fetch_optional(pool)
    .await?;

    Ok(row.map(
        |(
            access_token,
            scopes,
            github_login,
            github_name,
            github_email,
            connected_by_user_id,
            created_at,
        )| {
            GithubConnection {
                access_token,
                scopes,
                github_login,
                github_name,
                github_email,
                connected_by_user_id,
                created_at,
            }
        },
    ))
}

/// Insert or replace the GitHub connection. Returns the saved row (with
/// `created_at` set to now).
pub async fn save_github_connection(
    pool: &SqlitePool,
    access_token: &str,
    scopes: &str,
    github_login: &str,
    github_name: Option<&str>,
    github_email: Option<&str>,
    connected_by_user_id: Option<&str>,
) -> Result<GithubConnection, sqlx::Error> {
    let created_at = now();
    sqlx::query(
        "INSERT OR REPLACE INTO github_connection \
         (id, access_token, scopes, github_login, github_name, github_email, connected_by_user_id, created_at) \
         VALUES (1, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(access_token)
    .bind(scopes)
    .bind(github_login)
    .bind(github_name)
    .bind(github_email)
    .bind(connected_by_user_id)
    .bind(created_at)
    .execute(pool)
    .await?;

    Ok(GithubConnection {
        access_token: access_token.to_string(),
        scopes: scopes.to_string(),
        github_login: github_login.to_string(),
        github_name: github_name.map(String::from),
        github_email: github_email.map(String::from),
        connected_by_user_id: connected_by_user_id.map(String::from),
        created_at,
    })
}

/// Clear the GitHub connection. Idempotent.
pub async fn clear_github_connection(pool: &SqlitePool) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM github_connection WHERE id = 1")
        .execute(pool)
        .await?;
    Ok(())
}

// =============================================================================
// Credentials
// =============================================================================

fn row_to_credential(r: CredentialRow) -> Credential {
    Credential {
        id: r.id,
        owner_user_id: r.owner_user_id,
        name: r.name,
        encrypted_value: r.encrypted_value,
        created_at: r.created_at,
    }
}

/// Insert a new credential. Caller is responsible for encrypting `encrypted_value`
/// via `crate::credentials::encrypt` before calling.
///
/// Returns a constraint violation error if `(owner_user_id, name)` already exists.
pub async fn create_credential(
    pool: &SqlitePool,
    owner_user_id: &str,
    name: &str,
    encrypted_value: Vec<u8>,
) -> Result<Credential, sqlx::Error> {
    tracing::debug!(owner_user_id, name, "create_credential");
    let id = new_id();
    let created_at = now();
    sqlx::query(
        "INSERT INTO credentials (id, owner_user_id, name, encrypted_value, created_at)
         VALUES (?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(owner_user_id)
    .bind(name)
    .bind(&encrypted_value)
    .bind(created_at)
    .execute(pool)
    .await?;
    Ok(Credential {
        id,
        owner_user_id: owner_user_id.to_string(),
        name: name.to_string(),
        encrypted_value,
        created_at,
    })
}

pub async fn get_credential(
    pool: &SqlitePool,
    id: &str,
) -> Result<Option<Credential>, sqlx::Error> {
    tracing::debug!(id, "get_credential");
    let row: Option<CredentialRow> = sqlx::query_as(
        "SELECT id, owner_user_id, name, encrypted_value, created_at
         FROM credentials WHERE id = ?",
    )
    .bind(id)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(row_to_credential))
}

pub async fn get_credential_by_name(
    pool: &SqlitePool,
    owner_user_id: &str,
    name: &str,
) -> Result<Option<Credential>, sqlx::Error> {
    tracing::debug!(owner_user_id, name, "get_credential_by_name");
    let row: Option<CredentialRow> = sqlx::query_as(
        "SELECT id, owner_user_id, name, encrypted_value, created_at
         FROM credentials WHERE owner_user_id = ? AND name = ?",
    )
    .bind(owner_user_id)
    .bind(name)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(row_to_credential))
}

pub async fn list_credentials_for_owner(
    pool: &SqlitePool,
    owner_user_id: &str,
) -> Result<Vec<Credential>, sqlx::Error> {
    tracing::debug!(owner_user_id, "list_credentials_for_owner");
    let rows: Vec<CredentialRow> = sqlx::query_as(
        "SELECT id, owner_user_id, name, encrypted_value, created_at
         FROM credentials WHERE owner_user_id = ? ORDER BY created_at DESC",
    )
    .bind(owner_user_id)
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(row_to_credential).collect())
}

/// MCP-only: list all stored credential blobs for an MCP integration.
/// Names follow the `mcp:{integration_id}:{env_var_name}` convention written
/// by `handle_callback_response` for `purpose='mcp_credential'`. Returns
/// `Vec<(env_var_name, encrypted_blob)>` for the supervisor to decrypt and
/// inject as the child process's env at spawn time.
///
/// Multi-credential per integration is the reason MCP integrations leave
/// `integrations.credential_id` NULL — the FK column only models one credential
/// per row, but Slack-class servers need both `SLACK_BOT_TOKEN` and
/// `SLACK_TEAM_ID`. The deterministic-naming convention keeps the schema
/// unchanged while supporting N credentials.
pub async fn list_mcp_credentials_for_integration(
    pool: &SqlitePool,
    integration_id: &str,
) -> Result<Vec<(String, Vec<u8>)>, sqlx::Error> {
    let prefix = format!("mcp:{}:", integration_id);
    let pattern = format!("{}%", prefix);
    let rows: Vec<(String, Vec<u8>)> =
        sqlx::query_as("SELECT name, encrypted_value FROM credentials WHERE name LIKE ?")
            .bind(pattern)
            .fetch_all(pool)
            .await?;
    Ok(rows
        .into_iter()
        .map(|(name, blob)| {
            // Strip the `mcp:{integration_id}:` prefix to recover the env var name.
            let env_var = name.strip_prefix(&prefix).unwrap_or(&name).to_string();
            (env_var, blob)
        })
        .collect())
}

/// Fetch an encrypted credential blob by exact `name`, owner-agnostic
/// over user-owned rows. System-scoped rows (BYOK provider keys, owned by
/// `SYSTEM_USER_ID`) are explicitly excluded so an integration whose
/// `credential_lookup_name` happens to collide with a provider name
/// (`anthropic`, `openai`, …) can't accidentally pick up the system key.
/// BYOK keys are loaded only through `load_system_provider_keys`.
///
/// The watcher runtime calls this at poll time to decrypt referenced
/// credentials (it has no acting user; access is gated upstream by the
/// `create_watcher` validation that the source integration is attached
/// to the calling agent). Mirrors the pattern used by
/// `list_mcp_credentials_for_integration` (same owner-agnostic lookup).
pub async fn get_encrypted_credential_by_name(
    pool: &SqlitePool,
    name: &str,
) -> Result<Option<Vec<u8>>, sqlx::Error> {
    let row: Option<(Vec<u8>,)> = sqlx::query_as(
        "SELECT encrypted_value FROM credentials WHERE name = ? AND owner_user_id != ?",
    )
    .bind(name)
    .bind(SYSTEM_USER_ID)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|(blob,)| blob))
}

/// Fetch an encrypted credential blob by stable `id`, excluding
/// system-scoped rows (BYOK provider keys) for the same reason as
/// [`get_encrypted_credential_by_name`]. The watcher runtime and the
/// HTTP-integration request path call this to resolve a credential by its
/// FK / `source_credential_id` before falling back to name lookup.
pub async fn get_encrypted_credential_by_id(
    pool: &SqlitePool,
    id: &str,
) -> Result<Option<Vec<u8>>, sqlx::Error> {
    let row: Option<(Vec<u8>,)> = sqlx::query_as(
        "SELECT encrypted_value FROM credentials WHERE id = ? AND owner_user_id != ?",
    )
    .bind(id)
    .bind(SYSTEM_USER_ID)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|(blob,)| blob))
}

/// Resolve a credential's stable `id` from its `name`, owner-agnostic over
/// user-owned rows (system-scoped BYOK rows excluded, mirroring
/// [`get_encrypted_credential_by_name`]). Used to migrate name-based links
/// to id-based ones (the startup reconcile) and to translate a legacy
/// `source_credential_name` / `credential_lookup_name` into the id the
/// refcount + reap paths operate on.
pub async fn get_credential_id_by_name(
    pool: &SqlitePool,
    name: &str,
) -> Result<Option<String>, sqlx::Error> {
    let row: Option<(String,)> =
        sqlx::query_as("SELECT id FROM credentials WHERE name = ? AND owner_user_id != ?")
            .bind(name)
            .bind(SYSTEM_USER_ID)
            .fetch_optional(pool)
            .await?;
    Ok(row.map(|(id,)| id))
}

/// Watcher-only: count `purpose='watcher_credential'` callbacks for an
/// integration that are still `pending`. Mirrors the MCP variant — used
/// by `handle_callback_response` to decide when the last answer should
/// seed the watcher's `next_fire_at` so the runtime starts polling.
pub async fn count_pending_watcher_credential_callbacks(
    pool: &SqlitePool,
    integration_id: &str,
) -> Result<i64, sqlx::Error> {
    let row: (i64,) = sqlx::query_as(
        "SELECT COUNT(*) FROM callbacks \
         WHERE purpose = 'watcher_credential' AND purpose_ref = ? AND status = 'pending'",
    )
    .bind(integration_id)
    .fetch_one(pool)
    .await?;
    Ok(row.0)
}

/// MCP-only: count `purpose='mcp_credential'` callbacks for an integration
/// that are still `pending`. Used by `handle_callback_response` to decide
/// when the last answer should trigger `supervisor.register()`.
pub async fn count_pending_mcp_credential_callbacks(
    pool: &SqlitePool,
    integration_id: &str,
) -> Result<i64, sqlx::Error> {
    let row: (i64,) = sqlx::query_as(
        "SELECT COUNT(*) FROM callbacks \
         WHERE purpose = 'mcp_credential' AND purpose_ref = ? AND status = 'pending'",
    )
    .bind(integration_id)
    .fetch_one(pool)
    .await?;
    Ok(row.0)
}

/// Delete a credential by id. Returns true if a row was deleted.
pub async fn delete_credential(pool: &SqlitePool, id: &str) -> Result<bool, sqlx::Error> {
    tracing::debug!(id, "delete_credential");
    let result = sqlx::query("DELETE FROM credentials WHERE id = ?")
        .bind(id)
        .execute(pool)
        .await?;
    Ok(result.rows_affected() > 0)
}

// =============================================================================
// BYOK provider keys (system-scoped credentials)
// =============================================================================
//
// Rows are stored in the same `credentials` table owned by the sentinel
// `SYSTEM_USER_ID` user (seeded by `ensure_system_user`). The `name` column
// is the canonical lowercase `ProviderName::as_str()` (`anthropic`, `openai`,
// …). The `(owner_user_id, name)` UNIQUE pair gives exactly one row per
// provider for the system user — UPSERT replaces in place.

use crate::credentials::{decrypt, encrypt, CredentialKey};
use crate::provider_keys::{ProviderKeys, ProviderName};

/// Load every system-scoped provider-key row, decrypt, and assemble into a
/// fresh `ProviderKeys`. Rows with names that don't map to a known
/// `ProviderName` are skipped with a WARN (forward-compat: a stale row from
/// an old build won't crash startup). Rows whose decryption fails (wrong
/// key, corrupted blob) are skipped with a WARN — caller boots with the
/// surviving keys; operator re-POSTs the bad one through the UI.
pub async fn load_system_provider_keys(
    pool: &SqlitePool,
    credential_key: &CredentialKey,
) -> Result<ProviderKeys, sqlx::Error> {
    let rows: Vec<(String, Vec<u8>)> =
        sqlx::query_as("SELECT name, encrypted_value FROM credentials WHERE owner_user_id = ?")
            .bind(SYSTEM_USER_ID)
            .fetch_all(pool)
            .await?;

    let mut keys = ProviderKeys::empty();
    for (name, blob) in rows {
        let Some(provider) = ProviderName::parse(&name) else {
            warn!(
                name = %name,
                "load_system_provider_keys: skipping unknown provider name"
            );
            continue;
        };
        match decrypt(credential_key, &blob) {
            Ok(plaintext) => keys.set(provider, plaintext),
            Err(e) => warn!(
                name = %name,
                error = %e,
                "load_system_provider_keys: failed to decrypt — skipping"
            ),
        }
    }
    Ok(keys)
}

/// Insert-or-update a system-scoped provider key. Caller passes plaintext;
/// this fn encrypts before writing. The `(SYSTEM_USER_ID, provider.as_str())`
/// UNIQUE constraint guarantees one row per provider.
pub async fn upsert_system_provider_key(
    pool: &SqlitePool,
    credential_key: &CredentialKey,
    provider: ProviderName,
    plaintext: &str,
) -> Result<(), sqlx::Error> {
    let name = provider.as_str();
    let blob = encrypt(credential_key, plaintext);
    let id = new_id();
    let created_at = now();
    // `excluded.encrypted_value` is SQLite's reference to the would-be-
    // inserted row's value during UPSERT. `created_at` deliberately stays
    // the original on update (no `excluded.created_at` on the right) so
    // the UI can surface "set at <time>" without it bouncing on re-POST.
    sqlx::query(
        "INSERT INTO credentials (id, owner_user_id, name, encrypted_value, created_at)
         VALUES (?, ?, ?, ?, ?)
         ON CONFLICT(owner_user_id, name) DO UPDATE SET encrypted_value = excluded.encrypted_value",
    )
    .bind(&id)
    .bind(SYSTEM_USER_ID)
    .bind(name)
    .bind(&blob)
    .bind(created_at)
    .execute(pool)
    .await?;
    // `tracing::debug!` omits the plaintext value deliberately — the only
    // observable is the provider name.
    tracing::debug!(provider = %name, "upsert_system_provider_key");
    Ok(())
}

/// Delete a system-scoped provider key. Returns `true` if a row was
/// removed, `false` if no row existed.
pub async fn delete_system_provider_key(
    pool: &SqlitePool,
    provider: ProviderName,
) -> Result<bool, sqlx::Error> {
    let name = provider.as_str();
    let result = sqlx::query("DELETE FROM credentials WHERE owner_user_id = ? AND name = ?")
        .bind(SYSTEM_USER_ID)
        .bind(name)
        .execute(pool)
        .await?;
    tracing::debug!(provider = %name, "delete_system_provider_key");
    Ok(result.rows_affected() > 0)
}

// =============================================================================
// Custom providers / models (end-user-defined OpenAI-compatible providers)
// =============================================================================
//
// End users register hosted OpenAI-compatible providers (OpenCode Zen,
// OpenRouter, …) at runtime via /api/v1/custom-providers. The API key is
// encrypted on the `custom_providers` row (same ChaCha20-Poly1305 scheme as
// the `credentials` table); models are folded into the live override map by
// `load_custom_model_overrides` at startup and on every registry mutation.

/// Insert a custom provider. `api_key` is encrypted before write (NULL if
/// absent). Returns the new provider id.
pub async fn insert_custom_provider(
    pool: &SqlitePool,
    credential_key: &CredentialKey,
    display_name: &str,
    base_url: &str,
    wire_protocol: &str,
    api_key: Option<&str>,
) -> Result<String, sqlx::Error> {
    let id = new_id();
    let encrypted: Option<Vec<u8>> = api_key.map(|k| encrypt(credential_key, k));
    sqlx::query(
        "INSERT INTO custom_providers (id, display_name, base_url, wire_protocol, encrypted_key, created_at) \
         VALUES (?, ?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(display_name)
    .bind(base_url)
    .bind(wire_protocol)
    .bind(encrypted)
    .bind(now())
    .execute(pool)
    .await?;
    Ok(id)
}

/// Update a custom provider's non-secret fields. The key is re-encrypted only
/// when `api_key` is `Some` (so a metadata-only edit doesn't require resending
/// the secret). Returns true if a row was updated.
pub async fn update_custom_provider(
    pool: &SqlitePool,
    credential_key: &CredentialKey,
    id: &str,
    display_name: &str,
    base_url: &str,
    wire_protocol: &str,
    api_key: Option<&str>,
) -> Result<bool, sqlx::Error> {
    let result = if let Some(k) = api_key {
        let blob = encrypt(credential_key, k);
        sqlx::query(
            "UPDATE custom_providers SET display_name = ?, base_url = ?, wire_protocol = ?, encrypted_key = ? WHERE id = ?",
        )
        .bind(display_name)
        .bind(base_url)
        .bind(wire_protocol)
        .bind(blob)
        .bind(id)
        .execute(pool)
        .await?
    } else {
        sqlx::query(
            "UPDATE custom_providers SET display_name = ?, base_url = ?, wire_protocol = ? WHERE id = ?",
        )
        .bind(display_name)
        .bind(base_url)
        .bind(wire_protocol)
        .bind(id)
        .execute(pool)
        .await?
    };
    Ok(result.rows_affected() > 0)
}

/// Delete a custom provider. Its models cascade (FK `ON DELETE CASCADE`).
pub async fn delete_custom_provider(pool: &SqlitePool, id: &str) -> Result<bool, sqlx::Error> {
    let result = sqlx::query("DELETE FROM custom_providers WHERE id = ?")
        .bind(id)
        .execute(pool)
        .await?;
    Ok(result.rows_affected() > 0)
}

/// Fetch one custom provider (non-secret columns).
pub async fn get_custom_provider(
    pool: &SqlitePool,
    id: &str,
) -> Result<Option<CustomProvider>, sqlx::Error> {
    sqlx::query_as(
        "SELECT id, display_name, base_url, wire_protocol, created_at FROM custom_providers WHERE id = ?",
    )
    .bind(id)
    .fetch_optional(pool)
    .await
}

/// List every custom provider with a `has_key` flag (true when an encrypted
/// key is stored). The key bytes never leave the DB layer.
pub async fn list_custom_providers_with_key_status(
    pool: &SqlitePool,
) -> Result<Vec<(CustomProvider, bool)>, sqlx::Error> {
    let rows: Vec<(String, String, String, String, i64, bool)> = sqlx::query_as(
        "SELECT id, display_name, base_url, wire_protocol, created_at, (encrypted_key IS NOT NULL) \
         FROM custom_providers ORDER BY created_at",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(
            |(id, display_name, base_url, wire_protocol, created_at, has_key)| {
                (
                    CustomProvider {
                        id,
                        display_name,
                        base_url,
                        wire_protocol,
                        created_at,
                    },
                    has_key,
                )
            },
        )
        .collect())
}

/// Insert a model under a provider. A duplicate `(provider_id, model_id)`
/// violates the UNIQUE constraint (surfaced as a sqlx error the handler maps
/// to 409). Returns the new model id.
pub async fn insert_custom_model(
    pool: &SqlitePool,
    provider_id: &str,
    model_id: &str,
    display_label: &str,
    tier_hint: Option<&str>,
) -> Result<String, sqlx::Error> {
    let id = new_id();
    sqlx::query(
        "INSERT INTO custom_models (id, provider_id, model_id, display_label, tier_hint, created_at) \
         VALUES (?, ?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(provider_id)
    .bind(model_id)
    .bind(display_label)
    .bind(tier_hint)
    .bind(now())
    .execute(pool)
    .await?;
    Ok(id)
}

/// Delete one custom model. Returns true if a row was removed.
pub async fn delete_custom_model(pool: &SqlitePool, id: &str) -> Result<bool, sqlx::Error> {
    let result = sqlx::query("DELETE FROM custom_models WHERE id = ?")
        .bind(id)
        .execute(pool)
        .await?;
    Ok(result.rows_affected() > 0)
}

/// List models under a provider.
pub async fn list_custom_models(
    pool: &SqlitePool,
    provider_id: &str,
) -> Result<Vec<CustomModel>, sqlx::Error> {
    sqlx::query_as(
        "SELECT id, provider_id, model_id, display_label, tier_hint, created_at \
         FROM custom_models WHERE provider_id = ? ORDER BY created_at",
    )
    .bind(provider_id)
    .fetch_all(pool)
    .await
}

/// Load every custom-provider model as a `(genai_name, ModelOverride)` pair to
/// fold into the live override map. `genai_name` is `<wire_protocol>::<model_id>`
/// so genai pins the adapter (never name-inference); the override carries the
/// provider `base_url` (normalized) as the endpoint and the decrypted key as
/// `resolved_key`. Models whose provider has no key, or whose key fails to
/// decrypt, are skipped with a WARN — one bad row never breaks startup, and a
/// keyless custom model never falls through to a BYOK adapter slot.
pub async fn load_custom_model_overrides(
    pool: &SqlitePool,
    credential_key: &CredentialKey,
) -> Result<Vec<(String, crate::config::ModelOverride)>, sqlx::Error> {
    let rows: Vec<(String, String, Option<Vec<u8>>, String)> = sqlx::query_as(
        "SELECT p.wire_protocol, p.base_url, p.encrypted_key, m.model_id \
         FROM custom_models m JOIN custom_providers p ON m.provider_id = p.id",
    )
    .fetch_all(pool)
    .await?;

    let mut out = Vec::with_capacity(rows.len());
    for (wire_protocol, base_url, encrypted_key, model_id) in rows {
        let Some(blob) = encrypted_key else {
            warn!(model_id = %model_id, "load_custom_model_overrides: provider has no key — skipping model");
            continue;
        };
        let resolved_key = match decrypt(credential_key, &blob) {
            Ok(k) => k,
            Err(e) => {
                warn!(model_id = %model_id, error = %e, "load_custom_model_overrides: key decrypt failed — skipping model");
                continue;
            }
        };
        out.push((
            format!("{}::{}", wire_protocol, model_id),
            crate::config::ModelOverride {
                endpoint: Some(crate::config::normalize_base_url(&base_url)),
                api_key_env: None,
                byok_provider: None,
                resolved_key: Some(resolved_key),
            },
        ));
    }
    Ok(out)
}

/// List every custom model for `GET /models`: `(group_display_name, has_key,
/// genai_name, label, tier_hint)`. `genai_name` is `<wire_protocol>::<model_id>`
/// — the value an agent's `model` field is set to (custom models dispatch by
/// full genai name; short-alias / tier selection is deferred). `has_key` drives
/// the entry's `dispatchable` flag.
pub async fn list_custom_models_for_discovery(
    pool: &SqlitePool,
) -> Result<Vec<(String, bool, String, String, Option<String>)>, sqlx::Error> {
    let rows: Vec<(String, bool, String, String, String, Option<String>)> = sqlx::query_as(
        "SELECT p.display_name, (p.encrypted_key IS NOT NULL), p.wire_protocol, m.model_id, m.display_label, m.tier_hint \
         FROM custom_models m JOIN custom_providers p ON m.provider_id = p.id \
         ORDER BY p.created_at, m.created_at",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(group, has_key, wire, model_id, label, tier_hint)| {
            (
                group,
                has_key,
                format!("{}::{}", wire, model_id),
                label,
                tier_hint,
            )
        })
        .collect())
}

/// Flip `config.credential_status` from `"missing"` to `"set"` on every
/// `kind = 'http'` integration whose `config.credential_lookup_name` matches
/// `credential_name`. Returns the affected integration IDs so the caller can
/// emit `IntegrationUpdated` for each.
///
/// Called from `handle_callback_response` after a watcher / MCP credential
/// lands, to cover the catalog-install case where the credential is stored
/// against the watcher (or MCP) integration but a companion HTTP integration
/// references it by name. Without this, the HTTP integration's
/// `credential_status` stays "missing" forever even though the runtime
/// successfully resolves the credential by name on every request.
pub async fn upgrade_http_integrations_for_credential_lookup(
    pool: &SqlitePool,
    credential_name: &str,
) -> Result<Vec<String>, sqlx::Error> {
    let ids: Vec<(String,)> = sqlx::query_as(
        "SELECT id FROM integrations
         WHERE kind = 'http'
           AND json_extract(config, '$.credential_lookup_name') = ?
           AND json_extract(config, '$.credential_status') = 'missing'",
    )
    .bind(credential_name)
    .fetch_all(pool)
    .await?;
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let ts = now();
    let mut upgraded = Vec::with_capacity(ids.len());
    for (id,) in ids {
        sqlx::query(
            "UPDATE integrations
             SET config = json_set(config, '$.credential_status', 'set'),
                 updated_at = ?
             WHERE id = ?",
        )
        .bind(ts)
        .bind(&id)
        .execute(pool)
        .await?;
        upgraded.push(id);
    }
    Ok(upgraded)
}

/// Returns true if any integration *other than* `excluding_integration_id`
/// references the credential, either via the `integrations.credential_id` FK
/// or via `HttpIntegrationConfig.credential_lookup_name` matching the
/// credential's `name`.
///
/// `excluding_integration_id` is the integration that was just deleted —
/// callers pass it so the helper doesn't see its own about-to-vanish row.
/// Pass `None` for a generic "is this referenced anywhere?" check.
///
/// Four reference styles are counted, so the refcount is authoritative and
/// reaping a deleted integration's credential can never pull one out from
/// under a still-live integration:
/// - the `integrations.credential_id` FK (single-credential http / watcher),
/// - an http sibling's `credential_lookup_name` matching the credential name,
/// - a watcher's `credential_refs[]` matching by `source_credential_id` (id)
///   or `source_credential_name` (legacy name fallback),
/// - MCP name-ownership: an `mcp:<mcpId>:<var>` credential is live as long as
///   its owning MCP integration (`<mcpId>`) exists — MCP credentials are
///   resolved by name convention, not by FK or ref, so without this branch a
///   watcher reusing an MCP credential would delete it on the watcher's own
///   teardown. The excluded integration is omitted from every branch so the
///   credential of the integration being deleted is seen as unreferenced.
pub async fn credential_is_referenced(
    pool: &SqlitePool,
    credential_id: &str,
    excluding_integration_id: Option<&str>,
) -> Result<bool, sqlx::Error> {
    let exclude = excluding_integration_id.unwrap_or("");
    let row: (i64,) = sqlx::query_as(
        "SELECT ( \
            EXISTS ( \
                SELECT 1 FROM integrations i \
                JOIN credentials c ON c.id = ?1 \
                WHERE i.id != ?2 \
                  AND ( \
                    i.credential_id = ?1 \
                    OR json_extract(i.config, '$.credential_lookup_name') = c.name \
                    OR EXISTS ( \
                        SELECT 1 FROM json_each(json_extract(i.config, '$.credential_refs')) je \
                        WHERE json_extract(je.value, '$.source_credential_id') = ?1 \
                           OR json_extract(je.value, '$.source_credential_name') = c.name \
                    ) \
                  ) \
            ) \
            OR EXISTS ( \
                SELECT 1 FROM credentials c2 \
                JOIN integrations m ON m.kind = 'mcp' AND m.id != ?2 \
                WHERE c2.id = ?1 AND c2.name LIKE 'mcp:' || m.id || ':%' \
            ) \
         )",
    )
    .bind(credential_id)
    .bind(exclude)
    .fetch_one(pool)
    .await?;
    Ok(row.0 != 0)
}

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
