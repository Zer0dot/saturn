//! Canvas registry in the host-level user store: which canvases exist on
//! this host and who belongs to each.

use rand::Rng;
use sqlx::SqlitePool;

use super::now;

/// The canvas every install starts with. It is served at the root, is open
/// to every user of the host, and keeps the pre-registry behaviour.
pub const DEFAULT_CANVAS_ID: &str = "default";

/// Registry rows a host may hold, the default canvas included. Each canvas
/// is a set of processes, so this bounds what one host is asked to run.
pub const MAX_CANVASES: i64 = 32;

#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct Canvas {
    pub id: String,
    pub name: String,
    /// The caller's role, `None` when they see the canvas only because it
    /// is open.
    pub role: Option<String>,
    pub created_at: i64,
}

impl Canvas {
    /// Public path the canvas is served under.
    pub fn path(&self) -> String {
        if self.id == DEFAULT_CANVAS_ID {
            String::new()
        } else {
            format!("/c/{}", self.id)
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum CreateCanvasError {
    #[error(transparent)]
    Sqlx(#[from] sqlx::Error),
    #[error("this host already has the maximum of {MAX_CANVASES} canvases")]
    Limit,
}

/// Canvases `user_id` may enter: the open ones and those they belong to.
pub async fn list_canvases_for(
    pool: &SqlitePool,
    user_id: &str,
) -> Result<Vec<Canvas>, sqlx::Error> {
    sqlx::query_as(
        "SELECT c.id, c.name, m.role, c.created_at FROM canvases c \
         LEFT JOIN canvas_members m ON m.canvas_id = c.id AND m.user_id = ? \
         WHERE c.access = 'open' OR m.user_id IS NOT NULL ORDER BY c.ordinal",
    )
    .bind(user_id)
    .fetch_all(pool)
    .await
}

/// Unknown legacy canvases are open, but retirement must never fall back
/// to "unknown" after the active row disappears.
pub async fn may_use_canvas<'e>(
    executor: impl sqlx::Executor<'e, Database = sqlx::Sqlite>,
    canvas_id: &str,
    user_id: &str,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT NOT EXISTS(SELECT 1 FROM us.retired_canvases WHERE id = ?1) AND NOT EXISTS (
            SELECT 1 FROM canvases c WHERE c.id = ?1 AND c.access != 'open' AND NOT EXISTS(
                SELECT 1 FROM canvas_members m WHERE m.canvas_id = c.id AND m.user_id = ?2
            )
        )",
    )
    .bind(canvas_id)
    .bind(user_id)
    .fetch_one(executor)
    .await
}

/// True only for a retired ID, not a canvas which never had a registry.
pub async fn canvas_retired(pool: &SqlitePool, id: &str) -> Result<bool, sqlx::Error> {
    if id == DEFAULT_CANVAS_ID || !crate::db::user_store::is_attached(pool).await? {
        return Ok(false);
    }
    sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM us.retired_canvases WHERE id = ?)")
        .bind(id)
        .fetch_one(pool)
        .await
}

/// Who may create a canvas: anyone who may enter at least one canvas on
/// this host.
pub async fn may_create_canvas(pool: &SqlitePool, user_id: &str) -> Result<bool, sqlx::Error> {
    Ok(!list_canvases_for(pool, user_id).await?.is_empty())
}

fn new_canvas_id() -> String {
    const ALPHABET: &[u8] = b"abcdefghijklmnopqrstuvwxyz234567";
    let mut rng = rand::thread_rng();
    let mut id = String::from("c");
    for _ in 0..12 {
        id.push(ALPHABET[rng.gen_range(0..ALPHABET.len())] as char);
    }
    id
}

/// Registers a members-only canvas owned by `user_id`. The canvas and its
/// owner are written together, so no canvas is ever left without one.
pub async fn create_canvas(
    pool: &SqlitePool,
    name: &str,
    user_id: &str,
) -> Result<Canvas, CreateCanvasError> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let canvas = register_canvas_on(&mut tx, name, user_id).await?;
    tx.commit().await?;
    Ok(canvas)
}

/// The same active-canvas/port limits apply to create and import. Caller owns
/// the IMMEDIATE transaction: import keeps these rows invisible until its
/// projected root is durable and its idempotency receipt can commit with them.
pub(crate) async fn register_canvas_on(
    conn: &mut sqlx::SqliteConnection,
    name: &str,
    user_id: &str,
) -> Result<Canvas, CreateCanvasError> {
    let now = now();
    let (count, next): (i64, i64) = sqlx::query_as(
        "SELECT COUNT(*),
                MAX(COALESCE(MAX(ordinal), 0), (SELECT COALESCE(MAX(ordinal), 0) FROM us.retired_canvases)) + 1
         FROM us.canvases",
    )
    .fetch_one(&mut *conn)
    .await?;
    let port_base = std::env::var("SUPERVISOR_PORT_BASE")
        .ok()
        .and_then(|value| value.parse::<u16>().ok())
        .unwrap_or(3300);
    if count >= MAX_CANVASES || next > (i64::from(u16::MAX) - i64::from(port_base) - 1) / 2 {
        return Err(CreateCanvasError::Limit);
    }
    let id = loop {
        let id = new_canvas_id();
        let reserved: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM us.canvases WHERE id = ?1)
                 OR EXISTS(SELECT 1 FROM us.retired_canvases WHERE id = ?1)",
        )
        .bind(&id)
        .fetch_one(&mut *conn)
        .await?;
        if !reserved {
            break id;
        }
    };
    sqlx::query(
        "INSERT INTO us.canvases (id, name, ordinal, access, created_by, created_at) \
         VALUES (?, ?, ?, 'members', ?, ?)",
    )
    .bind(&id)
    .bind(name)
    .bind(next)
    .bind(user_id)
    .bind(now)
    .execute(&mut *conn)
    .await?;
    sqlx::query(
        "INSERT INTO us.canvas_members (canvas_id, user_id, role, added_by, added_at) \
         VALUES (?, ?, 'owner', ?, ?)",
    )
    .bind(&id)
    .bind(user_id)
    .bind(user_id)
    .bind(now)
    .execute(&mut *conn)
    .await?;
    Ok(Canvas {
        id,
        name: name.to_string(),
        role: Some("owner".to_string()),
        created_at: now,
    })
}

/// Update the display name only. Child ownership is checked in the same
/// statement as the write; Default uses the caller's verified operator policy.
pub async fn rename_canvas(
    pool: &SqlitePool,
    canvas_id: &str,
    user_id: &str,
    name: &str,
    can_rename_default: bool,
) -> Result<Option<Canvas>, sqlx::Error> {
    let update = sqlx::query_as(
        "UPDATE us.canvases SET name = ? WHERE id = ? AND (
            (id = 'default' AND ?) OR (id != 'default' AND EXISTS (
                SELECT 1 FROM us.canvas_members m
                WHERE m.canvas_id = canvases.id AND m.user_id = ? AND m.role = 'owner'
            ))
         ) RETURNING id, name, CASE WHEN id = 'default' THEN NULL ELSE 'owner' END AS role, created_at",
    )
    .bind(name)
    .bind(canvas_id)
    .bind(can_rename_default)
    .bind(user_id);
    crate::db::returning_row(update, pool).await
}

/// Retire just the selected child. A single store transaction rechecks
/// ownership, records the permanent tombstone and removes live admission.
/// The supervisor acts on the intent; the request never moves files itself.
pub async fn retire_canvas(
    pool: &SqlitePool,
    canvas_id: &str,
    user_id: &str,
) -> Result<bool, sqlx::Error> {
    if canvas_id == DEFAULT_CANVAS_ID {
        return Ok(false);
    }
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let inserted = sqlx::query(
        "INSERT INTO us.retired_canvases (id, ordinal, retired_at, retired_by)
         SELECT id, ordinal, ?, ? FROM us.canvases WHERE id = ? AND EXISTS (
             SELECT 1 FROM us.canvas_members m
             WHERE m.canvas_id = canvases.id AND m.user_id = ? AND m.role = 'owner'
         )",
    )
    .bind(now())
    .bind(user_id)
    .bind(canvas_id)
    .bind(user_id)
    .execute(&mut *tx)
    .await?;
    if inserted.rows_affected() == 0 {
        return Ok(false);
    }
    for sql in [
        "DELETE FROM us.tool_pins WHERE canvas = ?",
        "DELETE FROM us.tool_pin_notices WHERE canvas = ?",
        "DELETE FROM us.canvas_invites WHERE canvas_id = ?",
        "DELETE FROM us.canvas_members WHERE canvas_id = ?",
        "DELETE FROM us.canvases WHERE id = ?",
    ] {
        sqlx::query(sql).bind(canvas_id).execute(&mut *tx).await?;
    }
    tx.commit().await?;
    Ok(true)
}

/// How long an invite stays usable.
pub const INVITE_TTL_SECS: i64 = 7 * 24 * 60 * 60;

/// Open canvases and never-registered legacy runtimes admit everyone.
/// A retired canvas is never open.
pub async fn canvas_is_open(pool: &SqlitePool, canvas_id: &str) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT NOT EXISTS(SELECT 1 FROM us.retired_canvases WHERE id = ?1)
             AND NOT EXISTS(SELECT 1 FROM canvases WHERE id = ?1 AND access != 'open')",
    )
    .bind(canvas_id)
    .fetch_one(pool)
    .await
}

/// Whether the registry holds `canvas_id`; `false` means it was deleted.
/// Without a user store there is no registry, and every canvas counts.
pub async fn canvas_registered(pool: &SqlitePool, canvas_id: &str) -> Result<bool, sqlx::Error> {
    if !crate::db::user_store::is_attached(pool).await? {
        return Ok(true);
    }
    sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM canvases WHERE id = ?)")
        .bind(canvas_id)
        .fetch_one(pool)
        .await
}

/// The role `user_id` holds on `canvas_id`, if they are a member.
pub async fn canvas_role(
    pool: &SqlitePool,
    canvas_id: &str,
    user_id: &str,
) -> Result<Option<String>, sqlx::Error> {
    sqlx::query_scalar("SELECT role FROM canvas_members WHERE canvas_id = ? AND user_id = ?")
        .bind(canvas_id)
        .bind(user_id)
        .fetch_optional(pool)
        .await
}

/// Who may invite to a canvas: anyone who may use it.
pub async fn may_invite(
    pool: &SqlitePool,
    canvas_id: &str,
    user_id: &str,
) -> Result<bool, sqlx::Error> {
    may_use_canvas(pool, canvas_id, user_id).await
}

/// Who may remove members and revoke invites: the canvas's owners.
pub async fn may_remove_members(
    pool: &SqlitePool,
    canvas_id: &str,
    user_id: &str,
) -> Result<bool, sqlx::Error> {
    Ok(canvas_role(pool, canvas_id, user_id).await?.as_deref() == Some("owner"))
}

#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow, serde::Serialize)]
pub struct CanvasMember {
    pub user_id: String,
    /// `None` when the user row is gone.
    pub display_name: Option<String>,
    pub role: String,
    pub added_at: i64,
}

/// Owners first, then in the order they joined.
pub async fn list_canvas_members(
    pool: &SqlitePool,
    canvas_id: &str,
) -> Result<Vec<CanvasMember>, sqlx::Error> {
    sqlx::query_as(
        "SELECT m.user_id, u.display_name, m.role, m.added_at FROM canvas_members m \
         LEFT JOIN users u ON u.id = m.user_id WHERE m.canvas_id = ? \
         ORDER BY m.role = 'owner' DESC, m.added_at, m.rowid",
    )
    .bind(canvas_id)
    .fetch_all(pool)
    .await
}

/// Ids of the users a members-only canvas is limited to; `None` when the
/// canvas is open to everyone on the host.
pub async fn canvas_member_ids(
    pool: &SqlitePool,
    canvas_id: &str,
) -> Result<Option<std::collections::HashSet<String>>, sqlx::Error> {
    if canvas_is_open(pool, canvas_id).await? {
        return Ok(None);
    }
    let ids: Vec<String> =
        sqlx::query_scalar("SELECT user_id FROM canvas_members WHERE canvas_id = ?")
            .bind(canvas_id)
            .fetch_all(pool)
            .await?;
    Ok(Some(ids.into_iter().collect()))
}

#[derive(Debug, PartialEq, Eq)]
pub enum RemoveMember {
    Removed,
    NotMember,
    /// A canvas always keeps an owner.
    LastOwner,
}

pub async fn remove_canvas_member(
    pool: &SqlitePool,
    canvas_id: &str,
    user_id: &str,
) -> Result<RemoveMember, sqlx::Error> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let role: Option<String> =
        sqlx::query_scalar("SELECT role FROM canvas_members WHERE canvas_id = ? AND user_id = ?")
            .bind(canvas_id)
            .bind(user_id)
            .fetch_optional(&mut *tx)
            .await?;
    let Some(role) = role else {
        return Ok(RemoveMember::NotMember);
    };
    if role == "owner" {
        let owners: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM canvas_members WHERE canvas_id = ? AND role = 'owner'",
        )
        .bind(canvas_id)
        .fetch_one(&mut *tx)
        .await?;
        if owners <= 1 {
            return Ok(RemoveMember::LastOwner);
        }
    }
    sqlx::query("DELETE FROM canvas_members WHERE canvas_id = ? AND user_id = ?")
        .bind(canvas_id)
        .bind(user_id)
        .execute(&mut *tx)
        .await?;
    // Their pending invites go with them, or they could walk back in.
    sqlx::query(
        "UPDATE canvas_invites SET revoked_at = ? WHERE canvas_id = ? AND created_by = ? \
         AND used_by IS NULL AND revoked_at IS NULL",
    )
    .bind(now())
    .bind(canvas_id)
    .bind(user_id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(RemoveMember::Removed)
}

/// What the store keeps of an invite token.
pub fn invite_token_hash(token: &str) -> String {
    use sha2::Digest;
    hex::encode(sha2::Sha256::digest(token.as_bytes()))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CanvasInvite {
    /// Shown once; only its hash is stored.
    pub token: String,
    pub token_hash: String,
    pub expires_at: i64,
}

/// Issues a single-use invite to `canvas_id`.
pub async fn create_canvas_invite(
    pool: &SqlitePool,
    canvas_id: &str,
    created_by: &str,
) -> Result<Option<CanvasInvite>, sqlx::Error> {
    let token = hex::encode(rand::thread_rng().gen::<[u8; 32]>());
    let token_hash = invite_token_hash(&token);
    let now = now();
    let expires_at = now + INVITE_TTL_SECS;
    let result = sqlx::query(
        "INSERT INTO canvas_invites (token_hash, canvas_id, created_by, created_at, expires_at)
         SELECT ?1, ?2, ?3, ?4, ?5 WHERE NOT EXISTS(SELECT 1 FROM us.retired_canvases WHERE id = ?2)",
    )
    .bind(&token_hash)
    .bind(canvas_id)
    .bind(created_by)
    .bind(now)
    .bind(expires_at)
    .execute(pool)
    .await?;
    Ok((result.rows_affected() == 1).then_some(CanvasInvite {
        token,
        token_hash,
        expires_at,
    }))
}

/// Revokes an unused invite of `canvas_id`; false when there is none.
pub async fn revoke_canvas_invite(
    pool: &SqlitePool,
    canvas_id: &str,
    token_hash: &str,
) -> Result<bool, sqlx::Error> {
    let done = sqlx::query(
        "UPDATE canvas_invites SET revoked_at = ? WHERE token_hash = ? AND canvas_id = ? \
         AND used_by IS NULL AND revoked_at IS NULL",
    )
    .bind(now())
    .bind(token_hash)
    .bind(canvas_id)
    .execute(pool)
    .await?;
    Ok(done.rows_affected() == 1)
}

/// Spends `token` to make `user_id` a member of `canvas_id`. False, with
/// nothing written, unless the invite is for this canvas, unexpired, unused
/// and unrevoked, and whoever issued it may still use the canvas.
pub async fn accept_canvas_invite(
    pool: &SqlitePool,
    canvas_id: &str,
    token: &str,
    user_id: &str,
) -> Result<bool, sqlx::Error> {
    let now = now();
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let invited_by: Option<String> = sqlx::query_scalar(
        "UPDATE canvas_invites SET used_by = ?, used_at = ? WHERE token_hash = ? \
         AND canvas_id = ? AND used_by IS NULL AND revoked_at IS NULL AND expires_at > ? \
         AND NOT EXISTS(SELECT 1 FROM us.retired_canvases WHERE id = canvas_invites.canvas_id) \
         AND (canvas_id = ? OR EXISTS (SELECT 1 FROM canvas_members m \
         WHERE m.canvas_id = canvas_invites.canvas_id AND m.user_id = canvas_invites.created_by)) \
         RETURNING created_by",
    )
    .bind(user_id)
    .bind(now)
    .bind(invite_token_hash(token))
    .bind(canvas_id)
    .bind(now)
    .bind(DEFAULT_CANVAS_ID)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(invited_by) = invited_by else {
        return Ok(false);
    };
    sqlx::query(
        "INSERT OR IGNORE INTO canvas_members (canvas_id, user_id, role, added_by, added_at) \
         VALUES (?, ?, 'member', ?, ?)",
    )
    .bind(canvas_id)
    .bind(user_id)
    .bind(invited_by)
    .bind(now)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn an_accepted_invite_records_the_inviter() {
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name).to_string_lossy().into_owned();
        let database = crate::config::DatabaseConfig {
            path: path("saturn.db"),
            ..Default::default()
        };
        let pool = crate::db::user_store::open(&database, Some(&path("user.db")), "default")
            .await
            .unwrap();
        let invite = create_canvas_invite(&pool, DEFAULT_CANVAS_ID, "inviter")
            .await
            .unwrap()
            .unwrap();
        assert!(
            accept_canvas_invite(&pool, DEFAULT_CANVAS_ID, &invite.token, "joiner")
                .await
                .unwrap()
        );
        let members: Vec<(String, String)> =
            sqlx::query_as("SELECT user_id, added_by FROM canvas_members")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(members, [("joiner".to_string(), "inviter".to_string())]);
    }
}
