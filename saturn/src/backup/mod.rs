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
        (
            "authorization_callbacks",
            "DELETE FROM main.authorization_callbacks",
        ),
        (
            "authorization_links",
            "DELETE FROM main.authorization_links",
        ),
        (
            "authorization_turns",
            "DELETE FROM main.authorization_turns",
        ),
        (
            "authorization_inputs",
            "DELETE FROM main.authorization_inputs",
        ),
        (
            "authorization_history",
            "DELETE FROM main.authorization_history",
        ),
        (
            "authorization_conversation",
            "DELETE FROM main.authorization_conversation",
        ),
        (
            "authorization_global",
            "DELETE FROM main.authorization_global",
        ),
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
        // A split bundle can pair a current canvas with older user tables.
        crate::db::scrub_retired_login(&mut db).await?;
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
mod tests;
