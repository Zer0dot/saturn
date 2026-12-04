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

async fn name_available_on(
    connection: &mut sqlx::SqliteConnection,
    name: &str,
    exclude_id: Option<&str>,
) -> Result<bool, sqlx::Error> {
    if name.eq_ignore_ascii_case(SYSTEM_USER_ID) {
        return Ok(false);
    }
    sqlx::query_scalar(
        "SELECT NOT EXISTS(SELECT 1 FROM users WHERE display_name = ? COLLATE NOCASE AND (? IS NULL OR id != ?))
         AND NOT EXISTS(SELECT 1 FROM agents WHERE title = ? COLLATE NOCASE AND status != 'terminated' AND ephemeral_parent_id IS NULL)",
    ).bind(name).bind(exclude_id).bind(exclude_id).bind(name)
    .fetch_one(connection).await
}

#[derive(Debug, thiserror::Error)]
#[error("UNIQUE constraint failed: {0}")]
struct NameCollision(&'static str);

impl sqlx::error::DatabaseError for NameCollision {
    fn message(&self) -> &str {
        self.0
    }
    fn code(&self) -> Option<std::borrow::Cow<'_, str>> {
        None
    }
    fn as_error(&self) -> &(dyn std::error::Error + Send + Sync + 'static) {
        self
    }
    fn as_error_mut(&mut self) -> &mut (dyn std::error::Error + Send + Sync + 'static) {
        self
    }
    fn into_error(self: Box<Self>) -> Box<dyn std::error::Error + Send + Sync + 'static> {
        self
    }
    fn kind(&self) -> sqlx::error::ErrorKind {
        sqlx::error::ErrorKind::UniqueViolation
    }
}

pub(super) fn name_collision(column: &'static str) -> sqlx::Error {
    sqlx::Error::Database(Box::new(NameCollision(column)))
}

/// Create a user; errors if the display name already exists.
pub async fn create_user(pool: &SqlitePool, display_name: &str) -> Result<User, sqlx::Error> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    if !name_available_on(&mut tx, display_name, None).await? {
        return Err(name_collision("users.display_name"));
    }
    let id = new_id();
    let ts = now();

    sqlx::query("INSERT INTO users (id, display_name, created_at) VALUES (?, ?, ?)")
        .bind(&id)
        .bind(display_name)
        .bind(ts)
        .execute(&mut *tx)
        .await?;

    tx.commit().await?;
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

/// Stored display name of a non-system user matching `display_name` ignoring
/// case; for prompting only, never for resolving an identity.
pub async fn find_user_display_name_nocase(
    pool: &SqlitePool,
    display_name: &str,
) -> Result<Option<String>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT display_name FROM users WHERE display_name = ?1 COLLATE NOCASE \
         AND id != ?2 ORDER BY display_name LIMIT 1",
    )
    .bind(display_name)
    .bind(SYSTEM_USER_ID)
    .fetch_optional(pool)
    .await
}

/// Users (excluding the system sentinel) whose ID starts with `prefix`, up to `limit`.
pub async fn find_users_by_id_prefix(
    pool: &SqlitePool,
    prefix: &str,
    limit: i64,
) -> Result<Vec<User>, sqlx::Error> {
    let sql = format!(
        "SELECT {USER_COLUMNS} FROM users WHERE substr(id, 1, length(?1)) = ?1 AND id != ?2 ORDER BY id LIMIT ?3"
    );
    let rows = sqlx::query_as::<_, UserRow>(&sql)
        .bind(prefix)
        .bind(SYSTEM_USER_ID)
        .bind(limit)
        .fetch_all(pool)
        .await?;
    Ok(rows.into_iter().map(row_to_user).collect())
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
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let existing =
        sqlx::query_as::<_, UserRow>(&format!("SELECT {USER_COLUMNS} FROM users WHERE id = ?"))
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;
    if let Some(row) = existing {
        return Ok(row_to_user(row));
    }
    if !name_available_on(&mut tx, display_name, None).await? {
        return Err(CreateUserWithIdError::DisplayNameTaken(
            display_name.to_owned(),
        ));
    }
    let ts = now();
    sqlx::query("INSERT INTO users (id, display_name, created_at) VALUES (?, ?, ?)")
        .bind(id)
        .bind(display_name)
        .bind(ts)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(User {
        id: id.to_string(),
        display_name: display_name.to_string(),
        timezone: None,
        created_at: ts,
    })
}

/// Updates display_name (true if a row changed); UNIQUE violations surface
/// raw so the API layer can map to 409.
pub async fn set_user_display_name(
    pool: &SqlitePool,
    user_id: &str,
    display_name: &str,
) -> Result<bool, sqlx::Error> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    if !name_available_on(&mut tx, display_name, Some(user_id)).await? {
        return Err(name_collision("users.display_name"));
    }
    let result = sqlx::query("UPDATE users SET display_name = ? WHERE id = ?")
        .bind(display_name)
        .bind(user_id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(result.rows_affected() > 0)
}

/// Exact principal lookup and serialized admission of a previously unused name.
pub async fn create_or_get_user_by_name(
    pool: &SqlitePool,
    display_name: &str,
) -> Result<User, sqlx::Error> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let existing = sqlx::query_as::<_, UserRow>(&format!(
        "SELECT {USER_COLUMNS} FROM users WHERE display_name = ?"
    ))
    .bind(display_name)
    .fetch_optional(&mut *tx)
    .await?;
    if let Some(row) = existing {
        return Ok(row_to_user(row));
    }
    if !name_available_on(&mut tx, display_name, None).await? {
        return Err(name_collision("users.display_name"));
    }
    let id = new_id();
    let ts = now();
    sqlx::query("INSERT INTO users (id, display_name, created_at) VALUES (?, ?, ?)")
        .bind(&id)
        .bind(display_name)
        .bind(ts)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(User {
        id,
        display_name: display_name.to_string(),
        timezone: None,
        created_at: ts,
    })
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

/// Rejects case-insensitive collisions with user or active persistent-agent names.
pub async fn check_user_name_available(pool: &SqlitePool, name: &str) -> Result<(), String> {
    check_user_name_available_except(pool, name, None).await
}

pub async fn check_user_name_available_except(
    pool: &SqlitePool,
    name: &str,
    exclude_id: Option<&str>,
) -> Result<(), String> {
    // Reserve `system` (case-insensitive) — the sentinel must not be shadowable.
    if name.eq_ignore_ascii_case(SYSTEM_USER_ID) {
        return Err("'system' is a reserved name".to_string());
    }
    let user_exists: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM users WHERE display_name = ? COLLATE NOCASE AND (? IS NULL OR id != ?))",
    ).bind(name).bind(exclude_id).bind(exclude_id).fetch_one(pool).await
        .map_err(|error| format!("db error checking user-name collision: {error}"))?;
    if user_exists {
        return Err(format!("a user named '{name}' already exists"));
    }
    let agent_exists = super::agents::active_agent_title_taken(pool, name)
        .await
        .map_err(|e| format!("db error checking agent-name collision: {}", e))?;
    if agent_exists {
        return Err(format!(
            "an active agent named '{}' exists; user display names must not collide with agent titles",
            name
        ));
    }
    Ok(())
}
