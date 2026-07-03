use crate::db::models::*;
use sqlx::SqlitePool;

use super::{new_id, now};

const USER_COLUMNS: &str = "id, display_name, timezone, created_at";

fn row_to_user(r: UserRow) -> User {
    User {
        id: r.id,
        display_name: r.display_name,
        timezone: r.timezone,
        created_at: r.created_at,
    }
}

/// Create a user; errors if the display name already exists.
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

/// Sentinel user id owning globally-scoped BYOK credentials. Seeded at boot,
/// filtered from `list_users`; its name is reserved (case-insensitive) at login.
pub const SYSTEM_USER_ID: &str = "system";

/// Seed the sentinel system user row if missing. Idempotent.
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

/// `create_user_with_id` error; callers recover from name collisions.
#[derive(Debug, thiserror::Error)]
pub enum CreateUserWithIdError {
    /// `display_name` UNIQUE collision; caller should retry with a new name.
    #[error("display_name '{0}' is already taken")]
    DisplayNameTaken(String),
    /// Caller passed the sentinel `SYSTEM_USER_ID`.
    #[error("refusing to create user with sentinel SYSTEM_USER_ID")]
    SentinelId,
    /// Any other database error.
    #[error(transparent)]
    Db(#[from] sqlx::Error),
}

/// Inserts a user row with a caller-supplied id (edge-minted session subs).
/// Race-safe: id-UNIQUE loser re-selects the winner's row; name-UNIQUE
/// collisions surface as `DisplayNameTaken`; rejects SYSTEM_USER_ID (any case).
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

/// Updates display_name (true if a row changed); UNIQUE violations surface
/// raw so the API layer can map to 409.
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

/// Get-or-create by display name; INSERT-then-SELECT avoids TOCTOU races on
/// concurrent first logins.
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
    // Exclude the sentinel system row — never an assignable participant.
    let sql = format!("SELECT {USER_COLUMNS} FROM users WHERE id != ? ORDER BY created_at ASC");
    let rows = sqlx::query_as::<_, UserRow>(&sql)
        .bind(SYSTEM_USER_ID)
        .fetch_all(pool)
        .await?;
    Ok(rows.into_iter().map(row_to_user).collect())
}

/// Sets/clears a user's IANA timezone; caller must validate against
/// chrono_tz::Tz first (column is opaque).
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

/// Rejects a display name colliding with an active non-fork agent title
/// (user dups already caught by UNIQUE).
pub async fn check_user_name_available(pool: &SqlitePool, name: &str) -> Result<(), String> {
    // Reserve `system` (case-insensitive) — the sentinel must not be shadowable.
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
