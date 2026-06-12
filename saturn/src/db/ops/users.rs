use crate::db::models::*;
use sqlx::SqlitePool;

use super::{new_id, now};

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
