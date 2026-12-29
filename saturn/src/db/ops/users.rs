use crate::db::models::*;
use crate::prefix::{facts, notice, NoticeKind};
use sqlx::{SqliteConnection, SqlitePool};

use super::{new_id, now};

const USER_COLUMNS: &str = "id, display_name, timezone, created_at";

async fn find_user<'e>(
    executor: impl sqlx::SqliteExecutor<'e>,
    column: &'static str,
    value: &str,
) -> Result<Option<User>, sqlx::Error> {
    let sql = format!("SELECT {USER_COLUMNS} FROM users WHERE {column} = ?");
    let row: Option<UserRow> = sqlx::query_as(&sql)
        .bind(value)
        .fetch_optional(executor)
        .await?;
    Ok(row.map(row_to_user))
}

async fn insert_user(conn: &mut SqliteConnection, display_name: &str) -> Result<User, sqlx::Error> {
    let id = new_id();
    let created_at = now();
    sqlx::query("INSERT INTO users (id, display_name, created_at) VALUES (?, ?, ?)")
        .bind(&id)
        .bind(display_name)
        .bind(created_at)
        .execute(conn)
        .await?;
    Ok(User {
        id,
        display_name: display_name.to_string(),
        timezone: None,
        created_at,
    })
}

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
    let user = insert_user(&mut tx, display_name).await?;
    tx.commit().await?;
    Ok(user)
}

pub async fn get_user(pool: &SqlitePool, id: &str) -> Result<Option<User>, sqlx::Error> {
    find_user(pool, "id", id).await
}

pub async fn get_user_by_name(
    pool: &SqlitePool,
    display_name: &str,
) -> Result<Option<User>, sqlx::Error> {
    find_user(pool, "display_name", display_name).await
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
    sqlx::query("INSERT OR IGNORE INTO users (id, display_name, created_at) VALUES (?, ?, ?)")
        .bind(SYSTEM_USER_ID)
        .bind(SYSTEM_USER_ID)
        .bind(now())
        .execute(pool)
        .await?;
    Ok(())
}

/// A user's id as agents see it: a prefix that their tools accept. An id of
/// another form stays whole, for its start is neither unique nor accepted.
pub(crate) fn short_user_id(id: &str) -> &str {
    match uuid::Uuid::parse_str(id) {
        Ok(_) => &id[..8],
        Err(_) => id,
    }
}

/// Whether an ask between the agent `a.id` and the user `?1` is still open.
const OPEN_ASK: &str = "EXISTS (SELECT 1 FROM callbacks c WHERE c.status = 'pending' AND (
     (c.sender_kind = 'agent' AND c.sender_id = a.id AND c.target_user_id = ?1)
     OR (c.sender_kind = 'user' AND c.sender_id = ?1 AND c.to_agent = a.id)))";

/// Whether the agent knows the user by its rows as they are now, those that a
/// copy holds without their messages included, or by an ask still open.
pub(crate) async fn knows_user(
    conn: &mut SqliteConnection,
    agent_id: &str,
    user_id: &str,
) -> Result<bool, sqlx::Error> {
    let sql = format!(
        "SELECT EXISTS (SELECT 1 FROM agents a WHERE a.id = ?2 AND ({OPEN_ASK}
           OR EXISTS (SELECT 1 FROM agent_history h WHERE h.agent_id = a.id
             AND COALESCE(h.from_label, '') NOT IN ('system', 'self')
             AND instr(h.message_json, ?3))))"
    );
    sqlx::query_scalar(&sql)
        .bind(user_id)
        .bind(agent_id)
        .bind(facts::user_tag(short_user_id(user_id)))
        .fetch_one(conn)
        .await
}

/// The id and the name of each user.
pub(crate) async fn user_names(
    conn: &mut SqliteConnection,
) -> Result<Vec<(String, String)>, sqlx::Error> {
    sqlx::query_as("SELECT id, display_name FROM users WHERE id != ? ORDER BY created_at, id")
        .bind(SYSTEM_USER_ID)
        .fetch_all(conn)
        .await
}

/// Queues the news of a rename for each live agent that knows the user: from
/// its history since the last compaction, or from an ask between them that is
/// still open. Forks are one-shot.
async fn tell_of_rename(
    conn: &mut SqliteConnection,
    user: &User,
    new_name: &str,
) -> Result<(), sqlx::Error> {
    // `CROSS JOIN` keeps SQLite from reading every message of the user again
    // for each agent.
    let sql = format!(
        "SELECT a.id FROM agents a
         WHERE a.status != 'terminated' AND a.ephemeral_parent_id IS NULL AND (
           EXISTS (SELECT 1 FROM agent_history h CROSS JOIN messages m ON m.id = h.message_id
                   WHERE h.agent_id = a.id AND m.sender_kind = 'user' AND m.sender_id = ?1)
           OR {OPEN_ASK})"
    );
    let knowing: Vec<String> = sqlx::query_scalar(&sql)
        .bind(&user.id)
        .fetch_all(&mut *conn)
        .await?;
    let body = facts::user_renamed(&user.display_name, new_name, short_user_id(&user.id));
    for agent in &knowing {
        notice::queue_on(conn, agent, NoticeKind::User, &body).await?;
    }
    Ok(())
}

/// Updates display_name and queues a notice of it (false if there is no such
/// user); UNIQUE violations surface raw so the API layer can map to 409.
pub async fn set_user_display_name(
    pool: &SqlitePool,
    user_id: &str,
    display_name: &str,
) -> Result<bool, sqlx::Error> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    if !name_available_on(&mut tx, display_name, Some(user_id)).await? {
        return Err(name_collision("users.display_name"));
    }
    let Some(user) = find_user(&mut *tx, "id", user_id).await? else {
        return Ok(false);
    };
    if user.display_name != display_name {
        sqlx::query("UPDATE users SET display_name = ? WHERE id = ?")
            .bind(display_name)
            .bind(user_id)
            .execute(&mut *tx)
            .await?;
        tell_of_rename(&mut tx, &user, display_name).await?;
    }
    tx.commit().await?;
    Ok(true)
}

/// Exact principal lookup and serialized admission of a previously unused name.
pub async fn create_or_get_user_by_name(
    pool: &SqlitePool,
    display_name: &str,
) -> Result<User, sqlx::Error> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    if let Some(user) = find_user(&mut *tx, "display_name", display_name).await? {
        return Ok(user);
    }
    if !name_available_on(&mut tx, display_name, None).await? {
        return Err(name_collision("users.display_name"));
    }
    let user = insert_user(&mut tx, display_name).await?;
    tx.commit().await?;
    Ok(user)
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{self, AgentStatus};
    use crate::test_support;
    use genai::chat::ChatMessage;

    #[test]
    fn only_a_uuid_is_shortened() {
        let id = new_id();
        assert_eq!(short_user_id(&id), &id[..8]);
        for whole in ["google:1123581321", "u1", ""] {
            assert_eq!(short_user_id(whole), whole);
        }
    }

    #[tokio::test]
    async fn a_rename_is_told_to_live_agents_that_know_the_user() {
        let pool = test_support::pool().await;
        let ada = db::create_user(&pool, "Ada").await.unwrap().id;
        let bob = db::create_user(&pool, "Bob").await.unwrap().id;
        let user = |id: &str| MessageSender::User(id.to_owned());
        let make = async |title: &str| test_support::agent(&pool, title).await.id;
        let row = ChatMessage::user("hello");
        let hear = async |agent: &str, from: &str| {
            let sender = user(from);
            let message = db::NewMessage::new(&sender, agent, "hello");
            let id = db::create_message(&pool, message).await.unwrap().id;
            db::append_history_message(&pool, agent, &row, Some(&id), Some("user"))
                .await
                .unwrap();
        };
        let ask = async |asker: &MessageSender, to: Option<&str>, target: Option<&str>| {
            let ask = db::NewCallback {
                target_user: target,
                ..db::NewCallback::new(asker, to, 60)
            };
            db::create_callback(&pool, ask).await.unwrap().id
        };

        let mut knowing = Vec::new();
        for title in ["heard", "asks her", "asked by her"] {
            knowing.push(make(title).await);
        }
        hear(&knowing[0], &ada).await;
        let asker = MessageSender::Agent(knowing[1].clone());
        ask(&asker, None, Some(&ada)).await;
        ask(&user(&ada), Some(&knowing[2]), None).await;

        make("stranger").await;
        // A promoted Ask holds its parent's rows without their messages.
        let inherits = make("inherits").await;
        db::append_history_message(&pool, &inherits, &row, None, Some("user"))
            .await
            .unwrap();
        hear(&make("heard Bob").await, &bob).await;
        let asker = MessageSender::Agent(make("asked before").await);
        let answered = ask(&asker, None, Some(&ada)).await;
        assert!(db::fulfill_callback(&pool, &answered).await.unwrap());
        ask(&asker, None, None).await;
        ask(&asker, None, Some(&bob)).await;
        let compacted = make("compacted").await;
        hear(&compacted, &ada).await;
        let summary = ChatMessage::user("summary");
        db::replace_history_with_summary(&pool, &compacted, &summary)
            .await
            .unwrap();
        let ended = make("ended").await;
        hear(&ended, &ada).await;
        let end = AgentStatus::Terminated;
        db::transition_agent_status(&pool, &ended, AgentStatus::Idle, end)
            .await
            .unwrap();
        let fork = make("fork").await;
        hear(&fork, &ada).await;
        sqlx::query("UPDATE agents SET ephemeral_parent_id = ? WHERE id = ?")
            .bind(&knowing[0])
            .bind(&fork)
            .execute(&pool)
            .await
            .unwrap();

        for (user, name, found) in [
            (&*ada, "Ada", true),
            ("missing", "Nobody", false),
            (&ada, "Grace", true),
        ] {
            let renamed = set_user_display_name(&pool, user, name).await;
            assert_eq!(renamed.unwrap(), found, "{name}");
        }
        assert!(set_user_display_name(&pool, &ada, "bob").await.is_err());
        let mut told: Vec<(String, String)> =
            sqlx::query_as("SELECT agent_id, kind FROM pending_notices")
                .fetch_all(&pool)
                .await
                .unwrap();
        told.sort();
        knowing.sort();
        let expected: Vec<_> = knowing.into_iter().map(|id| (id, "user".into())).collect();
        assert_eq!(told, expected);
    }
}
