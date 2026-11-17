//! Canvas registry in the host-level user store: which canvases exist on
//! this host and who belongs to each.

use rand::Rng;
use sqlx::SqlitePool;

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

/// Whether `user_id` may act on `canvas_id`. A canvas that is open, or that
/// the registry does not know, admits everyone.
pub async fn may_use_canvas(
    pool: &SqlitePool,
    canvas_id: &str,
    user_id: &str,
) -> Result<bool, sqlx::Error> {
    let row: Option<(String, Option<String>)> = sqlx::query_as(
        "SELECT c.access, m.role FROM canvases c \
         LEFT JOIN canvas_members m ON m.canvas_id = c.id AND m.user_id = ? WHERE c.id = ?",
    )
    .bind(user_id)
    .bind(canvas_id)
    .fetch_optional(pool)
    .await?;
    Ok(match row {
        Some((access, role)) => access == "open" || role.is_some(),
        None => true,
    })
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
    let now = chrono::Utc::now().timestamp();
    let id = new_canvas_id();
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let (count, next): (i64, i64) =
        sqlx::query_as("SELECT COUNT(*), COALESCE(MAX(ordinal), 0) + 1 FROM canvases")
            .fetch_one(&mut *tx)
            .await?;
    if count >= MAX_CANVASES {
        return Err(CreateCanvasError::Limit);
    }
    sqlx::query(
        "INSERT INTO canvases (id, name, ordinal, access, created_by, created_at) \
         VALUES (?, ?, ?, 'members', ?, ?)",
    )
    .bind(&id)
    .bind(name)
    .bind(next)
    .bind(user_id)
    .bind(now)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "INSERT INTO canvas_members (canvas_id, user_id, role, added_by, added_at) \
         VALUES (?, ?, 'owner', ?, ?)",
    )
    .bind(&id)
    .bind(user_id)
    .bind(user_id)
    .bind(now)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Canvas {
        id,
        name: name.to_string(),
        role: Some("owner".to_string()),
        created_at: now,
    })
}
