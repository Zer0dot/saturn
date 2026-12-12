//! Canvas export/import: back up/restore the runtime DB (+ visualizer
//! positions) as a `.tar.gz`. Export: `VACUUM INTO` snapshot, scrub plaintext
//! secrets (obsolete GitHub login removed, webhook tokens nulled); encrypted
//! secrets ride along inert. Import: validate (integrity + schema ceiling),
//! stage as `*.import`; [`apply_staged`] swaps it in at next boot — no live
//! pool hot-swap.

mod import_archive;
#[cfg(target_os = "linux")]
pub mod import_new;
#[cfg(target_os = "linux")]
mod import_projection;
#[cfg(target_os = "linux")]
mod import_stage;

use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions};
use sqlx::SqlitePool;
use std::path::{Path, PathBuf};

/// Archive member names (top-level, no directory).
const RUNTIME_DB_MEMBER: &str = "saturn.db";
const VIZ_DB_MEMBER: &str = "viz.db";
/// Snapshot of the host-level user store (login, provider credentials, skills
/// catalog) — the tables a single-file canvas database used to carry itself.
const USER_DB_MEMBER: &str = "user.db";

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
    #[error("archive data exceeds the maximum size ({cap} bytes)")]
    TooLarge { cap: u64 },
    #[error("expanded archive exceeds the maximum size ({cap} bytes)")]
    ExpandedTooLarge { cap: u64 },
    #[error("not enough free space on the canvas staging filesystem")]
    InsufficientStorage,
}

fn ensure_staging_space(dir: &std::fs::File, additional: u64) -> Result<(), BackupError> {
    import_archive::ensure_space(import_archive::available_bytes(dir)?, additional)
}

pub(crate) fn staging_write_credit(volume: &std::fs::File) -> std::io::Result<usize> {
    let available = import_archive::available_bytes(volume)?;
    Ok(import_archive::write_credit(available, import_archive::SPACE_CHECK_INTERVAL) as usize)
}

pub(crate) fn staging_space_io(file: &std::fs::File, bytes: u64) -> std::io::Result<()> {
    ensure_staging_space(file, bytes).map_err(|error| match error {
        BackupError::InsufficientStorage => std::io::ErrorKind::StorageFull.into(),
        BackupError::Io(error) => error,
        error => std::io::Error::other(error),
    })
}

pub(crate) fn io_storage_full(error: &std::io::Error) -> bool {
    if error.kind() == std::io::ErrorKind::StorageFull {
        return true;
    }
    #[cfg(unix)]
    if error.raw_os_error() == Some(libc::EDQUOT) {
        return true;
    }
    false
}

pub(crate) fn sqlite_storage_full(error: &sqlx::Error) -> bool {
    use libsqlite3_sys::SQLITE_FULL;
    let code = error.as_database_error().and_then(|e| e.code());
    code.and_then(|s| s.parse::<i32>().ok()) == Some(SQLITE_FULL)
}

/// Spool the scrubbed `.tar.gz` to a temporary file and return it rewound, with its length.
pub async fn export_bundle(
    pool: &SqlitePool,
    db_path: &str,
    viz_path: Option<&str>,
    canvas_id: &str,
) -> Result<(std::fs::File, u64), BackupError> {
    let work = TempDir::new_beside(db_path)?;

    // Snapshot to a copy, then scrub secrets there — never touch the live DB.
    let runtime_snapshot = work.path().join(RUNTIME_DB_MEMBER);
    vacuum_into(pool, &runtime_snapshot).await?;
    // With a user store attached, the tables that moved there are exported
    // as their own member so the bundle carries what it always has.
    let user_snapshot = work.path().join(USER_DB_MEMBER);
    let user_snapshot = if crate::db::user_store::is_attached(pool).await? {
        sqlx::query(&vacuum_into_sql("us", &user_snapshot))
            .execute(pool)
            .await?;
        Some(user_snapshot)
    } else {
        None
    };
    scrub_plaintext_secrets(&runtime_snapshot, user_snapshot.as_deref(), canvas_id).await?;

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

    // The worker owns the snapshots even if the request is cancelled.
    tokio::task::spawn_blocking(move || {
        use std::io::Seek;

        let mut members: Vec<(&Path, &str)> = vec![(&runtime_snapshot, RUNTIME_DB_MEMBER)];
        if let Some(ref v) = viz_snapshot {
            members.push((v, VIZ_DB_MEMBER));
        }
        if let Some(ref u) = user_snapshot {
            members.push((u, USER_DB_MEMBER));
        }
        let spool_dir = work.path().parent().unwrap_or(Path::new("."));
        let spool = ExportSpool {
            file: tempfile::tempfile_in(spool_dir)?,
            until_check: 0,
        };
        let mut spool = write_tar_gz(spool, &members)?.file;
        drop(work);
        // Surface delayed write failures before committing the response headers.
        spool.sync_data()?;
        let len = spool.metadata()?.len();
        spool.rewind()?;
        Ok((spool, len))
    })
    .await
    .map_err(std::io::Error::other)?
}

#[cfg(test)]
async fn export_bundle_bytes(
    pool: &SqlitePool,
    db_path: &str,
    viz_path: Option<&str>,
    canvas_id: &str,
) -> Result<Vec<u8>, BackupError> {
    use tokio::io::AsyncReadExt;

    let (spool, _) = export_bundle(pool, db_path, viz_path, canvas_id).await?;
    let mut bytes = Vec::new();
    tokio::fs::File::from_std(spool)
        .read_to_end(&mut bytes)
        .await?;
    Ok(bytes)
}

/// Validate an uploaded archive and stage its members for the next boot.
/// Returns `true` if positions were staged; errors preserve prior staging.
pub async fn stage_import(
    archive_bytes: impl AsRef<[u8]> + Send + 'static,
    db_path: &str,
    viz_path: Option<&str>,
    max_total_bytes: u64,
) -> Result<bool, BackupError> {
    stage_import_reader(
        std::io::Cursor::new(archive_bytes),
        db_path,
        viz_path,
        max_total_bytes,
    )
    .await
}

pub(crate) async fn stage_import_reader(
    archive: impl std::io::Read + Send + 'static,
    db_path: &str,
    viz_path: Option<&str>,
    max_total_bytes: u64,
) -> Result<bool, BackupError> {
    let work = TempDir::new_beside(db_path)?;
    // Inflation can take minutes for large backups. Keep the scratch owned
    // by the worker so cancellation cannot remove it while writes are active.
    let (work, members) = tokio::task::spawn_blocking(move || {
        let members = import_archive::unpack(archive, work.path(), max_total_bytes)?;
        Ok::<_, BackupError>((work, members))
    })
    .await
    .map_err(std::io::Error::other)??;
    let Members {
        runtime: runtime_tmp,
        viz: viz_tmp,
        user: user_tmp,
    } = members;
    let runtime_tmp = runtime_tmp.ok_or(BackupError::MissingRuntimeDb)?;

    validate_runtime_db(&runtime_tmp).await?;
    if let Some(ref user) = user_tmp {
        validate_user_db(user).await?;
        fold_user_tables(&runtime_tmp, user).await?;
    }
    // Scrub on the way IN as well as out: a bundle from an older build, or a
    // hand-edited one, would otherwise pre-arm private-host reach on the
    // importer's network without the importer ever approving it.
    scrub_imported_grants(&runtime_tmp).await?;
    if let Some(ref v) = viz_tmp {
        validate_integrity(v).await?;
    }

    let runtime_target = PathBuf::from(import_path(db_path));
    let viz = viz_tmp
        .zip(viz_path)
        .map(|(source, target)| (source, PathBuf::from(import_path(target))));
    // Retaining a previously staged DB may require copying it in full.
    tokio::task::spawn_blocking(move || {
        let _work = work;
        publish_imports_with(
            &runtime_tmp,
            &runtime_target,
            viz.as_ref()
                .map(|(source, target)| (source.as_path(), target.clone())),
            |source, target| std::fs::rename(source, target),
            std::fs::File::sync_data,
        )
    })
    .await
    .map_err(std::io::Error::other)?
    .map_err(BackupError::Io)
}

fn publish_imports_with<F>(
    runtime: &Path,
    runtime_target: &Path,
    viz: Option<(&Path, PathBuf)>,
    mut rename: F,
    sync_previous: impl FnOnce(&std::fs::File) -> std::io::Result<()>,
) -> std::io::Result<bool>
where
    F: FnMut(&Path, &Path) -> std::io::Result<()>,
{
    // A failed publication must not roll back another import's successful staging.
    static PUBLISH_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = PUBLISH_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let Some((viz_source, viz_target)) = viz else {
        rename(runtime, runtime_target)?;
        return Ok(false);
    };
    let previous =
        runtime_target.with_extension(format!("import.previous-{}", uuid::Uuid::new_v4()));
    let backup_previous = || {
        let mut staged = std::fs::File::open(runtime_target)?;
        let metadata = staged.metadata()?;
        staging_space_io(&staged, metadata.len())?;
        let mut options = std::fs::File::options();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut copy = options.open(&previous)?;
        std::io::copy(&mut staged, &mut copy)?;
        copy.set_permissions(metadata.permissions())?;
        // Sync the original writer: reopening can miss prior writeback errors.
        sync_previous(&copy)
    };
    let previous = match backup_previous() {
        Ok(_) => Some(previous),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound && !runtime_target.exists() => {
            None
        }
        Err(error) => {
            let _ = std::fs::remove_file(&previous);
            return Err(error);
        }
    };
    if let Err(error) = rename(runtime, runtime_target) {
        if let Some(previous) = previous {
            let _ = std::fs::remove_file(previous);
        }
        return Err(error);
    }
    if let Err(error) = rename(viz_source, &viz_target) {
        let restored = match &previous {
            Some(previous) => std::fs::rename(previous, runtime_target),
            None => std::fs::remove_file(runtime_target),
        };
        if let Err(rollback) = restored {
            // Keep a failed restore's backup, but prevent consuming the rejected DB.
            let removal = std::fs::remove_file(runtime_target);
            return Err(std::io::Error::new(error.kind(), format!(
                    "{error}; runtime staging rollback failed: {rollback}; rejected staging removal: {removal:?}; prior staging: {previous:?}"
                )));
        }
        return Err(error);
    }
    if let Some(previous) = previous {
        if let Err(error) = std::fs::remove_file(&previous) {
            tracing::warn!(path = %previous.display(), %error, "failed to remove prior import copy");
        }
    }
    Ok(true)
}

/// Consent belongs to the current canvas, never to an exported or restored copy.
async fn scrub_canvas_permissions(db: &mut sqlx::SqliteConnection) -> Result<(), sqlx::Error> {
    // Older bundles may predate one or more of these tables. Keep receipts as
    // replay tombstones, never as authority on a different canvas.
    for (table, statement) in [
        ("agent_host_grant", "DELETE FROM main.agent_host_grant"),
        (
            "settings",
            "DELETE FROM main.settings WHERE key GLOB 'approval_communication_destination:*'",
        ),
        (
            "communication_reply_events",
            "UPDATE main.communication_reply_events SET consumed = 1",
        ),
    ] {
        let present: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM main.sqlite_master WHERE type='table' AND name=? COLLATE NOCASE)")
            .bind(table).fetch_one(&mut *db).await?;
        if present {
            sqlx::query(statement).execute(&mut *db).await?;
        }
    }
    Ok(())
}

async fn scrub_imported_grants(staged: &Path) -> Result<(), BackupError> {
    let opts = SqliteConnectOptions::new()
        .filename(staged)
        .journal_mode(SqliteJournalMode::Delete)
        .create_if_missing(false);
    let conn = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(opts)
        .await?;
    let result = async {
        let mut db = conn.acquire().await?;
        scrub_canvas_permissions(&mut db).await
    }
    .await;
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

pub fn import_path(path: &str) -> String {
    format!("{path}.import")
}

/// `VACUUM INTO` from the live pool: a consistent snapshot (WAL included) into
/// a fresh file with no sidecars. The destination must not already exist.
async fn vacuum_into(pool: &SqlitePool, dest: &Path) -> Result<(), BackupError> {
    sqlx::query(&vacuum_into_sql("main", dest))
        .execute(pool)
        .await?;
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
    let res = sqlx::query(&vacuum_into_sql("main", dest))
        .execute(&conn)
        .await;
    conn.close().await;
    res?;
    Ok(())
}

/// `VACUUM <schema> INTO '<dest>'`. Path is server-controlled but quotes are doubled
/// defensively — `VACUUM INTO` takes a string literal, not a bind parameter.
fn vacuum_into_sql(schema: &str, dest: &Path) -> String {
    let escaped = dest.to_string_lossy().replace('\'', "''");
    format!("VACUUM {schema} INTO '{escaped}'")
}

/// Clears obsolete GitHub OAuth rows, if this snapshot has the table. On a
/// split install it lives in `us`; qualify both queries to avoid fallback.
async fn scrub_obsolete_github_login(
    conn: &mut sqlx::SqliteConnection,
    schema: &str,
) -> Result<bool, sqlx::Error> {
    let exists: bool = sqlx::query_scalar(&format!(
        "SELECT EXISTS(SELECT 1 FROM {schema}.sqlite_master \
         WHERE type = 'table' AND name = 'github_connection')"
    ))
    .fetch_one(&mut *conn)
    .await?;
    if !exists {
        return Ok(false);
    }
    let deleted = sqlx::query(&format!("DELETE FROM {schema}.github_connection"))
        .execute(conn)
        .await?;
    Ok(deleted.rows_affected() > 0)
}

/// Scrubs secrets from the snapshots (rollback journal mode, so no `-wal`
/// sidecars remain to fold back before packing). Webhook tokens must be
/// cleared from both their column and the URL in config. This cannot reach
/// secrets hand-authored into free-form config.
async fn scrub_plaintext_secrets(
    snapshot: &Path,
    user_snapshot: Option<&Path>,
    canvas_id: &str,
) -> Result<(), BackupError> {
    use sqlx::{ConnectOptions, Connection};
    let mut conn = SqliteConnectOptions::new()
        .filename(snapshot)
        .journal_mode(SqliteJournalMode::Delete)
        .create_if_missing(false)
        .connect()
        .await?;
    let result = async {
        let conn = &mut conn;
        // Attached under the name the runtime uses, so the statements below
        // reach each table wherever this install keeps it.
        if let Some(user) = user_snapshot {
            sqlx::query("ATTACH DATABASE ? AS us")
                .bind(user.to_string_lossy().as_ref())
                .execute(&mut *conn)
                .await?;
            sqlx::query("PRAGMA us.journal_mode = DELETE")
                .execute(&mut *conn)
                .await?;
        }
        // Pre-user-store copies of the moved tables hold the same secrets
        // (encrypted keys, GitHub credentials) and are dead weight elsewhere.
        // Drop pins before packages, and GitHub rows before their users.
        let legacy: Vec<String> = sqlx::query_scalar(
            "SELECT name FROM main.sqlite_master WHERE type = 'table' AND substr(name, 1, ?) = ?
             ORDER BY name GLOB 'legacy_p2_tool_pins*' DESC, name GLOB 'legacy_p2_users*'",
        )
        .bind(crate::db::user_store::LEGACY_PREFIX.len() as i64)
        .bind(crate::db::user_store::LEGACY_PREFIX)
        .fetch_all(&mut *conn)
        .await?;
        for table in &legacy {
            sqlx::query(&format!(
                "DROP TABLE main.\"{}\"",
                table.replace('"', "\"\"")
            ))
            .execute(&mut *conn)
            .await?;
        }
        let removed_main_login = scrub_obsolete_github_login(conn, "main").await?;
        // Installation id ties the canvas to one GitHub App account —
        // meaningless elsewhere. Drop it (re-install is one click; no bearer
        // token lives here) along with the installation-scoped repo pool.
        sqlx::query("DELETE FROM github_installation")
            .execute(&mut *conn)
            .await?;
        sqlx::query("DELETE FROM github_repo_pool")
            .execute(&mut *conn)
            .await?;
        // Per-agent repo grants are likewise tied to the dropped installation.
        sqlx::query("DELETE FROM github_agent_repo")
            .execute(&mut *conn)
            .await?;
        sqlx::query("DELETE FROM settings WHERE key = ?")
            .bind(crate::db::REPO_SCOPE_KEY)
            .execute(&mut *conn)
            .await?;
        // Approved binaries are paths on the approving human's host.
        sqlx::query("DELETE FROM settings WHERE key = ?")
            .bind(crate::mcp::command_allowlist::SETTING_KEY)
            .execute(&mut *conn)
            .await?;
        // Private-host grants are approvals for one human's own network. On
        // another machine the same address is a different host entirely, and
        // importing must not re-arm them without that human approving.
        scrub_canvas_permissions(conn).await?;
        // Encrypted App private key = full App control, tied to this
        // instance's credential key — drop; it re-provisions on next setup.
        sqlx::query("DELETE FROM github_app")
            .execute(&mut *conn)
            .await?;
        // Encrypted PAT = the token owner's account access — drop likewise.
        sqlx::query("DELETE FROM github_pat")
            .execute(&mut *conn)
            .await?;
        // OAuth snapshots must not retain account credentials or orphaned pins.
        sqlx::query("DELETE FROM codex_auth")
            .execute(&mut *conn)
            .await?;
        sqlx::query("DELETE FROM claude_auth")
            .execute(&mut *conn)
            .await?;
        let orphaned: Vec<String> = sqlx::query_scalar(
            "SELECT p.wire_protocol || '::' || m.model_id FROM custom_models m \
             JOIN custom_providers p ON m.provider_id = p.id WHERE p.managed_by IS NOT NULL",
        )
        .fetch_all(&mut *conn)
        .await?;
        crate::db::unpin_models(&mut *conn, &orphaned).await?;
        sqlx::query("DELETE FROM custom_providers WHERE managed_by IS NOT NULL")
            .execute(&mut *conn)
            .await?;
        // Webhook tokens are URL-as-capability secrets: null the column AND
        // strip it from config.url, or the token leaks via config; row survives.
        sqlx::query("UPDATE integrations SET webhook_token = NULL WHERE webhook_token IS NOT NULL")
            .execute(&mut *conn)
            .await?;
        sqlx::query(
            "UPDATE integrations SET config = json_remove(config, '$.url') WHERE kind = 'webhook'",
        )
        .execute(&mut *conn)
        .await?;
        // Pins name a particular canvas/agent; a bundle of this canvas must
        // not retain other canvases' agents or live invocation holds. The
        // delete trigger gives newly unattached tools their final-detach window.
        sqlx::query("DELETE FROM tool_pin_notices WHERE canvas != ?")
            .bind(canvas_id)
            .execute(&mut *conn)
            .await?;
        sqlx::query("DELETE FROM tool_pins WHERE canvas != ?")
            .bind(canvas_id)
            .execute(&mut *conn)
            .await?;
        sqlx::query("UPDATE tool_packages SET protected_until=0 WHERE protected_until!=0")
            .execute(&mut *conn)
            .await?;
        if user_snapshot.is_some() {
            scrub_obsolete_github_login(conn, "us").await?;
            // The bundle is one canvas: other canvases' registry rows and
            // members, pending invites and this host's key fingerprints
            // have no business leaving with it.
            sqlx::query("DELETE FROM us.canvas_invites")
                .execute(&mut *conn)
                .await?;
            sqlx::query("DELETE FROM us.key_verifier")
                .execute(&mut *conn)
                .await?;
            // A retired canvas is not part of any active canvas's export.
            sqlx::query("DELETE FROM us.retired_canvases")
                .execute(&mut *conn)
                .await?;
            sqlx::query("DELETE FROM us.canvas_import_receipts")
                .execute(&mut *conn)
                .await?;
            sqlx::query("DELETE FROM us.canvas_members WHERE canvas_id != ?")
                .bind(canvas_id)
                .execute(&mut *conn)
                .await?;
            sqlx::query("DELETE FROM us.canvases WHERE id != ?")
                .bind(canvas_id)
                .execute(&mut *conn)
                .await?;
        }
        // Deleted rows and dropped tables can leave bytes in the snapshot
        // file even after they are no longer queryable.
        if removed_main_login || !legacy.is_empty() {
            sqlx::query("VACUUM main").execute(&mut *conn).await?;
        }
        if user_snapshot.is_some() {
            sqlx::query("VACUUM us").execute(&mut *conn).await?;
        }
        Ok::<_, sqlx::Error>(())
    }
    .await;
    let _ = conn.close().await;
    result?;
    Ok(())
}

/// Integrity + schema ceiling for a bundle's user-store snapshot.
async fn validate_user_db(path: &Path) -> Result<(), BackupError> {
    let conn = open_readonly(path).await?;
    let result = async {
        integrity_check(&conn).await?;
        check_schema_ceiling(&conn, crate::db::user_store::LATEST_USER_STORE_MIGRATION_ID).await
    }
    .await;
    conn.close().await;
    result
}

/// Puts a bundle's user-store tables back into its runtime DB, where a
/// pre-user-store bundle already has them. Boot then adopts both kinds the
/// same way: into the host's user store, never over identity or credentials
/// that are already there. A table the runtime DB still carries wins.
async fn fold_user_tables(runtime: &Path, user: &Path) -> Result<(), BackupError> {
    use sqlx::{ConnectOptions, Connection};
    let mut conn = SqliteConnectOptions::new()
        .filename(runtime)
        .journal_mode(SqliteJournalMode::Delete)
        .create_if_missing(false)
        .connect()
        .await?;
    let result = async {
        let conn = &mut conn;
        sqlx::query("ATTACH DATABASE ? AS bundle")
            .bind(user.to_string_lossy().as_ref())
            .execute(&mut *conn)
            .await?;
        for table in crate::db::user_store::moved_tables() {
            let exists = |schema: &'static str| {
                format!(
                    "SELECT COUNT(*) FROM {schema}.sqlite_master WHERE type = 'table' AND name = ?"
                )
            };
            let in_bundle: i64 = sqlx::query_scalar(&exists("bundle"))
                .bind(table)
                .fetch_one(&mut *conn)
                .await?;
            let in_runtime: i64 = sqlx::query_scalar(&exists("main"))
                .bind(table)
                .fetch_one(&mut *conn)
                .await?;
            if in_bundle == 0 || in_runtime > 0 {
                continue;
            }
            sqlx::query(&format!(
                "CREATE TABLE main.\"{table}\" AS SELECT * FROM bundle.\"{table}\""
            ))
            .execute(&mut *conn)
            .await?;
        }
        sqlx::query("DETACH DATABASE bundle")
            .execute(&mut *conn)
            .await?;
        Ok::<_, sqlx::Error>(())
    }
    .await;
    let _ = conn.close().await;
    result?;
    Ok(())
}

/// Full validation of an uploaded runtime DB: integrity + schema-version
/// ceiling + presence of the core `agents` table.
async fn validate_runtime_db(path: &Path) -> Result<(), BackupError> {
    let conn = open_readonly(path).await?;
    let result = async {
        integrity_check(&conn).await?;
        check_schema_ceiling(&conn, crate::db::LATEST_MIGRATION_ID).await?;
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

/// Missing schema_migrations (NULL→0) is fine; migrations run forward at boot.
async fn check_schema_ceiling(conn: &SqlitePool, max: i64) -> Result<(), BackupError> {
    let found: i64 = sqlx::query_scalar("SELECT COALESCE(MAX(id), 0) FROM schema_migrations")
        .fetch_one(conn)
        .await
        .unwrap_or(0);
    if found > max {
        return Err(BackupError::SchemaTooNew { found, max });
    }
    Ok(())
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

struct ExportSpool {
    file: std::fs::File,
    until_check: usize,
}

impl std::io::Write for ExportSpool {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if bytes.is_empty() {
            return Ok(0);
        }
        if self.until_check == 0 {
            self.until_check = staging_write_credit(&self.file)?;
            if self.until_check == 0 {
                return Err(std::io::ErrorKind::StorageFull.into());
            }
        }
        let n = self
            .file
            .write(&bytes[..bytes.len().min(self.until_check)])?;
        self.until_check -= n;
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.file.flush()
    }
}

fn write_tar_gz<W: std::io::Write>(output: W, members: &[(&Path, &str)]) -> Result<W, BackupError> {
    use flate2::write::GzEncoder;
    use flate2::Compression;

    let encoder = GzEncoder::new(output, Compression::default());
    let mut tarball = tar::Builder::new(encoder);
    // Exports must use the same plain-file framing the strict importer accepts.
    tarball.sparse(false);
    for (path, name) in members {
        tarball.append_path_with_name(path, name)?;
    }
    Ok(tarball.into_inner()?.finish()?)
}

#[cfg(test)]
fn pack_tar_gz(members: &[(&Path, &str)]) -> Result<Vec<u8>, BackupError> {
    write_tar_gz(Vec::new(), members)
}

/// Recognised archive members, unpacked to scratch files.
#[derive(Default)]
struct Members {
    runtime: Option<PathBuf>,
    viz: Option<PathBuf>,
    user: Option<PathBuf>,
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
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(&dir)?;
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

    async fn assert_no_communication_authority(pool: &SqlitePool) {
        let remaining: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM settings WHERE key GLOB 'approval_communication_destination:*'",
        )
        .fetch_one(pool)
        .await
        .unwrap();
        assert_eq!(remaining, 0);
        let consumed: bool = sqlx::query_scalar(
            "SELECT consumed FROM communication_reply_events WHERE message_id='receipt'",
        )
        .fetch_one(pool)
        .await
        .unwrap();
        assert!(consumed);
    }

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
        crate::db::save_managed_provider_login(
            &pool,
            &key,
            "claude",
            "Claude",
            crate::claude_oauth::BASE_URL,
            "anthropic",
            "claude-access",
            Some(&["claude-opus-4-8".into()]),
            true,
            crate::db::CodexRefresh {
                token: "claude-refresh",
                account_id: None,
                plan: None,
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
        sqlx::query("INSERT INTO settings(key,value) VALUES ('approval_communication_destination:example','fixture')").execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO messages(id,to_agent,msg_type,payload,processed,created_at,sender_kind,sender_id) VALUES ('receipt',?,'standard','hello',0,1,'user','u1')").bind(&worker.id).execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO communication_reply_events(message_id,watcher_id,credential_digest,operation,destination,update_id,sent_at,text) VALUES ('receipt','watcher',zeroblob(32),'op','room','1',1,'hello')").execute(&pool).await.unwrap();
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

    const OBSOLETE_GITHUB_TOKEN_MARKER: &str = "synthetic-obsolete-github-login-marker";

    async fn seed_obsolete_github_login(pool: &SqlitePool) -> String {
        // Fill overflow pages as well as the row itself.
        let token = OBSOLETE_GITHUB_TOKEN_MARKER.repeat(512);
        sqlx::query(
            "INSERT INTO main.github_connection (id, access_token, scopes, github_login, created_at) \
             VALUES (1, ?, 'repo', 'octocat', 0)",
        )
        .bind(&token)
        .execute(pool)
        .await
        .unwrap();
        token
    }

    #[tokio::test]
    async fn export_scrubs_plaintext_secrets_and_keeps_data() {
        let tmp = tempfile::TempDir::new().unwrap();
        let db = tmp.path().join("saturn.db");
        let db_str = db.to_str().unwrap();
        let pool = seed_runtime_db(db_str).await;
        let token = seed_obsolete_github_login(&pool).await;

        let bytes = export_bundle_bytes(&pool, db_str, None, "default")
            .await
            .unwrap();
        assert!(!bytes.is_empty());
        let live_token: String =
            sqlx::query_scalar("SELECT access_token FROM main.github_connection")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(live_token, token);

        let out = tempfile::TempDir::new().unwrap();
        let Members { runtime, viz, .. } =
            import_archive::unpack(bytes.as_slice(), out.path(), 64 * 1024 * 1024).unwrap();
        assert!(viz.is_none(), "no viz_path configured → no viz member");
        let runtime = runtime.unwrap();
        let raw = std::fs::read(&runtime).unwrap();
        let marker = OBSOLETE_GITHUB_TOKEN_MARKER.as_bytes();
        assert!(!raw.windows(marker.len()).any(|w| w == marker));
        let snap = open_readonly(&runtime).await.unwrap();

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
        let claude: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM claude_auth")
            .fetch_one(&snap)
            .await
            .unwrap();
        assert_eq!(claude, 0, "Claude refresh token must be scrubbed");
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
        assert_no_communication_authority(&snap).await;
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

        let bytes = export_bundle_bytes(&pool, db_str, Some(viz_str), "default")
            .await
            .unwrap();
        let out = tempfile::TempDir::new().unwrap();
        let viz_member = import_archive::unpack(bytes.as_slice(), out.path(), 64 * 1024 * 1024)
            .unwrap()
            .viz;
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
        assert_runtime_round_trip(true).await;
    }

    #[tokio::test]
    async fn export_import_round_trip_without_obsolete_github_login_table() {
        assert_runtime_round_trip(false).await;
    }

    async fn assert_runtime_round_trip(has_obsolete_login_table: bool) {
        let tmp = tempfile::TempDir::new().unwrap();
        let db = tmp.path().join("saturn.db");
        let db_str = db.to_str().unwrap();
        let pool = seed_runtime_db(db_str).await;
        if has_obsolete_login_table {
            seed_obsolete_github_login(&pool).await;
        } else {
            sqlx::query("DROP TABLE main.github_connection")
                .execute(&pool)
                .await
                .unwrap();
        }
        let bytes = export_bundle_bytes(&pool, db_str, None, "default")
            .await
            .unwrap();
        pool.close().await;

        let dest_dir = tempfile::TempDir::new().unwrap();
        let dest = dest_dir.path().join("saturn.db");
        let dest_str = dest.to_str().unwrap();
        let staged_viz = stage_import(bytes, dest_str, None, 64 * 1024 * 1024)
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
        if has_obsolete_login_table {
            let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM main.github_connection")
                .fetch_one(&reopened)
                .await
                .unwrap();
            assert_eq!(rows, 0);
        } else {
            assert!(!table_names(&dest)
                .await
                .iter()
                .any(|t| t == "github_connection"));
        }
        reopened.close().await;
    }

    async fn table_names(path: &Path) -> Vec<String> {
        let conn = open_readonly(path).await.unwrap();
        let names = sqlx::query_scalar("SELECT name FROM sqlite_master WHERE type = 'table'")
            .fetch_all(&conn)
            .await
            .unwrap();
        conn.close().await;
        names
    }

    /// A canvas that adopted a user store exports the moved tables as a
    /// scrubbed `user.db`; the pre-adoption copies it keeps never leave.
    #[tokio::test]
    async fn export_with_user_store_strips_legacy_copies_and_round_trips() {
        let tmp = tempfile::TempDir::new().unwrap();
        let db_str = tmp.path().join("saturn.db").to_str().unwrap().to_string();
        let store = tmp.path().join("user.db").to_str().unwrap().to_string();
        let original = seed_runtime_db(&db_str).await;
        let token = seed_obsolete_github_login(&original).await;
        sqlx::query("UPDATE main.github_pat SET connected_by_user_id = ?")
            .bind(crate::db::SYSTEM_USER_ID)
            .execute(&original)
            .await
            .unwrap();
        original.close().await;
        let cfg = DatabaseConfig {
            path: db_str.clone(),
            ..Default::default()
        };
        let pool = crate::db::user_store::open(&cfg, Some(&store), "default")
            .await
            .unwrap();
        let kept: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM main.sqlite_master WHERE name = 'legacy_p2_github_pat'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(kept, 1, "adoption keeps the canvas copy on disk");

        let bytes = export_bundle_bytes(&pool, &db_str, None, "default")
            .await
            .unwrap();
        for sql in [
            "SELECT access_token FROM main.legacy_p2_github_connection",
            "SELECT access_token FROM us.github_connection",
        ] {
            let live_token: String = sqlx::query_scalar(sql).fetch_one(&pool).await.unwrap();
            assert_eq!(live_token, token, "{sql}");
        }
        let legacy_pat: (Vec<u8>, String) =
            sqlx::query_as("SELECT enc_token, connected_by_user_id FROM main.legacy_p2_github_pat")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(legacy_pat.0, b"enc-pat-blob");
        assert_eq!(legacy_pat.1, crate::db::SYSTEM_USER_ID);
        pool.close().await;

        let out = tempfile::TempDir::new().unwrap();
        let Members { runtime, user, .. } =
            import_archive::unpack(bytes.as_slice(), out.path(), 64 * 1024 * 1024).unwrap();
        let (runtime, user) = (runtime.unwrap(), user.expect("user.db member"));
        let runtime_tables = table_names(&runtime).await;
        assert!(runtime_tables.iter().any(|t| t == "agents"));
        assert!(!runtime_tables
            .iter()
            .any(|t| t.starts_with(crate::db::user_store::LEGACY_PREFIX)
                || crate::db::user_store::moved_tables().any(|m| m == t)));
        for file in [&runtime, &user] {
            let raw = std::fs::read(file).unwrap();
            for secret in [
                &b"enc-pat-blob"[..],
                b"enc-private-key-blob",
                OBSOLETE_GITHUB_TOKEN_MARKER.as_bytes(),
            ] {
                assert!(!raw.windows(secret.len()).any(|w| w == secret));
            }
        }
        let snap = open_readonly(&user).await.unwrap();
        integrity_check(&snap).await.unwrap();
        for (sql, expected) in [
            ("SELECT COUNT(*) FROM github_connection", 0),
            ("SELECT COUNT(*) FROM github_pat", 0),
            ("SELECT COUNT(*) FROM github_app", 0),
            ("SELECT COUNT(*) FROM codex_auth", 0),
            (
                "SELECT COUNT(*) FROM custom_providers WHERE managed_by IS NOT NULL",
                0,
            ),
            (
                "SELECT COUNT(*) FROM custom_providers WHERE display_name = 'mine'",
                1,
            ),
            ("SELECT COUNT(*) FROM users WHERE id = 'system'", 1),
        ] {
            let found: i64 = sqlx::query_scalar(sql).fetch_one(&snap).await.unwrap();
            assert_eq!(found, expected, "{sql}");
        }
        snap.close().await;

        // Restored onto a host with no user store yet: boot adopts the
        // bundle's tables into a new one.
        let dest_dir = tempfile::TempDir::new().unwrap();
        let dest = dest_dir
            .path()
            .join("saturn.db")
            .to_str()
            .unwrap()
            .to_string();
        let dest_store = dest_dir
            .path()
            .join("user.db")
            .to_str()
            .unwrap()
            .to_string();
        stage_import(bytes, &dest, None, 64 * 1024 * 1024)
            .await
            .unwrap();
        assert!(apply_staged(&dest).unwrap());
        let cfg = DatabaseConfig {
            path: dest,
            ..Default::default()
        };
        let restored = crate::db::user_store::open(&cfg, Some(&dest_store), "default")
            .await
            .unwrap();
        for sql in [
            "SELECT COUNT(*) FROM agents",
            "SELECT COUNT(*) FROM us.custom_providers WHERE display_name = 'mine'",
            "SELECT COUNT(*) FROM us.users WHERE id = 'system'",
        ] {
            let found: i64 = sqlx::query_scalar(sql).fetch_one(&restored).await.unwrap();
            assert_eq!(found, 1, "{sql}");
        }
        let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM us.github_connection")
            .fetch_one(&restored)
            .await
            .unwrap();
        assert_eq!(rows, 0);
        restored.close().await;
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
        stage_import(bytes, dest_str, None, 64 * 1024 * 1024)
            .await
            .unwrap();
        apply_staged(dest_str).unwrap();

        let cfg = DatabaseConfig {
            path: dest_str.to_string(),
            ..Default::default()
        };
        let reopened = crate::create_pool(&cfg).await.unwrap();
        assert_no_communication_authority(&reopened).await;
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
        stage_import(bytes, dest_str, None, 64 * 1024 * 1024)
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
            tb.append_data(&mut h, VIZ_DB_MEMBER, &data[..]).unwrap();
            tb.into_inner().unwrap().finish().unwrap();
        }
        let tmp = tempfile::TempDir::new().unwrap();
        let dest = tmp.path().join("saturn.db");
        let err = stage_import(buf, dest.to_str().unwrap(), None, 1 << 20)
            .await
            .unwrap_err();
        assert!(matches!(err, BackupError::MissingRuntimeDb));
    }

    #[tokio::test]
    async fn stage_import_rejects_unknown_and_duplicate_members() {
        let tmp = tempfile::TempDir::new().unwrap();
        let db = tmp.path().join("live.db");
        let pool = crate::db::create_pool(&crate::config::DatabaseConfig {
            path: db.display().to_string(),
            ..Default::default()
        })
        .await
        .unwrap();
        crate::db::run_migrations(&pool).await.unwrap();
        let snap = tmp.path().join("snap.db");
        vacuum_into(&pool, &snap).await.unwrap();
        pool.close().await;
        let dest = tmp.path().join("saturn.db");
        let dest = dest.to_str().unwrap();
        let ok = pack_tar_gz(&[(&snap, RUNTIME_DB_MEMBER)]).unwrap();
        stage_import(ok, dest, None, 64 << 20).await.unwrap();
        for members in [
            vec![
                (snap.as_path(), RUNTIME_DB_MEMBER),
                (snap.as_path(), "extra.db"),
            ],
            vec![
                (snap.as_path(), RUNTIME_DB_MEMBER),
                (snap.as_path(), RUNTIME_DB_MEMBER),
            ],
        ] {
            let bytes = pack_tar_gz(&members).unwrap();
            let err = stage_import(bytes, dest, None, 64 << 20).await.unwrap_err();
            assert!(matches!(err, BackupError::Archive(_)), "{err:?}");
        }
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
        let bytes = export_bundle_bytes(&pool, db_str, None, "default")
            .await
            .unwrap();
        pool.close().await;

        let dest = tempfile::TempDir::new().unwrap();
        let dest_db = dest.path().join("saturn.db");
        let err = stage_import(bytes, dest_db.to_str().unwrap(), None, 64 * 1024 * 1024)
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
        // `seq` is the public ordering/dedup identity: VACUUM renumbering an
        // implicit rowid would shift every seq and orphan
        // `ephemeral_history_snapshot_rowid` references on restore.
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

        let bytes = export_bundle_bytes(&pool, db_str, Some(viz_str), "default")
            .await
            .unwrap();
        pool.close().await;

        let dest = tempfile::TempDir::new().unwrap();
        let dest_db = dest.path().join("saturn.db");
        let dest_db_str = dest_db.to_str().unwrap();
        let dest_viz = dest.path().join("viz.db");
        let dest_viz_str = dest_viz.to_str().unwrap();
        let staged_viz = stage_import(bytes, dest_db_str, Some(dest_viz_str), 64 * 1024 * 1024)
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

    #[test]
    fn failed_second_publish_restores_prior_bundle_before_boot() {
        for (prior_runtime, prior_viz) in
            [(false, false), (true, true), (true, false), (false, true)]
        {
            let tmp = tempfile::TempDir::new().unwrap();
            let runtime = tmp.path().join("saturn.db");
            let viz = tmp.path().join("viz.db");
            let runtime_target = PathBuf::from(import_path(runtime.to_str().unwrap()));
            let viz_target = PathBuf::from(import_path(viz.to_str().unwrap()));
            let runtime_source = tmp.path().join("new-runtime");
            let viz_source = tmp.path().join("new-viz");
            std::fs::write(&runtime, b"live runtime").unwrap();
            std::fs::write(&viz, b"live positions").unwrap();
            std::fs::write(&runtime_source, b"rejected runtime").unwrap();
            std::fs::write(&viz_source, b"rejected positions").unwrap();
            if prior_runtime {
                std::fs::write(&runtime_target, b"accepted runtime").unwrap();
            }
            if prior_viz {
                std::fs::write(&viz_target, b"accepted positions").unwrap();
            }
            let mut calls = 0;
            let result = publish_imports_with(
                &runtime_source,
                &runtime_target,
                Some((&viz_source, viz_target.clone())),
                |source, target| {
                    calls += 1;
                    if calls == 2 {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::PermissionDenied,
                            "injected second publication failure",
                        ));
                    }
                    std::fs::rename(source, target)
                },
                std::fs::File::sync_data,
            );
            assert_eq!(
                result.unwrap_err().kind(),
                std::io::ErrorKind::PermissionDenied
            );
            assert_eq!(calls, 2);
            assert_eq!(std::fs::read(&runtime).unwrap(), b"live runtime");
            assert_eq!(std::fs::read(&viz).unwrap(), b"live positions");
            assert_eq!(runtime_target.exists(), prior_runtime);
            assert_eq!(viz_target.exists(), prior_viz);
            assert_eq!(
                apply_staged(runtime.to_str().unwrap()).unwrap(),
                prior_runtime
            );
            assert_eq!(apply_staged(viz.to_str().unwrap()).unwrap(), prior_viz);
            assert_eq!(
                std::fs::read(&runtime).unwrap(),
                if prior_runtime {
                    b"accepted runtime".as_slice()
                } else {
                    b"live runtime".as_slice()
                }
            );
            assert_eq!(
                std::fs::read(&viz).unwrap(),
                if prior_viz {
                    b"accepted positions".as_slice()
                } else {
                    b"live positions".as_slice()
                }
            );
            assert!(!std::fs::read_dir(tmp.path()).unwrap().any(|entry| entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .contains(".previous-")));
        }
    }

    #[test]
    fn failed_first_publish_leaves_prior_staging_untouched() {
        for prior in [false, true] {
            let tmp = tempfile::TempDir::new().unwrap();
            let runtime = tmp.path().join("saturn.db");
            let viz = tmp.path().join("viz.db");
            let runtime_target = PathBuf::from(import_path(runtime.to_str().unwrap()));
            let viz_target = PathBuf::from(import_path(viz.to_str().unwrap()));
            let runtime_source = tmp.path().join("new-runtime");
            let viz_source = tmp.path().join("new-viz");
            std::fs::write(&runtime_source, b"rejected runtime").unwrap();
            std::fs::write(&viz_source, b"rejected positions").unwrap();
            if prior {
                std::fs::write(&runtime_target, b"accepted runtime").unwrap();
                std::fs::write(&viz_target, b"accepted positions").unwrap();
            }
            let mut calls = 0;
            let result = publish_imports_with(
                &runtime_source,
                &runtime_target,
                Some((&viz_source, viz_target.clone())),
                |_, _| {
                    calls += 1;
                    Err(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        "injected first publication failure",
                    ))
                },
                std::fs::File::sync_data,
            );
            assert!(result.is_err());
            assert_eq!(calls, 1);
            assert_eq!(runtime_target.exists(), prior);
            assert_eq!(viz_target.exists(), prior);
            assert_eq!(apply_staged(runtime.to_str().unwrap()).unwrap(), prior);
            assert_eq!(apply_staged(viz.to_str().unwrap()).unwrap(), prior);
            if prior {
                assert_eq!(std::fs::read(runtime).unwrap(), b"accepted runtime");
                assert_eq!(std::fs::read(viz).unwrap(), b"accepted positions");
            }
            assert!(!std::fs::read_dir(tmp.path()).unwrap().any(|entry| entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .contains(".previous-")));
        }
    }

    #[test]
    fn rollback_copy_sync_failure_leaves_prior_staging_untouched() {
        let tmp = tempfile::tempdir().unwrap();
        let runtime_source = tmp.path().join("runtime.new");
        let viz_source = tmp.path().join("viz.new");
        let runtime_target = tmp.path().join("runtime.import");
        let viz_target = tmp.path().join("viz.import");
        let files: [(&Path, &[u8]); 4] = [
            (&runtime_source, b"new runtime"),
            (&viz_source, b"new positions"),
            (&runtime_target, b"prior runtime"),
            (&viz_target, b"prior positions"),
        ];
        for (path, bytes) in files {
            std::fs::write(path, bytes).unwrap();
        }
        let error = publish_imports_with(
            &runtime_source,
            &runtime_target,
            Some((&viz_source, viz_target.clone())),
            |_, _| panic!("staging must not publish without a usable rollback copy"),
            |copy| {
                assert_eq!(
                    copy.metadata().unwrap().len(),
                    b"prior runtime".len() as u64
                );
                Err(std::io::ErrorKind::StorageFull.into())
            },
        )
        .unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::StorageFull);
        for (path, bytes) in files {
            assert_eq!(std::fs::read(path).unwrap(), bytes);
        }
        assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), files.len());
    }

    #[test]
    fn successful_publish_replaces_prior_bundle_and_removes_rollback_copy() {
        let tmp = tempfile::TempDir::new().unwrap();
        let runtime = tmp.path().join("saturn.db");
        let viz = tmp.path().join("viz.db");
        let runtime_target = PathBuf::from(import_path(runtime.to_str().unwrap()));
        let viz_target = PathBuf::from(import_path(viz.to_str().unwrap()));
        let runtime_source = tmp.path().join("new-runtime");
        let viz_source = tmp.path().join("new-viz");
        std::fs::write(&runtime_source, b"new runtime").unwrap();
        std::fs::write(&viz_source, b"new positions").unwrap();
        std::fs::write(&runtime_target, b"old runtime").unwrap();
        std::fs::write(&viz_target, b"old positions").unwrap();
        assert!(publish_imports_with(
            &runtime_source,
            &runtime_target,
            Some((&viz_source, viz_target)),
            |source, target| std::fs::rename(source, target),
            std::fs::File::sync_data,
        )
        .unwrap());
        assert!(apply_staged(runtime.to_str().unwrap()).unwrap());
        assert!(apply_staged(viz.to_str().unwrap()).unwrap());
        assert_eq!(std::fs::read(runtime).unwrap(), b"new runtime");
        assert_eq!(std::fs::read(viz).unwrap(), b"new positions");
        assert!(!std::fs::read_dir(tmp.path()).unwrap().any(|entry| entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .contains(".previous-")));
    }

    #[tokio::test]
    async fn stage_import_with_unwritable_second_destination_cannot_apply_rejected_runtime() {
        let source = tempfile::TempDir::new().unwrap();
        let db = source.path().join("saturn.db");
        let pool = seed_runtime_db(db.to_str().unwrap()).await;
        let snapshot = source.path().join("snapshot.db");
        vacuum_into(&pool, &snapshot).await.unwrap();
        pool.close().await;
        validate_runtime_db(&snapshot).await.unwrap();
        let db_bytes = std::fs::read(&snapshot).unwrap();
        let encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        let mut tarball = tar::Builder::new(encoder);
        for name in [RUNTIME_DB_MEMBER, VIZ_DB_MEMBER] {
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(tar::EntryType::Regular);
            header.set_size(db_bytes.len() as u64);
            header.set_mode(0o600);
            header.set_cksum();
            tarball
                .append_data(&mut header, name, db_bytes.as_slice())
                .unwrap();
        }
        let bytes = tarball.into_inner().unwrap().finish().unwrap();
        let decoder = flate2::read::GzDecoder::new(bytes.as_slice());
        let mut archive = tar::Archive::new(decoder);
        let mut entries = archive.entries().unwrap();
        for name in [RUNTIME_DB_MEMBER, VIZ_DB_MEMBER] {
            let mut entry = entries.next().unwrap().unwrap();
            assert_eq!(entry.path().unwrap().as_ref(), Path::new(name));
            assert_eq!(entry.size(), db_bytes.len() as u64);
            let mut payload = Vec::new();
            std::io::Read::read_to_end(&mut entry, &mut payload).unwrap();
            assert_eq!(payload, db_bytes);
        }
        assert!(entries.next().is_none());
        let dest = tempfile::TempDir::new().unwrap();
        let runtime = dest.path().join("saturn.db");
        let viz = dest.path().join("missing-parent/viz.db");
        std::fs::write(&runtime, b"live runtime").unwrap();
        let result = stage_import(
            bytes,
            runtime.to_str().unwrap(),
            Some(viz.to_str().unwrap()),
            64 * 1024 * 1024,
        )
        .await;
        assert!(
            matches!(result, Err(BackupError::Io(_))),
            "unexpected stage_import result: {result:?}"
        );
        assert!(!apply_staged(runtime.to_str().unwrap()).unwrap());
        assert_eq!(std::fs::read(runtime).unwrap(), b"live runtime");
        assert!(!apply_staged(viz.to_str().unwrap()).unwrap());
        assert_eq!(std::fs::read_dir(dest.path()).unwrap().count(), 1);
    }

    /// The bundle is one canvas: invites, the host's key fingerprints and
    /// other canvases' registry and member rows stay behind.
    #[tokio::test]
    async fn export_keeps_only_the_exporting_canvas_in_the_registry() {
        let tmp = tempfile::TempDir::new().unwrap();
        let db_str = tmp.path().join("saturn.db").to_str().unwrap().to_string();
        let store = tmp.path().join("user.db").to_str().unwrap().to_string();
        let cfg = DatabaseConfig {
            path: db_str.clone(),
            ..Default::default()
        };
        let pool = crate::db::user_store::open(&cfg, Some(&store), "default")
            .await
            .unwrap();
        let mine = crate::db::create_canvas(&pool, "Mine", "ada")
            .await
            .unwrap();
        let other = crate::db::create_canvas(&pool, "Other", "bob")
            .await
            .unwrap();
        let retired = crate::db::create_canvas(&pool, "Retired", "bob")
            .await
            .unwrap();
        assert!(crate::db::retire_canvas(&pool, &retired.id, "bob")
            .await
            .unwrap());
        sqlx::query("INSERT INTO tool_packages(name,revision,description,input_schema,requirements,idle_since,archive,protected_until)
         VALUES('fixture','digest','example','{}','{}',0,X'11',42)").execute(&pool).await.unwrap();
        for canvas in [&mine, &other] {
            sqlx::query("INSERT INTO tool_pin_notices(id,canvas,agent,body,created_at) VALUES(?,?,'owner','test',42)")
                .bind(&canvas.id).bind(&canvas.id).execute(&pool).await.unwrap();
            sqlx::query("INSERT INTO tool_pins(canvas,agent,revision) VALUES(?,'owner','digest')")
                .bind(&canvas.id)
                .execute(&pool)
                .await
                .unwrap();
            sqlx::query(
                "INSERT INTO us.canvas_invites (token_hash, canvas_id, created_by, created_at, expires_at) \
                 VALUES (?, ?, 'ada', 0, 1)",
            )
            .bind(format!("hash-{}", canvas.id))
            .bind(&canvas.id)
            .execute(&pool)
            .await
            .unwrap();
        }
        let tags = crate::db::user_store::KeyTags::new("credentials-key", "session-secret");
        crate::db::user_store::verify_keys(&pool, &tags, true)
            .await
            .unwrap();

        let bytes = export_bundle_bytes(&pool, &db_str, None, &mine.id)
            .await
            .unwrap();

        let out = tempfile::TempDir::new().unwrap();
        let Members { user, .. } =
            import_archive::unpack(bytes.as_slice(), out.path(), 64 * 1024 * 1024).unwrap();
        let snap = open_readonly(&user.expect("user.db member")).await.unwrap();
        for (sql, expected) in [
            ("SELECT COUNT(*) FROM tool_pins", 1),
            ("SELECT COUNT(*) FROM tool_pin_notices", 1),
            (
                "SELECT protected_until FROM tool_packages WHERE revision='digest'",
                0,
            ),
            ("SELECT COUNT(*) FROM canvas_invites", 0),
            ("SELECT COUNT(*) FROM key_verifier", 0),
            ("SELECT COUNT(*) FROM retired_canvases", 0),
            ("SELECT COUNT(*) FROM canvases", 1),
            ("SELECT COUNT(*) FROM canvas_members", 1),
        ] {
            let found: i64 = sqlx::query_scalar(sql).fetch_one(&snap).await.unwrap();
            assert_eq!(found, expected, "{sql}");
        }
        let kept: (String, String) = sqlx::query_as(
            "SELECT c.id, m.user_id FROM canvases c JOIN canvas_members m ON m.canvas_id = c.id",
        )
        .fetch_one(&snap)
        .await
        .unwrap();
        assert_eq!(kept, (mine.id.clone(), "ada".to_string()));
        snap.close().await;

        // The live store is untouched by the export.
        let live: (i64, i64, i64, i64) = sqlx::query_as(
            "SELECT (SELECT COUNT(*) FROM us.canvases), (SELECT COUNT(*) FROM us.canvas_invites), \
             (SELECT COUNT(*) FROM us.key_verifier), (SELECT COUNT(*) FROM us.retired_canvases)",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(live, (3, 2, 1, 1));
    }
}
