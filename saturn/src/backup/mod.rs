//! Canvas export/import: back up/restore the runtime DB (+ visualizer
//! positions) as a `.tar.gz`. Export: `VACUUM INTO` snapshot, scrub plaintext
//! secrets (GitHub token row dropped, webhook tokens nulled); encrypted
//! secrets ride along inert. Import: validate (integrity + schema ceiling),
//! stage as `*.import`; [`apply_staged`] swaps it in at next boot — no live
//! pool hot-swap.

use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions};
use sqlx::SqlitePool;
use std::path::{Path, PathBuf};

/// Archive member names (top-level, no directory).
const RUNTIME_DB_MEMBER: &str = "saturn.db";
const VIZ_DB_MEMBER: &str = "viz.db";

#[derive(Debug, thiserror::Error)]
pub enum BackupError {
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),
    #[error("database error: {0}")]
    Sqlx(#[from] sqlx::Error),
    #[error("archive error: {0}")]
    Archive(String),
    #[error("archive is missing the required `{RUNTIME_DB_MEMBER}` member")]
    MissingRuntimeDb,
    #[error("uploaded database failed its integrity check")]
    IntegrityFailed,
    #[error("uploaded database is from a newer Saturn (schema v{found} > supported v{max})")]
    SchemaTooNew { found: i64, max: i64 },
    #[error("archive exceeds the maximum size ({cap} bytes)")]
    TooLarge { cap: u64 },
}

/// Build a `.tar.gz` containing a scrubbed snapshot of the runtime DB and, when
/// `viz_path` points at an existing file, the positions DB.
pub async fn export_bundle(
    pool: &SqlitePool,
    db_path: &str,
    viz_path: Option<&str>,
) -> Result<Vec<u8>, BackupError> {
    let work = TempDir::new_beside(db_path)?;

    // Snapshot to a copy, then scrub secrets there — never touch the live DB.
    let runtime_snapshot = work.path().join(RUNTIME_DB_MEMBER);
    vacuum_into(pool, &runtime_snapshot).await?;
    scrub_plaintext_secrets(&runtime_snapshot).await?;

    // Opaque snapshot if configured; read-only so we don't mutate viz's
    // journal mode or contend with its writes.
    let mut viz_snapshot: Option<PathBuf> = None;
    if let Some(viz) = viz_path {
        if Path::new(viz).exists() {
            let dest = work.path().join(VIZ_DB_MEMBER);
            vacuum_into_readonly(viz, &dest).await?;
            viz_snapshot = Some(dest);
        }
    }

    let mut members: Vec<(&Path, &str)> = vec![(&runtime_snapshot, RUNTIME_DB_MEMBER)];
    if let Some(ref v) = viz_snapshot {
        members.push((v, VIZ_DB_MEMBER));
    }
    pack_tar_gz(&members)
}

/// Validate an uploaded archive and stage its members for the next boot.
/// Returns `true` if a positions DB was staged; errors leave nothing staged.
pub async fn stage_import(
    archive_bytes: &[u8],
    db_path: &str,
    viz_path: Option<&str>,
    max_total_bytes: u64,
) -> Result<bool, BackupError> {
    let work = TempDir::new_beside(db_path)?;

    let (runtime_tmp, viz_tmp) = unpack_members(archive_bytes, work.path(), max_total_bytes)?;
    let runtime_tmp = runtime_tmp.ok_or(BackupError::MissingRuntimeDb)?;

    validate_runtime_db(&runtime_tmp).await?;
    // Scrub on the way IN as well as out: a bundle from an older build, or a
    // hand-edited one, would otherwise pre-arm private-host reach on the
    // importer's network without the importer ever approving it.
    scrub_imported_grants(&runtime_tmp).await?;
    if let Some(ref v) = viz_tmp {
        validate_integrity(v).await?;
    }

    // Atomic rename (same dir); apply_staged consumes the .import sibling at boot.
    std::fs::rename(&runtime_tmp, import_path(db_path))?;
    let mut staged_viz = false;
    if let (Some(v), Some(viz)) = (viz_tmp.as_ref(), viz_path) {
        std::fs::rename(v, import_path(viz))?;
        staged_viz = true;
    }
    Ok(staged_viz)
}

/// Drops private-host grants from an incoming bundle. Approvals are scoped to
/// the network of the human who gave them; on the importer's machine the same
/// address is a different host, and no one has approved it.
async fn scrub_imported_grants(staged: &Path) -> Result<(), BackupError> {
    let opts = SqliteConnectOptions::new()
        .filename(staged)
        .journal_mode(SqliteJournalMode::Delete)
        .create_if_missing(false);
    let conn = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(opts)
        .await?;
    // Pre-020 bundles have no such table; absence is success, not an error.
    let result = sqlx::query("DELETE FROM agent_host_grant")
        .execute(&conn)
        .await
        .map(|_| ())
        .or_else(|e| match &e {
            sqlx::Error::Database(db) if db.message().contains("no such table") => Ok(()),
            _ => Err(e),
        });
    conn.close().await;
    result?;
    Ok(())
}

/// Swap a staged `{path}.import` into place, if present. Call at boot *before*
/// opening the file. Removes the live DB and any journal sidecars first so the
/// imported file is loaded clean. Returns `true` if a swap happened.
pub fn apply_staged(path: &str) -> std::io::Result<bool> {
    let staged = import_path(path);
    if !Path::new(&staged).exists() {
        return Ok(false);
    }
    for suffix in ["", "-wal", "-shm", "-journal"] {
        let p = format!("{path}{suffix}");
        if Path::new(&p).exists() {
            std::fs::remove_file(&p)?;
        }
    }
    std::fs::rename(&staged, path)?;
    tracing::info!(path = %path, "applied staged canvas import");
    Ok(true)
}

fn import_path(path: &str) -> String {
    format!("{path}.import")
}

/// `VACUUM INTO` from the live pool: a consistent snapshot (WAL included) into
/// a fresh file with no sidecars. The destination must not already exist.
async fn vacuum_into(pool: &SqlitePool, dest: &Path) -> Result<(), BackupError> {
    sqlx::query(&vacuum_into_sql(dest)).execute(pool).await?;
    Ok(())
}

/// Snapshot a DB we don't own via a short-lived read-only connection — no
/// journal-mode mutation, no contention with the owning process.
async fn vacuum_into_readonly(src: &str, dest: &Path) -> Result<(), BackupError> {
    let opts = SqliteConnectOptions::new()
        .filename(src)
        .read_only(true)
        .create_if_missing(false);
    let conn = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(opts)
        .await?;
    let res = sqlx::query(&vacuum_into_sql(dest)).execute(&conn).await;
    conn.close().await;
    res?;
    Ok(())
}

/// `VACUUM INTO '<dest>'`. Path is server-controlled but quotes are doubled
/// defensively — `VACUUM INTO` takes a string literal, not a bind parameter.
fn vacuum_into_sql(dest: &Path) -> String {
    let escaped = dest.to_string_lossy().replace('\'', "''");
    format!("VACUUM INTO '{escaped}'")
}

/// Scrubs plaintext secrets from the snapshot (rollback journal mode, so no
/// `-wal` sidecar remains to fold back before packing).
///
/// Clears the GitHub OAuth token row and webhook tokens — stored in BOTH
/// `integrations.webhook_token` and the URL in `integrations.config` (`$.url`),
/// so both must be cleared. Can't reach secrets hand-authored into free-form
/// config; only encrypted `credentials` is safe for secrets.
async fn scrub_plaintext_secrets(snapshot: &Path) -> Result<(), BackupError> {
    let opts = SqliteConnectOptions::new()
        .filename(snapshot)
        .journal_mode(SqliteJournalMode::Delete)
        .create_if_missing(false);
    let conn = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(opts)
        .await?;
    let result = async {
        // Installation id ties the canvas to one GitHub App account —
        // meaningless elsewhere. Drop it (re-install is one click; no bearer
        // token lives here) along with the installation-scoped repo pool.
        sqlx::query("DELETE FROM github_installation")
            .execute(&conn)
            .await?;
        sqlx::query("DELETE FROM github_repo_pool")
            .execute(&conn)
            .await?;
        // Per-agent repo grants are likewise tied to the dropped installation.
        sqlx::query("DELETE FROM github_agent_repo")
            .execute(&conn)
            .await?;
        // Private-host grants are approvals for one human's own network. On
        // another machine the same address is a different host entirely, and
        // importing must not re-arm them without that human approving.
        sqlx::query("DELETE FROM agent_host_grant")
            .execute(&conn)
            .await?;
        // Encrypted App private key = full App control, tied to this
        // instance's credential key — drop; it re-provisions on next setup.
        sqlx::query("DELETE FROM github_app").execute(&conn).await?;
        // Encrypted PAT = the token owner's account access — drop likewise.
        sqlx::query("DELETE FROM github_pat").execute(&conn).await?;
        // Codex OAuth: the refresh token is the ChatGPT account, and the
        // access token rides the managed provider row's key. Both are tied to
        // this instance's credential key — drop the pair, re-login is a click.
        // Unpin first: a surviving `<wire>::<model>` pin whose row is gone
        // resolves to the adapter's BYOK slot and bills the restorer's own key.
        sqlx::query("DELETE FROM codex_auth").execute(&conn).await?;
        let orphaned: Vec<String> = sqlx::query_scalar(
            "SELECT p.wire_protocol || '::' || m.model_id FROM custom_models m \
             JOIN custom_providers p ON m.provider_id = p.id WHERE p.managed_by IS NOT NULL",
        )
        .fetch_all(&conn)
        .await?;
        let mut unpin = conn.acquire().await?;
        crate::db::unpin_models(&mut unpin, &orphaned).await?;
        drop(unpin);
        sqlx::query("DELETE FROM custom_providers WHERE managed_by IS NOT NULL")
            .execute(&conn)
            .await?;
        // Webhook tokens are URL-as-capability secrets: null the column AND
        // strip it from config.url, or the token leaks via config; row survives.
        sqlx::query("UPDATE integrations SET webhook_token = NULL WHERE webhook_token IS NOT NULL")
            .execute(&conn)
            .await?;
        sqlx::query(
            "UPDATE integrations SET config = json_remove(config, '$.url') WHERE kind = 'webhook'",
        )
        .execute(&conn)
        .await?;
        Ok::<_, sqlx::Error>(())
    }
    .await;
    conn.close().await;
    result?;
    Ok(())
}

/// Full validation of an uploaded runtime DB: integrity + schema-version
/// ceiling + presence of the core `agents` table.
async fn validate_runtime_db(path: &Path) -> Result<(), BackupError> {
    let conn = open_readonly(path).await?;
    let result = async {
        integrity_check(&conn).await?;
        // Missing schema_migrations (NULL→0) is fine; migrations run forward at boot.
        let found: i64 = sqlx::query_scalar("SELECT COALESCE(MAX(id), 0) FROM schema_migrations")
            .fetch_one(&conn)
            .await
            .unwrap_or(0);
        if found > crate::db::LATEST_MIGRATION_ID {
            return Err(BackupError::SchemaTooNew {
                found,
                max: crate::db::LATEST_MIGRATION_ID,
            });
        }
        // Sanity: a real runtime DB has the agents table.
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM agents")
            .fetch_one(&conn)
            .await
            .map_err(|_| BackupError::IntegrityFailed)?;
        Ok(())
    }
    .await;
    conn.close().await;
    result
}

/// Integrity check only (used for the opaque positions DB).
async fn validate_integrity(path: &Path) -> Result<(), BackupError> {
    let conn = open_readonly(path).await?;
    let result = integrity_check(&conn).await;
    conn.close().await;
    result
}

async fn open_readonly(path: &Path) -> Result<SqlitePool, BackupError> {
    let opts = SqliteConnectOptions::new()
        .filename(path)
        .read_only(true)
        .create_if_missing(false);
    Ok(SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(opts)
        .await?)
}

async fn integrity_check(conn: &SqlitePool) -> Result<(), BackupError> {
    let row: String = sqlx::query_scalar("PRAGMA integrity_check")
        .fetch_one(conn)
        .await
        .map_err(|_| BackupError::IntegrityFailed)?;
    if row != "ok" {
        return Err(BackupError::IntegrityFailed);
    }
    Ok(())
}

fn pack_tar_gz(members: &[(&Path, &str)]) -> Result<Vec<u8>, BackupError> {
    use flate2::write::GzEncoder;
    use flate2::Compression;

    let mut buf = Vec::new();
    {
        let encoder = GzEncoder::new(&mut buf, Compression::default());
        let mut tarball = tar::Builder::new(encoder);
        for (path, name) in members {
            tarball
                .append_path_with_name(path, name)
                .map_err(|e| BackupError::Archive(e.to_string()))?;
        }
        tarball
            .into_inner()
            .and_then(|enc| enc.finish())
            .map_err(|e| BackupError::Archive(e.to_string()))?;
    }
    Ok(buf)
}

/// Extract only the known members into `dest_dir`, enforcing a streaming
/// decompressed-size budget. Returns `(runtime_db, viz_db)` paths. Rejects
/// traversal and non-file entries; ignores unknown members.
fn unpack_members(
    archive_bytes: &[u8],
    dest_dir: &Path,
    max_total_bytes: u64,
) -> Result<(Option<PathBuf>, Option<PathBuf>), BackupError> {
    use flate2::read::GzDecoder;
    use std::io::Read;

    let decoder = GzDecoder::new(archive_bytes);
    let mut archive = tar::Archive::new(decoder);
    let entries = archive
        .entries()
        .map_err(|e| BackupError::Archive(e.to_string()))?;

    let mut runtime_db = None;
    let mut viz_db = None;
    let mut total: u64 = 0;

    for entry in entries {
        let mut entry = entry.map_err(|e| BackupError::Archive(e.to_string()))?;
        if !entry.header().entry_type().is_file() {
            continue;
        }
        let path = entry
            .path()
            .map_err(|e| BackupError::Archive(e.to_string()))?
            .into_owned();
        // Match on the exact top-level member name; ignore anything else.
        let name = match path.to_str() {
            Some(RUNTIME_DB_MEMBER) => RUNTIME_DB_MEMBER,
            Some(VIZ_DB_MEMBER) => VIZ_DB_MEMBER,
            _ => continue,
        };

        // Streaming budget so a gzip bomb can't OOM before the cap trips.
        let remaining = max_total_bytes.saturating_sub(total);
        let mut buf = Vec::new();
        entry
            .by_ref()
            .take(remaining.saturating_add(1))
            .read_to_end(&mut buf)?;
        total = total.saturating_add(buf.len() as u64);
        if total > max_total_bytes {
            return Err(BackupError::TooLarge {
                cap: max_total_bytes,
            });
        }

        let dest = dest_dir.join(name);
        std::fs::write(&dest, &buf)?;
        if name == RUNTIME_DB_MEMBER {
            runtime_db = Some(dest);
        } else {
            viz_db = Some(dest);
        }
    }

    Ok((runtime_db, viz_db))
}

/// Scratch dir beside the runtime DB (same filesystem, so the stage rename is
/// atomic); removed on drop. Not `/tmp` — stays on the data volume.
struct TempDir(PathBuf);

impl TempDir {
    fn new_beside(db_path: &str) -> std::io::Result<Self> {
        let parent = Path::new(db_path)
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."));
        let dir = parent.join(format!(".canvas-backup-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir)?;
        Ok(Self(dir))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::DatabaseConfig;

    /// Build a populated runtime DB at `path` (migrations + a github row + a
    /// webhook integration + an agent), returning its pool.
    async fn seed_runtime_db(path: &str) -> SqlitePool {
        let cfg = DatabaseConfig {
            path: path.to_string(),
            ..Default::default()
        };
        let pool = crate::create_pool(&cfg).await.unwrap();
        crate::run_migrations(&pool).await.unwrap();
        crate::db::ensure_system_user(&pool).await.unwrap();
        crate::db::save_github_installation(
            &pool,
            42,
            "octocat",
            Some("User"),
            "saturn-app",
            "saturn-app[bot]",
            Some(99887766),
            Some("selected"),
            None,
        )
        .await
        .unwrap();
        // GitHub App reg carries an opaque encrypted key; must be scrubbed on export.
        crate::db::save_github_app(
            &pool,
            4082501,
            "saturn-app",
            None,
            b"enc-private-key-blob",
            None,
            None,
            Some("manifest"),
            Some("octocat"),
            None,
        )
        .await
        .unwrap();
        // Encrypted PAT must likewise never leave the instance in a backup.
        crate::db::save_github_pat(&pool, b"enc-pat-blob", "octocat", Some(7), None)
            .await
            .unwrap();
        // Codex OAuth pair (managed provider row + refresh token) and one
        // user-registered provider, which must survive the scrub.
        let key = crate::credentials::CredentialKey::from_secret(&"k".repeat(32));
        crate::db::save_managed_provider_login(
            &pool,
            &key,
            "codex",
            "Codex",
            "https://chatgpt.com/backend-api/codex/",
            "openai_resp",
            "access-token",
            Some(&["gpt-5.5".to_string()]),
            true,
            crate::db::CodexRefresh {
                token: "refresh-token",
                account_id: Some("acct-1"),
                plan: Some("plus"),
                expires_at: 0,
                expect_generation: None,
            },
        )
        .await
        .unwrap();
        crate::db::insert_custom_provider(
            &pool,
            &key,
            "mine",
            "https://api.example.com/v1/",
            "openai",
            Some("sk-test"),
        )
        .await
        .unwrap();
        let worker =
            crate::db::create_agent(&pool, "Worker", None, None, None, None, None, None, false)
                .await
                .unwrap();
        // Pinned to the managed model: the scrub drops that row, so the pin
        // must go with it or the restored canvas dispatches it on a BYOK key.
        sqlx::query("UPDATE agents SET model = ? WHERE id = ?")
            .bind("openai_resp::gpt-5.5")
            .bind(&worker.id)
            .execute(&pool)
            .await
            .unwrap();
        // Private-host approval: valid on the author's LAN, meaningless — and
        // unapproved — anywhere the bundle is imported.
        crate::db::add_agent_host_grant(
            &pool,
            &worker.id,
            "nas.internal",
            &["10.1.2.3".to_string()],
        )
        .await
        .unwrap();
        // Webhook integration: plaintext token lives in both column and config URL.
        sqlx::query(
            "INSERT INTO integrations \
             (id, kind, node_type, title, config, created_by_kind, created_by_id, webhook_token, created_at, updated_at) \
             VALUES ('int1', 'webhook', 'webhook', 'hook', \
             '{\"kind\":\"webhook\",\"context_prefix\":\"hook\",\"url\":\"/webhooks/whsec_plaintext\"}', \
             'user', 'u1', 'whsec_plaintext', 0, 0)",
        )
        .execute(&pool)
        .await
        .unwrap();
        pool
    }

    #[tokio::test]
    async fn export_scrubs_plaintext_secrets_and_keeps_data() {
        let tmp = tempfile::TempDir::new().unwrap();
        let db = tmp.path().join("saturn.db");
        let db_str = db.to_str().unwrap();
        let pool = seed_runtime_db(db_str).await;

        let bytes = export_bundle(&pool, db_str, None).await.unwrap();
        assert!(!bytes.is_empty());

        let out = tempfile::TempDir::new().unwrap();
        let (runtime, viz) = unpack_members(&bytes, out.path(), 64 * 1024 * 1024).unwrap();
        assert!(viz.is_none(), "no viz_path configured → no viz member");
        let snap = open_readonly(&runtime.unwrap()).await.unwrap();

        integrity_check(&snap).await.unwrap();
        let agents: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM agents")
            .fetch_one(&snap)
            .await
            .unwrap();
        assert_eq!(agents, 1);

        let gh: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM github_installation")
            .fetch_one(&snap)
            .await
            .unwrap();
        assert_eq!(gh, 0, "github_installation must be scrubbed");
        let app: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM github_app")
            .fetch_one(&snap)
            .await
            .unwrap();
        assert_eq!(app, 0, "github_app registration must be scrubbed");
        let pat: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM github_pat")
            .fetch_one(&snap)
            .await
            .unwrap();
        assert_eq!(pat, 0, "github_pat must be scrubbed");
        let codex: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM codex_auth")
            .fetch_one(&snap)
            .await
            .unwrap();
        assert_eq!(codex, 0, "codex refresh token must be scrubbed");
        let managed: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM custom_providers WHERE managed_by IS NOT NULL",
        )
        .fetch_one(&snap)
        .await
        .unwrap();
        assert_eq!(managed, 0, "codex access token rides this row — scrub it");
        let user_owned: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM custom_providers WHERE managed_by IS NULL")
                .fetch_one(&snap)
                .await
                .unwrap();
        assert_eq!(user_owned, 1, "user-registered providers must survive");
        let still_pinned: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM agents WHERE model = 'openai_resp::gpt-5.5'")
                .fetch_one(&snap)
                .await
                .unwrap();
        assert_eq!(still_pinned, 0, "the scrubbed model must not stay pinned");
        let host_grants: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM agent_host_grant")
            .fetch_one(&snap)
            .await
            .unwrap();
        assert_eq!(
            host_grants, 0,
            "private-host grants must be scrubbed — importing must not re-arm \
             network approvals the importer never gave"
        );
        let live_tokens: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM integrations WHERE webhook_token IS NOT NULL")
                .fetch_one(&snap)
                .await
                .unwrap();
        assert_eq!(live_tokens, 0, "webhook tokens must be nulled");
        // Token must not survive in config.url either — regression for the
        // column-only-scrub leak.
        let leaked: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM integrations WHERE config LIKE '%whsec_plaintext%'",
        )
        .fetch_one(&snap)
        .await
        .unwrap();
        assert_eq!(
            leaked, 0,
            "webhook token must not leak via integrations.config"
        );
        let ints: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM integrations")
            .fetch_one(&snap)
            .await
            .unwrap();
        assert_eq!(ints, 1);
        let prefix: Option<String> =
            sqlx::query_scalar("SELECT json_extract(config, '$.context_prefix') FROM integrations")
                .fetch_one(&snap)
                .await
                .unwrap();
        assert_eq!(
            prefix.as_deref(),
            Some("hook"),
            "non-secret config preserved"
        );
        snap.close().await;
    }

    #[tokio::test]
    async fn export_includes_viz_when_configured() {
        let tmp = tempfile::TempDir::new().unwrap();
        let db = tmp.path().join("saturn.db");
        let db_str = db.to_str().unwrap();
        let pool = seed_runtime_db(db_str).await;

        // Minimal positions DB, as saturn-app-server would create it.
        let viz = tmp.path().join("viz.db");
        let viz_str = viz.to_str().unwrap();
        let viz_pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(
                SqliteConnectOptions::new()
                    .filename(&viz)
                    .create_if_missing(true),
            )
            .await
            .unwrap();
        sqlx::query(
            "CREATE TABLE positions (canvas_id TEXT, node_id TEXT, x REAL, y REAL, \
             PRIMARY KEY (canvas_id, node_id))",
        )
        .execute(&viz_pool)
        .await
        .unwrap();
        sqlx::query("INSERT INTO positions VALUES ('default', 'n1', 1.0, 2.0)")
            .execute(&viz_pool)
            .await
            .unwrap();
        viz_pool.close().await;

        let bytes = export_bundle(&pool, db_str, Some(viz_str)).await.unwrap();
        let out = tempfile::TempDir::new().unwrap();
        let (_runtime, viz_member) = unpack_members(&bytes, out.path(), 64 * 1024 * 1024).unwrap();
        let viz_snap = open_readonly(&viz_member.expect("viz member present"))
            .await
            .unwrap();
        let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM positions")
            .fetch_one(&viz_snap)
            .await
            .unwrap();
        assert_eq!(n, 1);
        viz_snap.close().await;
    }

    #[tokio::test]
    async fn export_import_round_trip_via_stage_and_apply() {
        let tmp = tempfile::TempDir::new().unwrap();
        let db = tmp.path().join("saturn.db");
        let db_str = db.to_str().unwrap();
        let pool = seed_runtime_db(db_str).await;
        let bytes = export_bundle(&pool, db_str, None).await.unwrap();
        pool.close().await;

        let dest_dir = tempfile::TempDir::new().unwrap();
        let dest = dest_dir.path().join("saturn.db");
        let dest_str = dest.to_str().unwrap();
        let staged_viz = stage_import(&bytes, dest_str, None, 64 * 1024 * 1024)
            .await
            .unwrap();
        assert!(!staged_viz);
        assert!(Path::new(&import_path(dest_str)).exists());
        assert!(!dest.exists(), "live DB not touched until apply");

        let applied = apply_staged(dest_str).unwrap();
        assert!(applied);
        assert!(dest.exists());
        assert!(!Path::new(&import_path(dest_str)).exists());

        let cfg = DatabaseConfig {
            path: dest_str.to_string(),
            ..Default::default()
        };
        let reopened = crate::create_pool(&cfg).await.unwrap();
        let agents: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM agents")
            .fetch_one(&reopened)
            .await
            .unwrap();
        assert_eq!(agents, 1);
        reopened.close().await;
    }

    /// Export scrubbing alone is not enough: a bundle from an older build, or
    /// a hand-edited one, must not pre-arm private-host reach on the importer's
    /// network. Builds the archive from a DB whose grants were never scrubbed.
    #[tokio::test]
    async fn stage_import_scrubs_private_host_grants() {
        let tmp = tempfile::TempDir::new().unwrap();
        let db = tmp.path().join("saturn.db");
        let db_str = db.to_str().unwrap();
        let pool = seed_runtime_db(db_str).await;

        // Snapshot + pack directly, deliberately skipping `export_bundle`'s
        // scrub so the archive carries live grants the way an old build's would.
        let snap_dir = tempfile::TempDir::new().unwrap();
        let snap = snap_dir.path().join("runtime.db");
        vacuum_into(&pool, &snap).await.unwrap();
        pool.close().await;
        let grants_in_bundle: i64 = {
            let c = open_readonly(&snap).await.unwrap();
            let n = sqlx::query_scalar("SELECT COUNT(*) FROM agent_host_grant")
                .fetch_one(&c)
                .await
                .unwrap();
            c.close().await;
            n
        };
        assert_eq!(grants_in_bundle, 1, "bundle must actually carry a grant");
        let bytes = pack_tar_gz(&[(&snap, RUNTIME_DB_MEMBER)]).unwrap();

        let dest_dir = tempfile::TempDir::new().unwrap();
        let dest = dest_dir.path().join("saturn.db");
        let dest_str = dest.to_str().unwrap();
        stage_import(&bytes, dest_str, None, 64 * 1024 * 1024)
            .await
            .unwrap();
        apply_staged(dest_str).unwrap();

        let cfg = DatabaseConfig {
            path: dest_str.to_string(),
            ..Default::default()
        };
        let reopened = crate::create_pool(&cfg).await.unwrap();
        let grants: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM agent_host_grant")
            .fetch_one(&reopened)
            .await
            .unwrap();
        assert_eq!(
            grants, 0,
            "import must drop grants the importer never approved"
        );
        let agents: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM agents")
            .fetch_one(&reopened)
            .await
            .unwrap();
        assert_eq!(agents, 1, "the rest of the canvas must survive");
        reopened.close().await;
    }

    /// A bundle predating migration 020 has no `agent_host_grant` table; the
    /// scrub must treat that as success. Nothing else exercises the tolerant
    /// error match, so a sqlx change could silently break every old import.
    #[tokio::test]
    async fn stage_import_accepts_a_bundle_predating_the_grants_table() {
        let tmp = tempfile::TempDir::new().unwrap();
        let db = tmp.path().join("saturn.db");
        let db_str = db.to_str().unwrap();
        let pool = seed_runtime_db(db_str).await;
        sqlx::query("DROP TABLE agent_host_grant")
            .execute(&pool)
            .await
            .unwrap();

        let snap_dir = tempfile::TempDir::new().unwrap();
        let snap = snap_dir.path().join("runtime.db");
        vacuum_into(&pool, &snap).await.unwrap();
        pool.close().await;
        let bytes = pack_tar_gz(&[(&snap, RUNTIME_DB_MEMBER)]).unwrap();

        let dest_dir = tempfile::TempDir::new().unwrap();
        let dest = dest_dir.path().join("saturn.db");
        let dest_str = dest.to_str().unwrap();
        stage_import(&bytes, dest_str, None, 64 * 1024 * 1024)
            .await
            .expect("a pre-020 bundle must import, not error on the missing table");
        assert!(apply_staged(dest_str).unwrap());

        let cfg = DatabaseConfig {
            path: dest_str.to_string(),
            ..Default::default()
        };
        let reopened = crate::create_pool(&cfg).await.unwrap();
        let agents: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM agents")
            .fetch_one(&reopened)
            .await
            .unwrap();
        assert_eq!(agents, 1);
        reopened.close().await;
    }

    #[tokio::test]
    async fn stage_import_rejects_garbage() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dest = tmp.path().join("saturn.db");
        let err = stage_import(b"not a tar.gz", dest.to_str().unwrap(), None, 1024)
            .await
            .unwrap_err();
        assert!(matches!(err, BackupError::Archive(_)));
        assert!(!Path::new(&import_path(dest.to_str().unwrap())).exists());
    }

    #[tokio::test]
    async fn stage_import_rejects_archive_without_runtime_db() {
        // A tar.gz with only an unrelated member.
        let mut buf = Vec::new();
        {
            use flate2::write::GzEncoder;
            use flate2::Compression;
            let enc = GzEncoder::new(&mut buf, Compression::default());
            let mut tb = tar::Builder::new(enc);
            let data = b"hi";
            let mut h = tar::Header::new_gnu();
            h.set_size(data.len() as u64);
            h.set_cksum();
            tb.append_data(&mut h, "readme.txt", &data[..]).unwrap();
            tb.into_inner().unwrap().finish().unwrap();
        }
        let tmp = tempfile::TempDir::new().unwrap();
        let dest = tmp.path().join("saturn.db");
        let err = stage_import(&buf, dest.to_str().unwrap(), None, 1 << 20)
            .await
            .unwrap_err();
        assert!(matches!(err, BackupError::MissingRuntimeDb));
    }

    #[tokio::test]
    async fn stage_import_rejects_schema_too_new() {
        let tmp = tempfile::TempDir::new().unwrap();
        let db = tmp.path().join("saturn.db");
        let db_str = db.to_str().unwrap();
        let pool = seed_runtime_db(db_str).await;
        // Mark a migration id beyond what this binary supports.
        sqlx::query("INSERT INTO schema_migrations (id, applied_at) VALUES (?, 0)")
            .bind(crate::db::LATEST_MIGRATION_ID + 1)
            .execute(&pool)
            .await
            .unwrap();
        let bytes = export_bundle(&pool, db_str, None).await.unwrap();
        pool.close().await;

        let dest = tempfile::TempDir::new().unwrap();
        let dest_db = dest.path().join("saturn.db");
        let err = stage_import(&bytes, dest_db.to_str().unwrap(), None, 64 * 1024 * 1024)
            .await
            .unwrap_err();
        assert!(matches!(err, BackupError::SchemaTooNew { .. }));
    }

    #[test]
    fn apply_staged_noop_without_staged_file() {
        let tmp = tempfile::TempDir::new().unwrap();
        let db = tmp.path().join("saturn.db");
        assert!(!apply_staged(db.to_str().unwrap()).unwrap());
    }

    #[test]
    fn apply_staged_removes_wal_and_shm_sidecars() {
        // Stale WAL/SHM sidecars must be removed before the import is renamed
        // in, or SQLite replays the old WAL over the new DB on next open.
        let tmp = tempfile::TempDir::new().unwrap();
        let db = tmp.path().join("saturn.db");
        let db_str = db.to_str().unwrap();
        std::fs::write(&db, b"OLD").unwrap();
        std::fs::write(tmp.path().join("saturn.db-wal"), b"stale-wal").unwrap();
        std::fs::write(tmp.path().join("saturn.db-shm"), b"stale-shm").unwrap();
        std::fs::write(import_path(db_str), b"NEW").unwrap();

        assert!(apply_staged(db_str).unwrap());
        assert_eq!(std::fs::read(&db).unwrap(), b"NEW");
        assert!(!tmp.path().join("saturn.db-wal").exists());
        assert!(!tmp.path().join("saturn.db-shm").exists());
        assert!(!Path::new(&import_path(db_str)).exists());
    }

    #[tokio::test]
    async fn vacuum_snapshot_preserves_history_seqs() {
        // `seq` is the public ordering/dedup identity, so a snapshot must preserve it verbatim; VACUUM renumbers implicit rowids (no explicit INTEGER PRIMARY KEY), shifting every seq and orphaning `ephemeral_history_snapshot_rowid` references on restore.
        let tmp = tempfile::TempDir::new().unwrap();
        let db = tmp.path().join("saturn.db");
        let pool = seed_runtime_db(db.to_str().unwrap()).await;

        let agent = crate::db::create_agent(
            &pool,
            "SeqHolder",
            None,
            None,
            None,
            None,
            None,
            None,
            false,
        )
        .await
        .unwrap();
        let msg = genai::chat::ChatMessage::user("m");
        let mut seqs = Vec::new();
        for _ in 0..3 {
            let row = crate::db::append_history_message(&pool, &agent.id, &msg, None, Some("user"))
                .await
                .unwrap();
            seqs.push(row.seq);
        }
        // Leave a rowid gap: an implicit-rowid table would have it closed by
        // VACUUM, renumbering everything after it.
        sqlx::query("DELETE FROM agent_history WHERE rowid = ?")
            .bind(seqs[1])
            .execute(&pool)
            .await
            .unwrap();

        let dest = tmp.path().join("snapshot.db");
        vacuum_into(&pool, &dest).await.unwrap();
        pool.close().await;

        let snap = open_readonly(&dest).await.unwrap();
        let snap_seqs: Vec<i64> = sqlx::query_scalar(
            "SELECT rowid FROM agent_history WHERE agent_id = ? ORDER BY rowid ASC",
        )
        .bind(&agent.id)
        .fetch_all(&snap)
        .await
        .unwrap();
        snap.close().await;
        assert_eq!(
            snap_seqs,
            vec![seqs[0], seqs[2]],
            "snapshot must preserve seq values verbatim, gap included"
        );
    }

    #[tokio::test]
    async fn viz_round_trip_via_stage_and_apply() {
        let tmp = tempfile::TempDir::new().unwrap();
        let db = tmp.path().join("saturn.db");
        let db_str = db.to_str().unwrap();
        let pool = seed_runtime_db(db_str).await;

        let viz = tmp.path().join("viz.db");
        let viz_str = viz.to_str().unwrap();
        let viz_pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(
                SqliteConnectOptions::new()
                    .filename(&viz)
                    .create_if_missing(true),
            )
            .await
            .unwrap();
        sqlx::query(
            "CREATE TABLE positions (canvas_id TEXT, node_id TEXT, x REAL, y REAL, \
             PRIMARY KEY (canvas_id, node_id))",
        )
        .execute(&viz_pool)
        .await
        .unwrap();
        sqlx::query("INSERT INTO positions VALUES ('default', 'n1', 7.0, 8.0)")
            .execute(&viz_pool)
            .await
            .unwrap();
        viz_pool.close().await;

        let bytes = export_bundle(&pool, db_str, Some(viz_str)).await.unwrap();
        pool.close().await;

        let dest = tempfile::TempDir::new().unwrap();
        let dest_db = dest.path().join("saturn.db");
        let dest_db_str = dest_db.to_str().unwrap();
        let dest_viz = dest.path().join("viz.db");
        let dest_viz_str = dest_viz.to_str().unwrap();
        let staged_viz = stage_import(&bytes, dest_db_str, Some(dest_viz_str), 64 * 1024 * 1024)
            .await
            .unwrap();
        assert!(
            staged_viz,
            "viz member must be staged when viz_path is given"
        );
        assert!(Path::new(&import_path(dest_viz_str)).exists());

        assert!(apply_staged(dest_db_str).unwrap());
        assert!(apply_staged(dest_viz_str).unwrap());

        let viz_reopened = open_readonly(&dest_viz).await.unwrap();
        let xy: (f64, f64) = sqlx::query_as("SELECT x, y FROM positions WHERE node_id = 'n1'")
            .fetch_one(&viz_reopened)
            .await
            .unwrap();
        assert_eq!(xy, (7.0, 8.0));
        viz_reopened.close().await;
    }
}
