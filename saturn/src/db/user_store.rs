//! Host-level user store: one SQLite file shared by every canvas runtime on
//! the host, attached to each canvas connection as schema `us`.
//!
//! It holds what belongs to the person rather than to one canvas — login
//! (users, sessions), provider credentials (system keys, Codex OAuth,
//! custom providers and models), GitHub identity, and the skill/tool catalogs.
//! Those tables exist only in `us` once adopted, so the unqualified SQL in
//! `db::ops` resolves to them unchanged. A pool opened without a user store
//! (most unit tests) keeps every table in its one database.
//!
//! SQLite takes the write lock of every attached writable database on
//! `BEGIN IMMEDIATE`, so a canvas's immediate transactions briefly serialize
//! user-store writers on other canvases; `busy_timeout` absorbs the wait.

use crate::config::DatabaseConfig;
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions};
use sqlx::{ConnectOptions, Connection, Row, SqliteConnection, SqlitePool};
use std::time::Duration;

/// Schema name the user store is attached under.
pub const SCHEMA: &str = "us";

/// Highest user-store migration this binary applies. A store recording a
/// higher id was written by a newer binary and refuses to open.
pub const LATEST_USER_STORE_MIGRATION_ID: i64 = 6;

/// Prefix of a canvas table kept (renamed) after its rows were adopted.
pub const LEGACY_PREFIX: &str = "legacy_p2_";

/// A table that lives in the user store.
struct Moved {
    name: &'static str,
    /// Credential table: adopted only into an empty `us` table, so a second
    /// canvas never overwrites or mixes the host's existing credentials.
    empty_only: bool,
    /// Changes must reach other runtimes' in-memory caches (see
    /// [`generation`]).
    cached: bool,
}

const fn moved(name: &'static str, empty_only: bool, cached: bool) -> Moved {
    Moved {
        name,
        empty_only,
        cached,
    }
}

/// Parents before children (`custom_models` references `custom_providers`).
const MOVED: &[Moved] = &[
    // Merged by key: canvas rows reference user ids, and a dropped session
    // row would let its revoked cookie pass as a first sighting.
    moved("users", false, false),
    moved("sessions", false, false),
    moved("user_credentials", true, true),
    moved("codex_auth", true, true),
    moved("github_app", true, true),
    moved("github_installation", true, true),
    moved("github_pat", true, true),
    moved("github_connection", true, true),
    // Append-only; MIGRATION_6 installs its generation trigger.
    moved("retired_model_names", false, false),
    moved("custom_providers", false, true),
    moved("custom_models", false, true),
    moved("skills", false, false),
    moved("tool_packages", false, false),
    moved("tool_pins", false, false),
    moved("tool_pin_notices", false, false),
];

/// Names of every table that lives in the user store.
pub fn moved_tables() -> impl Iterator<Item = &'static str> {
    MOVED.iter().map(|t| t.name)
}

#[derive(Debug, thiserror::Error)]
pub enum UserStoreError {
    #[error(transparent)]
    Sqlx(#[from] sqlx::Error),
    #[error(transparent)]
    CanvasMigration(#[from] super::MigrationError),
    #[error(
        "user store schema {found} is newer than this binary supports ({max}); \
         upgrade Saturn before starting this canvas"
    )]
    SchemaTooNew { found: i64, max: i64 },
    #[error(
        "canvas database still has table(s) {0:?} that live in the user store; \
         they would shadow it, refusing to start"
    )]
    Shadowed(Vec<String>),
    #[error("user store adoption could not verify table `{table}` ({expected} rows expected, {found} found); canvas tables left untouched")]
    VerifyFailed {
        table: String,
        expected: i64,
        found: i64,
    },
    #[error("SATURN_CREDENTIALS__KEY/SESSION__SECRET does not match the shared user store")]
    KeyMismatch,
}

/// Fingerprints of the two secrets every runtime on one store must share.
/// Without this check a canvas started with other secrets would boot and
/// then fail to decrypt credentials or to accept the other canvases' logins.
#[derive(Clone)]
pub struct KeyTags {
    credentials: String,
    session: String,
}

impl KeyTags {
    pub fn new(credentials_key: &str, session_secret: &str) -> Self {
        fn tag(key: &str) -> String {
            use hmac::{Hmac, Mac};
            let mut mac = Hmac::<sha2::Sha256>::new_from_slice(key.as_bytes())
                .expect("HMAC accepts a key of any length");
            mac.update(b"saturn-user-store-key-verifier-v1");
            hex::encode(mac.finalize().into_bytes())
        }
        Self {
            credentials: tag(credentials_key),
            session: tag(session_secret),
        }
    }
}

/// Checks this runtime's secrets against the ones the store was first shared
/// under. The fingerprints are recorded only when the store path was given
/// explicitly (`record`), which is how a store comes to be shared; an install
/// that never did so has no row and is never checked.
pub async fn verify_keys(
    pool: &SqlitePool,
    tags: &KeyTags,
    record: bool,
) -> Result<(), UserStoreError> {
    if !is_attached(pool).await? {
        return Ok(());
    }
    let mut conn = pool.acquire().await?;
    verify_keys_on(&mut conn, "us.key_verifier", tags, record).await
}

async fn verify_keys_on(
    conn: &mut SqliteConnection,
    table: &str,
    tags: &KeyTags,
    record: bool,
) -> Result<(), UserStoreError> {
    use subtle::ConstantTimeEq;
    if record {
        sqlx::query(&format!(
            "INSERT OR IGNORE INTO {table} (id, credentials_tag, session_tag, created_at) \
             VALUES (1, ?, ?, ?)"
        ))
        .bind(&tags.credentials)
        .bind(&tags.session)
        .bind(chrono::Utc::now().timestamp())
        .execute(&mut *conn)
        .await?;
    }
    let stored: Option<(String, String)> = sqlx::query_as(&format!(
        "SELECT credentials_tag, session_tag FROM {table} WHERE id = 1"
    ))
    .fetch_optional(&mut *conn)
    .await?;
    let Some((credentials, session)) = stored else {
        return Ok(());
    };
    let same = credentials.as_bytes().ct_eq(tags.credentials.as_bytes())
        & session.as_bytes().ct_eq(tags.session.as_bytes());
    if bool::from(same) {
        Ok(())
    } else {
        Err(UserStoreError::KeyMismatch)
    }
}

/// Schema of a fresh user store. Mirrors the canvas head schema of each
/// moved table minus keys SQLite cannot enforce across databases
/// (`skills` -> `agents`) or that would reject adopting one table without
/// another (`github_*` -> `users`).
const MIGRATION_1: &str = r#"
CREATE TABLE users (
    id TEXT PRIMARY KEY,
    display_name TEXT NOT NULL UNIQUE,
    timezone TEXT,
    created_at INTEGER NOT NULL
);
CREATE TABLE sessions (
    nonce         TEXT PRIMARY KEY,
    identity      TEXT NOT NULL,
    issued_at     INTEGER NOT NULL,
    last_seen_at  INTEGER NOT NULL,
    revoked_at    INTEGER
);
CREATE INDEX idx_sessions_identity ON sessions (identity);
-- System-owned credentials: BYOK provider keys and web-search keys.
CREATE TABLE user_credentials (
    id TEXT PRIMARY KEY,
    owner_user_id TEXT NOT NULL,
    name TEXT NOT NULL,
    encrypted_value BLOB NOT NULL,
    created_at INTEGER NOT NULL,
    UNIQUE(owner_user_id, name)
);
CREATE TABLE claude_auth (
    id                INTEGER PRIMARY KEY CHECK (id = 1),
    encrypted_refresh BLOB NOT NULL,
    account_id        TEXT,
    plan              TEXT,
    expires_at        INTEGER NOT NULL,
    refresh_failed    INTEGER NOT NULL DEFAULT 0,
    generation        TEXT NOT NULL DEFAULT '',
    updated_at        INTEGER NOT NULL
);
CREATE TABLE codex_auth (
    id                INTEGER PRIMARY KEY CHECK (id = 1),
    encrypted_refresh BLOB NOT NULL,
    account_id        TEXT,
    plan              TEXT,
    expires_at        INTEGER NOT NULL,
    refresh_failed    INTEGER NOT NULL DEFAULT 0,
    generation        TEXT NOT NULL DEFAULT '',
    updated_at        INTEGER NOT NULL
);
CREATE TABLE custom_providers (
    id            TEXT PRIMARY KEY,
    display_name  TEXT NOT NULL,
    base_url      TEXT NOT NULL,
    wire_protocol TEXT NOT NULL DEFAULT 'openai',
    encrypted_key BLOB,
    created_at    INTEGER NOT NULL,
    managed_by    TEXT
);
CREATE TABLE custom_models (
    id            TEXT PRIMARY KEY,
    provider_id   TEXT NOT NULL,
    model_id      TEXT NOT NULL,
    display_label TEXT NOT NULL,
    tier_hint     TEXT,
    created_at    INTEGER NOT NULL,
    UNIQUE(provider_id, model_id),
    FOREIGN KEY (provider_id) REFERENCES custom_providers(id) ON DELETE CASCADE
);
CREATE INDEX idx_custom_models_provider_id ON custom_models(provider_id);
CREATE TABLE github_app (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    app_id INTEGER NOT NULL,
    slug TEXT NOT NULL,
    client_id TEXT,
    enc_private_key BLOB NOT NULL,
    enc_client_secret BLOB,
    enc_webhook_secret BLOB,
    source TEXT,
    owner_login TEXT,
    connected_by_user_id TEXT,
    created_at INTEGER NOT NULL
);
CREATE TABLE github_installation (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    installation_id INTEGER NOT NULL,
    account_login TEXT NOT NULL,
    account_type TEXT,
    app_slug TEXT NOT NULL,
    bot_login TEXT NOT NULL,
    bot_user_id INTEGER,
    repository_selection TEXT,
    connected_by_user_id TEXT,
    created_at INTEGER NOT NULL
);
CREATE TABLE github_pat (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    enc_token BLOB NOT NULL,
    login TEXT NOT NULL,
    user_id INTEGER,
    active INTEGER NOT NULL DEFAULT 1,
    connected_by_user_id TEXT,
    created_at INTEGER NOT NULL
);
CREATE TABLE github_connection (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    access_token TEXT NOT NULL,
    scopes TEXT NOT NULL,
    github_login TEXT NOT NULL,
    github_name TEXT,
    github_email TEXT,
    connected_by_user_id TEXT,
    created_at INTEGER NOT NULL
);
-- Global skills catalog: `name` is unique across every canvas on the host.
CREATE TABLE skills (
    name TEXT PRIMARY KEY,
    description TEXT NOT NULL,
    when_to_use TEXT,
    argument_hint TEXT,
    allowed_tools_json TEXT,
    source_dir TEXT NOT NULL,
    disable_model_invocation INTEGER NOT NULL DEFAULT 0,
    user_invocable INTEGER NOT NULL DEFAULT 1,
    model TEXT,
    effort TEXT,
    created_by_agent_id TEXT,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    last_used_at INTEGER,
    created_by_canvas TEXT
);
CREATE INDEX idx_skills_updated_at ON skills(updated_at);
CREATE INDEX idx_skills_created_by ON skills(created_by_agent_id);
-- One row per (canvas, table) once that canvas's copy was adopted; gates
-- recovery from a kept legacy table so a later delete is never undone.
CREATE TABLE adopted_tables (
    canvas_id  TEXT NOT NULL,
    table_name TEXT NOT NULL,
    adopted_at INTEGER NOT NULL,
    PRIMARY KEY (canvas_id, table_name)
);
-- Cross-runtime single-flight for rotating OAuth refresh tokens.
CREATE TABLE refresh_leases (
    name       TEXT PRIMARY KEY,
    holder     TEXT NOT NULL,
    expires_at INTEGER NOT NULL
);
-- Bumped by trigger on every credential/provider/GitHub write; runtimes
-- compare it to refresh the in-memory state they derive from those tables.
CREATE TABLE store_generation (
    id  INTEGER PRIMARY KEY CHECK (id = 1),
    gen INTEGER NOT NULL
);
INSERT INTO store_generation (id, gen) VALUES (1, 0);
"#;

/// Canvas registry, membership and the shared-key check. These exist only in
/// the store, so nothing is adopted from a canvas database.
const MIGRATION_2: &str = r#"
CREATE TABLE canvases (
    id         TEXT PRIMARY KEY,
    name       TEXT NOT NULL,
    -- Port slot handed to the canvas's processes; the default canvas is 0.
    ordinal    INTEGER NOT NULL UNIQUE,
    access     TEXT NOT NULL CHECK (access IN ('open','members')),
    created_by TEXT,
    created_at INTEGER NOT NULL
);
INSERT INTO canvases VALUES ('default', 'Default', 0, 'open', NULL, strftime('%s','now'));
CREATE TABLE canvas_members (
    canvas_id TEXT NOT NULL,
    user_id   TEXT NOT NULL,
    role      TEXT NOT NULL CHECK (role IN ('owner','member')),
    added_by  TEXT,
    added_at  INTEGER NOT NULL,
    PRIMARY KEY (canvas_id, user_id)
);
CREATE INDEX idx_canvas_members_user ON canvas_members(user_id);
CREATE TABLE canvas_invites (
    -- sha256 hex of the token; the token itself is never stored.
    token_hash TEXT PRIMARY KEY,
    canvas_id  TEXT NOT NULL,
    created_by TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    expires_at INTEGER NOT NULL,
    used_by    TEXT,
    used_at    INTEGER,
    revoked_at INTEGER
);
CREATE TABLE key_verifier (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    credentials_tag TEXT NOT NULL,
    session_tag     TEXT NOT NULL,
    created_at      INTEGER NOT NULL
);
"#;

// The tombstone outlives the data move and prevents reuse of the old ID.
// The port slot is retired too: a handshake in flight from the old runtime
// must never connect to a different canvas after admission.
const MIGRATION_3: &str = r#"
CREATE TABLE retired_canvases (
    id             TEXT PRIMARY KEY NOT NULL CHECK (id != 'default'),
    ordinal        INTEGER NOT NULL UNIQUE CHECK (ordinal > 0),
    retired_at     INTEGER NOT NULL,
    retired_by     TEXT NOT NULL,
    quarantined_at INTEGER
);
CREATE INDEX retired_canvas_pending ON retired_canvases(retired_at, id)
    WHERE quarantined_at IS NULL;
"#;

// Immutable acknowledgment for an exact create or lost-response retry.
// Retiring the created canvas does not release its request key.
const MIGRATION_4: &str = r#"
DROP INDEX retired_canvas_pending;
CREATE INDEX retired_canvas_pending ON retired_canvases(id)
    WHERE quarantined_at IS NULL;
CREATE TABLE canvas_import_receipts (
    creator_id TEXT NOT NULL,
    request_key TEXT NOT NULL,
    archive_sha256 TEXT NOT NULL,
    requested_name TEXT NOT NULL,
    canvas_id TEXT NOT NULL UNIQUE,
    PRIMARY KEY (creator_id, request_key)
);
"#;

const MIGRATION_5: &str = r#"
CREATE TABLE tool_packages (
    name TEXT NOT NULL PRIMARY KEY,
    revision TEXT NOT NULL UNIQUE,
    description TEXT NOT NULL,
    input_schema TEXT NOT NULL,
    requirements TEXT NOT NULL,
    forked_from TEXT,
    fork_revision TEXT,
    idle_since INTEGER NOT NULL,
    protected_until INTEGER NOT NULL DEFAULT 0,
    archive BLOB
);
CREATE TABLE tool_pins (
    canvas TEXT NOT NULL,
    agent TEXT NOT NULL,
    revision TEXT NOT NULL REFERENCES tool_packages(revision),
    PRIMARY KEY (canvas,agent,revision)
);
CREATE INDEX tool_pins_revision ON tool_pins(revision);
CREATE TRIGGER tool_last_detach AFTER DELETE ON tool_pins
WHEN NOT EXISTS (SELECT 1 FROM tool_pins WHERE revision=OLD.revision)
BEGIN
    UPDATE tool_packages SET idle_since=MAX(idle_since,unixepoch()) WHERE revision=OLD.revision;
END;
-- Only loadout metadata is queued here; recommendations and call data stay local.
CREATE TABLE tool_pin_notices (
    seq INTEGER PRIMARY KEY,
    id TEXT NOT NULL UNIQUE,
    canvas TEXT NOT NULL,
    agent TEXT NOT NULL,
    body TEXT NOT NULL CHECK(length(CAST(body AS BLOB)) BETWEEN 1 AND 200),
    created_at INTEGER NOT NULL
);
CREATE INDEX tool_pin_notices_canvas ON tool_pin_notices(canvas,seq);
CREATE TRIGGER tool_retired_canvas AFTER DELETE ON canvases
BEGIN
    DELETE FROM tool_pins WHERE canvas=OLD.id;
    DELETE FROM tool_pin_notices WHERE canvas=OLD.id;
END;
CREATE TRIGGER tool_pin_retired BEFORE INSERT ON tool_pins
WHEN EXISTS (SELECT 1 FROM retired_canvases WHERE id=NEW.canvas)
BEGIN SELECT RAISE(ABORT,'canvas is retired'); END;
"#;

const MIGRATION_6: &str = r#"
CREATE TABLE retired_model_names (name TEXT PRIMARY KEY NOT NULL);
CREATE TRIGGER gen_retired_model_names_ai AFTER INSERT ON retired_model_names BEGIN
    UPDATE store_generation SET gen = gen + 1 WHERE id = 1;
END;
INSERT OR IGNORE INTO retired_model_names (name)
    SELECT p.wire_protocol || '::' || m.model_id FROM custom_providers p
    JOIN custom_models m ON p.id=m.provider_id WHERE p.managed_by='claude';
DROP TABLE IF EXISTS claude_auth;
DELETE FROM custom_providers WHERE managed_by = 'claude';
DELETE FROM refresh_leases WHERE name = 'claude';
DELETE FROM adopted_tables WHERE table_name = 'claude_auth';
"#;

fn generation_triggers() -> String {
    let mut sql = String::new();
    for table in MOVED.iter().filter(|t| t.cached) {
        for (suffix, event) in [("ai", "INSERT"), ("au", "UPDATE"), ("ad", "DELETE")] {
            sql.push_str(&format!(
                "CREATE TRIGGER gen_{name}_{suffix} AFTER {event} ON {name} BEGIN \
                 UPDATE store_generation SET gen = gen + 1 WHERE id = 1; END;\n",
                name = table.name,
            ));
        }
    }
    sql
}

fn store_options(path: &str, busy_timeout: Duration) -> SqliteConnectOptions {
    SqliteConnectOptions::new()
        .filename(path)
        .create_if_missing(true)
        .journal_mode(SqliteJournalMode::Wal)
        .foreign_keys(true)
        .busy_timeout(busy_timeout)
}

/// Creates the store if missing and brings its schema to head. Safe to race
/// from several runtimes: the ladder runs under the store's write lock.
pub async fn migrate_store(path: &str, busy_timeout: Duration) -> Result<(), UserStoreError> {
    if let Some(parent) = std::path::Path::new(path).parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent).map_err(sqlx::Error::Io)?;
        }
    }
    let mut conn = store_options(path, busy_timeout).connect().await?;
    let result = migrate_store_on(&mut conn).await;
    let _ = conn.close().await;
    result
}

async fn migrate_store_on(conn: &mut SqliteConnection) -> Result<(), UserStoreError> {
    let mut tx = conn.begin_with("BEGIN IMMEDIATE").await?;
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS schema_migrations \
         (id INTEGER PRIMARY KEY, applied_at INTEGER NOT NULL)",
    )
    .execute(&mut *tx)
    .await?;
    let found: i64 = sqlx::query_scalar("SELECT COALESCE(MAX(id), 0) FROM schema_migrations")
        .fetch_one(&mut *tx)
        .await?;
    if found > LATEST_USER_STORE_MIGRATION_ID {
        return Err(UserStoreError::SchemaTooNew {
            found,
            max: LATEST_USER_STORE_MIGRATION_ID,
        });
    }
    if found < 1 {
        sqlx::raw_sql(MIGRATION_1).execute(&mut *tx).await?;
        sqlx::raw_sql(&generation_triggers())
            .execute(&mut *tx)
            .await?;
        sqlx::query("INSERT INTO schema_migrations (id, applied_at) VALUES (1, ?)")
            .bind(chrono::Utc::now().timestamp())
            .execute(&mut *tx)
            .await?;
    }
    if found < 2 {
        sqlx::raw_sql(MIGRATION_2).execute(&mut *tx).await?;
        sqlx::query("INSERT INTO schema_migrations (id, applied_at) VALUES (2, ?)")
            .bind(chrono::Utc::now().timestamp())
            .execute(&mut *tx)
            .await?;
    }
    if found < 3 {
        sqlx::raw_sql(MIGRATION_3).execute(&mut *tx).await?;
        sqlx::query("INSERT INTO schema_migrations (id, applied_at) VALUES (3, ?)")
            .bind(chrono::Utc::now().timestamp())
            .execute(&mut *tx)
            .await?;
    }
    if found < 4 {
        sqlx::raw_sql(MIGRATION_4).execute(&mut *tx).await?;
        sqlx::query("INSERT INTO schema_migrations (id, applied_at) VALUES (4, ?)")
            .bind(chrono::Utc::now().timestamp())
            .execute(&mut *tx)
            .await?;
    }
    if found < 5 {
        sqlx::raw_sql(MIGRATION_5).execute(&mut *tx).await?;
        sqlx::query("INSERT INTO schema_migrations VALUES (5,unixepoch())")
            .execute(&mut *tx)
            .await?;
    }
    if found < 6 {
        sqlx::raw_sql(MIGRATION_6).execute(&mut *tx).await?;
        sqlx::query("INSERT INTO schema_migrations VALUES (6,unixepoch())")
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    Ok(())
}

async fn attach(conn: &mut SqliteConnection, store: &str) -> Result<(), sqlx::Error> {
    sqlx::query("ATTACH DATABASE ? AS us")
        .bind(store)
        .execute(conn)
        .await?;
    Ok(())
}

async fn main_table_exists(conn: &mut SqliteConnection, name: &str) -> Result<bool, sqlx::Error> {
    let n: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM main.sqlite_master WHERE type = 'table' AND name = ?",
    )
    .bind(name)
    .fetch_one(conn)
    .await?;
    Ok(n > 0)
}

async fn columns(
    conn: &mut SqliteConnection,
    schema: &str,
    table: &str,
) -> Result<Vec<String>, sqlx::Error> {
    // Both identifiers are compile-time constants or derived from them.
    let rows = sqlx::query(&format!("PRAGMA {schema}.table_info(\"{table}\")"))
        .fetch_all(conn)
        .await?;
    Ok(rows.iter().map(|r| r.get::<String, _>("name")).collect())
}

async fn count(conn: &mut SqliteConnection, qualified: &str) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar(&format!("SELECT COUNT(*) FROM {qualified}"))
        .fetch_one(conn)
        .await
}

/// A canvas table whose rows were copied into a previously empty `us` table.
struct Copied {
    table: &'static str,
    expected: i64,
}

/// Step 1: copy this canvas's moved tables into `us`, in one committed
/// transaction. Sources are the live canvas table, or — when the store has no
/// record of this canvas adopting it (a fresh or replaced store) — the legacy
/// table a previous adoption kept.
async fn copy_into_store(
    conn: &mut SqliteConnection,
    canvas_id: &str,
) -> Result<Vec<Copied>, UserStoreError> {
    let mut copied = Vec::new();
    let mut tx = conn.begin_with("BEGIN IMMEDIATE").await?;
    for table in MOVED {
        let name = table.name;
        let legacy = format!("{LEGACY_PREFIX}{name}");
        let live = main_table_exists(&mut tx, name).await?;
        let source = if live {
            Some(name.to_string())
        } else if main_table_exists(&mut tx, &legacy).await? {
            let adopted: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM us.adopted_tables WHERE canvas_id = ? AND table_name = ?",
            )
            .bind(canvas_id)
            .bind(name)
            .fetch_one(&mut *tx)
            .await?;
            (adopted == 0).then_some(legacy)
        } else {
            None
        };
        let Some(source) = source else { continue };
        if !live
            && name == "custom_providers"
            && main_table_exists(&mut tx, "legacy_p2_recovery_names").await?
        {
            sqlx::query("INSERT OR IGNORE INTO us.retired_model_names SELECT name FROM main.legacy_p2_recovery_names")
                .execute(&mut *tx).await?;
        }

        let store_rows = count(&mut tx, &format!("us.\"{name}\"")).await?;
        if !(table.empty_only && store_rows > 0) {
            let store_cols = columns(&mut tx, SCHEMA, name).await?;
            let shared: Vec<String> = columns(&mut tx, "main", &source)
                .await?
                .into_iter()
                .filter(|c| store_cols.contains(c) && !(name == "tool_pin_notices" && c == "seq"))
                .collect();
            let select: Vec<String> = shared
                .iter()
                .map(|c| {
                    if name == "skills" && c == "created_by_canvas" {
                        "COALESCE(created_by_canvas, ?)".to_string()
                    } else {
                        format!("\"{c}\"")
                    }
                })
                .collect();
            let insert_cols: Vec<String> = shared.iter().map(|c| format!("\"{c}\"")).collect();
            // A user whose name another host user already has is added
            // afterwards under a free name; see `adopt_renamed_users`.
            let filter = if name == "tool_pin_notices" {
                // Preserve queue order but allocate fresh sequence numbers in
                // the shared store. Delivery uses the stable UUID, never seq.
                " AS src WHERE src.canvas=? AND EXISTS (SELECT 1 FROM main.agents a
                 WHERE a.id=src.agent AND a.ephemeral_parent_id IS NULL)
                 AND NOT EXISTS (SELECT 1 FROM us.retired_canvases r WHERE r.id=src.canvas)
                 ORDER BY src.seq"
            } else if name == "tool_pins" {
                // Never restore foreign canvas agents, collide a name with a
                // different revision, or revive a reclaimed package.
                " AS src WHERE src.canvas=? AND EXISTS (
                    SELECT 1 FROM main.agents a WHERE a.id=src.agent
                    AND a.status!='terminated' AND a.ephemeral_parent_id IS NULL
                 ) AND EXISTS (SELECT 1 FROM us.tool_packages p
                    WHERE p.revision=src.revision AND p.archive IS NOT NULL)"
            } else if name == "users" {
                " AS src WHERE NOT EXISTS (SELECT 1 FROM us.users u \
                 WHERE u.display_name = src.display_name COLLATE NOCASE AND u.id != src.id)"
            } else {
                ""
            };
            let sql = format!(
                "INSERT OR IGNORE INTO us.\"{name}\" ({}) SELECT {} FROM main.\"{source}\"{filter}",
                insert_cols.join(", "),
                select.join(", "),
            );
            let mut query = sqlx::query(&sql);
            if matches!(name, "tool_pins" | "tool_pin_notices")
                || (name == "skills" && shared.iter().any(|c| c == "created_by_canvas"))
            {
                query = query.bind(canvas_id);
            }
            query.execute(&mut *tx).await?;
            if name == "users" {
                adopt_renamed_users(&mut tx, &source, &insert_cols).await?;
            }
            if name == "sessions" {
                // A nonce both sides know: revoked on either stays revoked,
                // and the earlier issue time keeps the absolute expiry.
                sqlx::query(&format!(
                    "UPDATE us.sessions AS dst SET \
                       revoked_at = COALESCE(dst.revoked_at, src.revoked_at), \
                       issued_at = MIN(dst.issued_at, src.issued_at) \
                     FROM main.\"{source}\" AS src WHERE src.nonce = dst.nonce"
                ))
                .execute(&mut *tx)
                .await?;
            }
            if name == "skills" {
                // Pre-031 rows have no canvas column. Attribute only source
                // rows: a fresh or imported empty table owns no host skills.
                sqlx::query(&format!(
                    "UPDATE us.skills SET created_by_canvas = ? WHERE created_by_canvas IS NULL \
                     AND EXISTS (SELECT 1 FROM main.\"{source}\" src WHERE src.name = skills.name)"
                ))
                .bind(canvas_id)
                .execute(&mut *tx)
                .await?;
            }
            if store_rows == 0 && live && !matches!(name, "tool_pins" | "tool_pin_notices") {
                copied.push(Copied {
                    table: name,
                    expected: count(&mut tx, &format!("main.\"{source}\"")).await?,
                });
            }
        }
        sqlx::query(
            "INSERT OR REPLACE INTO us.adopted_tables (canvas_id, table_name, adopted_at) \
             VALUES (?, ?, ?)",
        )
        .bind(canvas_id)
        .bind(name)
        .bind(chrono::Utc::now().timestamp())
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(copied)
}

/// Adds the canvas users the plain copy held back: a different person (a
/// different id) whose name a host user already has. Each keeps its id, so
/// every canvas row that references it still resolves, and takes the first
/// free `name-2`, `name-3`, ... The host's user is left as it is.
async fn adopt_renamed_users(
    conn: &mut SqliteConnection,
    source: &str,
    insert_cols: &[String],
) -> Result<(), sqlx::Error> {
    let held_back: Vec<(String, String)> = sqlx::query_as(&format!(
        "SELECT id, display_name FROM main.\"{source}\" AS src \
         WHERE NOT EXISTS (SELECT 1 FROM us.users u WHERE u.id = src.id) ORDER BY rowid"
    ))
    .fetch_all(&mut *conn)
    .await?;
    let select: Vec<&str> = insert_cols
        .iter()
        .map(|c| {
            if c == "\"display_name\"" {
                "?"
            } else {
                c.as_str()
            }
        })
        .collect();
    let insert = format!(
        "INSERT INTO us.users ({}) SELECT {} FROM main.\"{source}\" WHERE id = ?",
        insert_cols.join(", "),
        select.join(", "),
    );
    for (id, display_name) in held_back {
        let mut suffix = 2u32;
        let free = loop {
            // Shorten the base, not the suffix, to stay within the name limit.
            let tail = format!("-{suffix}");
            let keep = crate::api::auth::MAX_DISPLAY_NAME_LEN.saturating_sub(tail.len());
            let base: String = display_name.chars().take(keep).collect();
            let candidate = format!("{base}{tail}");
            // Also clear of the canvas's own names, so a later row of this
            // loop is never pushed off the name it already had, and of its
            // agent titles, which share the namespace with user names.
            let taken: bool = sqlx::query_scalar(&format!(
                "SELECT EXISTS (SELECT 1 FROM us.users WHERE display_name = ?1 COLLATE NOCASE) \
                     OR EXISTS (SELECT 1 FROM main.\"{source}\" \
                                WHERE display_name = ?1 COLLATE NOCASE) \
                     OR EXISTS (SELECT 1 FROM main.agents \
                                WHERE title = ?1 COLLATE NOCASE AND status != 'terminated' \
                                  AND ephemeral_parent_id IS NULL)"
            ))
            .bind(&candidate)
            .fetch_one(&mut *conn)
            .await?;
            if !taken {
                break candidate;
            }
            suffix += 1;
        };
        sqlx::query(&insert)
            .bind(&free)
            .bind(&id)
            .execute(&mut *conn)
            .await?;
    }
    Ok(())
}

/// Step 2: verify, then rename each live canvas table to its legacy name so
/// unqualified SQL resolves to `us`. Nothing is dropped.
async fn retire_canvas_tables(
    conn: &mut SqliteConnection,
    copied: &[Copied],
) -> Result<(), UserStoreError> {
    let mut tx = conn.begin_with("BEGIN IMMEDIATE").await?;
    for c in copied {
        let found = count(&mut tx, &format!("us.\"{}\"", c.table)).await?;
        if found < c.expected {
            return Err(UserStoreError::VerifyFailed {
                table: c.table.to_string(),
                expected: c.expected,
                found,
            });
        }
    }
    let stamp = chrono::Utc::now().timestamp_millis();
    for table in MOVED {
        let name = table.name;
        if !main_table_exists(&mut tx, name).await? {
            continue;
        }
        let mut legacy = format!("{LEGACY_PREFIX}{name}");
        if main_table_exists(&mut tx, &legacy).await? {
            // An earlier adoption's copy is kept too (e.g. a pre-P2 bundle
            // imported over an already-adopted canvas).
            legacy = format!("{legacy}_{stamp}");
        }
        sqlx::query(&format!(
            "ALTER TABLE main.\"{name}\" RENAME TO \"{legacy}\""
        ))
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(())
}

/// Refuses a canvas database that still defines a user-store table: SQLite
/// resolves an unqualified name to `main` first, which would silently split
/// the data. (`schema_migrations` is each database's own ladder.)
async fn shadow_guard(conn: &mut SqliteConnection) -> Result<(), UserStoreError> {
    let shadowed: Vec<String> = sqlx::query_scalar(
        "SELECT m.name FROM main.sqlite_master m \
         JOIN us.sqlite_master u ON u.name = m.name AND u.type = 'table' \
         WHERE m.type IN ('table', 'view') AND m.name != 'schema_migrations' \
         ORDER BY m.name",
    )
    .fetch_all(conn)
    .await?;
    if shadowed.is_empty() {
        Ok(())
    } else {
        Err(UserStoreError::Shadowed(shadowed))
    }
}

/// Moves this canvas's user-level tables into the store. Idempotent and
/// crash-safe: the copy commits before any canvas table is renamed, and a
/// rerun after a crash between the two finishes the rename without copying
/// twice. Expects the canvas database at head schema.
pub async fn adopt(
    database: &DatabaseConfig,
    store: &str,
    canvas_id: &str,
) -> Result<(), UserStoreError> {
    let timeout = Duration::from_secs(database.busy_timeout_secs);
    let mut conn = store_options(&database.path, timeout).connect().await?;
    let result = adopt_on(&mut conn, store, canvas_id).await;
    let _ = conn.close().await;
    result
}

async fn adopt_on(
    conn: &mut SqliteConnection,
    store: &str,
    canvas_id: &str,
) -> Result<(), UserStoreError> {
    attach(conn, store).await?;
    let copied = copy_into_store(conn, canvas_id).await?;
    #[cfg(test)]
    if tests::CRASH_AFTER_COPY.with(|c| c.get()) {
        return Err(UserStoreError::Sqlx(sqlx::Error::Protocol(
            "simulated crash after copy".into(),
        )));
    }
    retire_canvas_tables(conn, &copied).await?;
    shadow_guard(conn).await
}

/// Pool over the canvas database with the user store attached on every
/// connection.
pub async fn create_attached_pool(
    database: &DatabaseConfig,
    store: &str,
) -> Result<SqlitePool, sqlx::Error> {
    let options = store_options(
        &database.path,
        Duration::from_secs(database.busy_timeout_secs),
    );
    let store = store.to_string();
    SqlitePoolOptions::new()
        .max_connections(database.max_connections)
        .after_connect(move |conn, _meta| {
            let store = store.clone();
            Box::pin(async move { attach(conn, &store).await })
        })
        .connect_with(options)
        .await
}

/// Boot sequence for a runtime's database: canvas ladder, then (when a user
/// store is configured) the store's ladder, adoption, and the attached pool.
pub async fn open(
    database: &DatabaseConfig,
    store: Option<&str>,
    canvas_id: &str,
) -> Result<SqlitePool, UserStoreError> {
    open_with_keys(database, store, canvas_id, None).await
}

/// [`open`], checking this runtime's secrets against the store (see
/// [`verify_keys`]; the flag is its `record`) before anything of this
/// canvas is adopted, so a runtime with the wrong secrets leaves the
/// store as it found it.
pub async fn open_with_keys(
    database: &DatabaseConfig,
    store: Option<&str>,
    canvas_id: &str,
    keys: Option<(&KeyTags, bool)>,
) -> Result<SqlitePool, UserStoreError> {
    let pool = super::create_pool(database).await?;
    super::run_migrations(&pool).await?;
    let Some(store) = store else {
        crate::tool_catalog::detach_inactive(&pool, canvas_id).await?;
        return Ok(pool);
    };
    pool.close().await;
    let timeout = Duration::from_secs(database.busy_timeout_secs);
    migrate_store(store, timeout).await?;
    if let Some((tags, record)) = keys {
        let mut conn = store_options(store, timeout).connect().await?;
        let result = verify_keys_on(&mut conn, "key_verifier", tags, record).await;
        let _ = conn.close().await;
        result?;
    }
    adopt(database, store, canvas_id).await?;
    let pool = create_attached_pool(database, store).await?;
    crate::tool_catalog::detach_inactive(&pool, canvas_id).await?;
    Ok(pool)
}

/// Whether this connection (or the pool's connections) has a user store.
pub async fn is_attached<'e>(
    executor: impl sqlx::Executor<'e, Database = sqlx::Sqlite>,
) -> Result<bool, sqlx::Error> {
    let rows = sqlx::query("PRAGMA database_list")
        .fetch_all(executor)
        .await?;
    Ok(rows.iter().any(|r| r.get::<String, _>("name") == SCHEMA))
}

/// Current store generation; changes whenever any runtime writes a cached
/// table (provider keys, OAuth, custom providers/models, GitHub).
pub async fn generation(pool: &SqlitePool) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar("SELECT gen FROM us.store_generation WHERE id = 1")
        .fetch_one(pool)
        .await
}

/// Longest a crashed holder can block other runtimes; comfortably above the
/// issuer request timeouts a refresh spends while holding the lease.
const REFRESH_LEASE_SECS: i64 = 120;

/// Exclusive right, across every runtime sharing the store, to spend a
/// rotating OAuth refresh token. Released on drop; a crashed holder's lease
/// expires on its own.
pub struct RefreshLease {
    held: Option<(SqlitePool, &'static str, String)>,
}

impl RefreshLease {
    pub async fn release(mut self) {
        if let Some((pool, name, holder)) = self.held.take() {
            release_lease(&pool, name, &holder).await;
        }
    }
}

impl Drop for RefreshLease {
    fn drop(&mut self) {
        if let Some((pool, name, holder)) = self.held.take() {
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move { release_lease(&pool, name, &holder).await });
            }
        }
    }
}

async fn release_lease(pool: &SqlitePool, name: &str, holder: &str) {
    let released = sqlx::query("DELETE FROM us.refresh_leases WHERE name = ? AND holder = ?")
        .bind(name)
        .bind(holder)
        .execute(pool)
        .await;
    if let Err(error) = released {
        tracing::warn!(error = %error, name, "refresh lease release failed; it will expire");
    }
}

/// Takes the refresh lease `name`, or `None` while another runtime holds it.
/// The caller must re-read the stored token after acquiring: the previous
/// holder may just have rotated it. Without a user store there is only this
/// process, whose own locks already serialize refreshes.
pub async fn acquire_refresh_lease(
    pool: &SqlitePool,
    name: &'static str,
) -> Result<Option<RefreshLease>, sqlx::Error> {
    if !is_attached(pool).await? {
        return Ok(Some(RefreshLease { held: None }));
    }
    let holder = uuid::Uuid::new_v4().to_string();
    let now = chrono::Utc::now().timestamp();
    let taken = sqlx::query(
        "INSERT INTO us.refresh_leases (name, holder, expires_at) VALUES (?, ?, ?) \
         ON CONFLICT(name) DO UPDATE SET holder = excluded.holder, \
             expires_at = excluded.expires_at \
         WHERE refresh_leases.expires_at <= ?",
    )
    .bind(name)
    .bind(&holder)
    .bind(now + REFRESH_LEASE_SECS)
    .bind(now)
    .execute(pool)
    .await?
    .rows_affected();
    Ok((taken == 1).then(|| RefreshLease {
        held: Some((pool.clone(), name, holder)),
    }))
}

#[cfg(test)]
pub(crate) mod tests;
