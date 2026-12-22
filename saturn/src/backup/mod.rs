//! Canvas export/import: back up/restore the runtime DB (+ visualizer
//! positions and user store) as a `.tar.gz`. Export: `VACUUM INTO` snapshot,
//! then scrub account logins (GitHub, Codex), webhook tokens and host-bound
//! grants; other encrypted credentials ride along inert. Import: validate
//! (integrity + schema ceiling), stage as `*.import`; [`apply_staged`] swaps
//! it in at next boot — no live pool swap.

mod import_archive;
#[cfg(target_os = "linux")]
pub mod import_new;
#[cfg(target_os = "linux")]
mod import_projection;
#[cfg(target_os = "linux")]
mod import_stage;

use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode};
use sqlx::{ConnectOptions, Connection, SqliteConnection, SqlitePool};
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
            let sql = vacuum_into_sql("main", &dest);
            with_file(Path::new(viz), false, async |conn| {
                sqlx::query(&sql).execute(conn).await?;
                Ok(())
            })
            .await?;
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
        let ceiling = Some(crate::db::user_store::LATEST_USER_STORE_MIGRATION_ID);
        with_file(user, false, async |conn| validate(conn, ceiling).await).await?;
        fold_user_tables(&runtime_tmp, user).await?;
    }
    // Scrub on the way IN as well as out: a bundle from an older build, or a
    // hand-edited one, would otherwise pre-arm private-host reach on the
    // importer's network without the importer ever approving it.
    scrub_imported_grants(&runtime_tmp).await?;
    if let Some(ref v) = viz_tmp {
        with_file(v, false, async |conn| validate(conn, None).await).await?;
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
/// Older bundles may predate these tables; receipts stay as replay tombstones.
async fn scrub_canvas_permissions(db: &mut SqliteConnection) -> Result<(), sqlx::Error> {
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
        if has_table(db, "main", table).await? {
            sqlx::query(statement).execute(&mut *db).await?;
        }
    }
    Ok(())
}

async fn has_table(
    db: &mut SqliteConnection,
    schema: &str,
    table: &str,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(&format!(
        "SELECT EXISTS(SELECT 1 FROM {schema}.sqlite_master \
         WHERE type = 'table' AND name = ? COLLATE NOCASE)"
    ))
    .bind(table)
    .fetch_one(db)
    .await
}

/// Runs `f` on one connection to a scratch or uploaded file, then closes it.
/// Writable connections use rollback journaling so no `-wal` sidecar remains.
async fn with_file<T>(
    path: &Path,
    writable: bool,
    f: impl AsyncFnOnce(&mut SqliteConnection) -> Result<T, BackupError>,
) -> Result<T, BackupError> {
    let options = SqliteConnectOptions::new()
        .filename(path)
        .create_if_missing(false);
    let options = if writable {
        options.journal_mode(SqliteJournalMode::Delete)
    } else {
        options.read_only(true)
    };
    let mut conn = options.connect().await?;
    let result = f(&mut conn).await;
    let _ = conn.close().await;
    result
}

async fn scrub_imported_grants(staged: &Path) -> Result<(), BackupError> {
    with_file(staged, true, async |db| {
        // A split bundle can pair a current canvas with older user tables.
        crate::db::scrub_retired_login(db).await?;
        Ok(scrub_canvas_permissions(db).await?)
    })
    .await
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

/// `VACUUM <schema> INTO '<dest>'`. Path is server-controlled but quotes are doubled
/// defensively — `VACUUM INTO` takes a string literal, not a bind parameter.
fn vacuum_into_sql(schema: &str, dest: &Path) -> String {
    let escaped = dest.to_string_lossy().replace('\'', "''");
    format!("VACUUM {schema} INTO '{escaped}'")
}

/// Clears obsolete GitHub OAuth rows, if this snapshot has the table. On a
/// split install it lives in `us`; qualify both queries to avoid fallback.
async fn scrub_obsolete_github_login(
    conn: &mut SqliteConnection,
    schema: &str,
) -> Result<bool, sqlx::Error> {
    if !has_table(conn, schema, "github_connection").await? {
        return Ok(false);
    }
    let deleted = sqlx::query(&format!("DELETE FROM {schema}.github_connection"))
        .execute(conn)
        .await?;
    Ok(deleted.rows_affected() > 0)
}

/// Scrubs secrets from the snapshots. Webhook tokens are URL-as-capability
/// secrets, cleared from both their column and the URL in config. This cannot
/// reach secrets hand-authored into free-form config.
async fn scrub_plaintext_secrets(
    snapshot: &Path,
    user_snapshot: Option<&Path>,
    canvas_id: &str,
) -> Result<(), BackupError> {
    with_file(snapshot, true, async |conn| {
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
        // Pre-user-store copies of the moved tables hold the same secrets.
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
            let name = table.replace('"', "\"\"");
            sqlx::query(&format!("DROP TABLE main.\"{name}\""))
                .execute(&mut *conn)
                .await?;
        }
        let removed_main_login = scrub_obsolete_github_login(conn, "main").await?;
        // Private-host grants and approvals belong to one human's own network.
        scrub_canvas_permissions(conn).await?;
        // Pins to managed models go before their providers, or the restored
        // canvas would dispatch them on a BYOK key.
        let orphaned: Vec<String> = sqlx::query_scalar(
            "SELECT p.wire_protocol || '::' || m.model_id FROM custom_models m \
             JOIN custom_providers p ON m.provider_id = p.id WHERE p.managed_by IS NOT NULL",
        )
        .fetch_all(&mut *conn)
        .await?;
        crate::db::unpin_models(&mut *conn, &orphaned).await?;
        // Credentials and capabilities bound to this instance.
        let mut cleared = vec![
            "DELETE FROM github_installation",
            "DELETE FROM github_repo_pool",
            "DELETE FROM github_agent_repo",
            "DELETE FROM github_app",
            "DELETE FROM github_pat",
            "DELETE FROM codex_auth",
            "DELETE FROM custom_providers WHERE managed_by IS NOT NULL",
            "UPDATE integrations SET webhook_token = NULL WHERE webhook_token IS NOT NULL",
            "UPDATE integrations SET config = json_remove(config, '$.url') WHERE kind = 'webhook'",
            // Invocation holds are live state of this process, not the bundle.
            "UPDATE tool_packages SET protected_until=0 WHERE protected_until!=0",
        ];
        // Row deletes fire tool_last_detach, starting the final-detach window.
        let mut other_canvases = vec![
            "DELETE FROM tool_pin_notices WHERE canvas != ?",
            "DELETE FROM tool_pins WHERE canvas != ?",
        ];
        if user_snapshot.is_some() {
            scrub_obsolete_github_login(conn, "us").await?;
            // The bundle is one canvas: other canvases' rows, invites, import
            // receipts and this host's key fingerprints stay behind.
            cleared.extend([
                "DELETE FROM us.canvas_invites",
                "DELETE FROM us.key_verifier",
                "DELETE FROM us.retired_canvases",
                "DELETE FROM us.canvas_import_receipts",
            ]);
            other_canvases.extend([
                "DELETE FROM us.canvas_members WHERE canvas_id != ?",
                "DELETE FROM us.canvases WHERE id != ?",
            ]);
        }
        for sql in cleared {
            sqlx::query(sql).execute(&mut *conn).await?;
        }
        for sql in other_canvases {
            sqlx::query(sql).bind(canvas_id).execute(&mut *conn).await?;
        }
        // Repo scope and approved binary paths are bound to this host.
        for key in [
            crate::db::REPO_SCOPE_KEY,
            crate::mcp::command_allowlist::SETTING_KEY,
        ] {
            sqlx::query("DELETE FROM settings WHERE key = ?")
                .bind(key)
                .execute(&mut *conn)
                .await?;
        }
        // Deleted rows and dropped tables leave bytes in the file.
        if removed_main_login || !legacy.is_empty() {
            sqlx::query("VACUUM main").execute(&mut *conn).await?;
        }
        if user_snapshot.is_some() {
            sqlx::query("VACUUM us").execute(&mut *conn).await?;
        }
        Ok(())
    })
    .await
}

/// Puts a bundle's user-store tables back into its runtime DB, where a
/// pre-user-store bundle already has them. Boot then adopts both kinds the
/// same way: into the host's user store, never over identity or credentials
/// that are already there. A table the runtime DB still carries wins.
async fn fold_user_tables(runtime: &Path, user: &Path) -> Result<(), BackupError> {
    with_file(runtime, true, async |conn| {
        sqlx::query("ATTACH DATABASE ? AS bundle")
            .bind(user.to_string_lossy().as_ref())
            .execute(&mut *conn)
            .await?;
        for table in crate::db::user_store::moved_tables() {
            if !has_table(conn, "bundle", table).await? || has_table(conn, "main", table).await? {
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
        Ok(())
    })
    .await
}

async fn validate_runtime_db(path: &Path) -> Result<(), BackupError> {
    with_file(path, false, async |conn| {
        validate(conn, Some(crate::db::LATEST_MIGRATION_ID)).await?;
        // A real runtime DB has the agents table.
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM agents")
            .fetch_one(conn)
            .await
            .map_err(|_| BackupError::IntegrityFailed)?;
        Ok(())
    })
    .await
}

/// Integrity check, then the schema ceiling when one applies.
async fn validate(conn: &mut SqliteConnection, ceiling: Option<i64>) -> Result<(), BackupError> {
    let row: String = sqlx::query_scalar("PRAGMA integrity_check")
        .fetch_one(&mut *conn)
        .await
        .map_err(|_| BackupError::IntegrityFailed)?;
    if row != "ok" {
        return Err(BackupError::IntegrityFailed);
    }
    let Some(max) = ceiling else {
        return Ok(());
    };
    // Missing schema_migrations reads as 0; migrations run forward at boot.
    let found: i64 = sqlx::query_scalar("SELECT COALESCE(MAX(id), 0) FROM schema_migrations")
        .fetch_one(conn)
        .await
        .unwrap_or(0);
    if found > max {
        return Err(BackupError::SchemaTooNew { found, max });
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
