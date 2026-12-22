//! Canvas export / import endpoints.
//!
//! `GET /canvas/export` streams a `.tar.gz` (scrubbed runtime DB + opaque
//! positions DB). `POST /canvas/import` validates and stages such an archive,
//! then exits the process so the next boot loads it cleanly (no live pool
//! hot-swap) — a Fly machine restart, or locally restarting both the runtime
//! and the visualizer server (staged positions live in its separate DB).

use super::{ApiError, AppState};
use crate::backup::{self, BackupError};
use axum::extract::{DefaultBodyLimit, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Extension, Router};
use std::fs::File;
use std::io;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncSeekExt, AsyncWriteExt};
use tokio::sync::Semaphore;

use multipart::{CanvasField, CanvasMultipart, CanvasMultipartError};

/// Exit code for a post-import restart; must match `IMPORT_RESTART_CODE` in
/// `docker/entrypoint.sh`, which relaunches the stack in place.
const IMPORT_RESTART_EXIT_CODE: i32 = 75;

/// Grace window before exit so the 200 response flushes before socket drop.
const RESTART_DELAY: Duration = Duration::from_millis(750);

/// Keeps the same minimum throughput for the larger self-host upload cap.
fn upload_deadline(max_bytes: u64) -> Duration {
    Duration::from_secs(300 * max_bytes.div_ceil(512 * 1024 * 1024).clamp(1, 4))
}

#[cfg(target_os = "linux")]
mod import_new;
mod multipart;

pub fn routes() -> Router<AppState> {
    let routes = Router::new().route(
        "/canvas/import",
        // A runtime can stage at most one in-place restore before it restarts.
        post(import_canvas).layer(Extension(Arc::new(Semaphore::new(1)))),
    );
    #[cfg(target_os = "linux")]
    let routes = routes.route("/canvases/import", post(import_new::import_as_new));
    routes
        // Archive bytes and multipart framing have independent limits.
        .layer(DefaultBodyLimit::disable())
        .route("/canvas/export", get(export_canvas))
}

async fn export_canvas(State(state): State<AppState>) -> Result<Response, ApiError> {
    let database = &state.config.database;
    let (spool, len) = backup::export_bundle(
        &state.pool,
        &database.path,
        database.viz_path.as_deref(),
        &state.config.paths.canvas_id,
    )
    .await
    .map_err(|error| match error {
        BackupError::Io(error) if backup::io_storage_full(&error) => insufficient_storage(),
        BackupError::Sqlx(error) if backup::sqlite_storage_full(&error) => insufficient_storage(),
        e => {
            tracing::error!(error = %e, "canvas export failed");
            ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "export_failed",
                "Failed to build canvas export",
            )
        }
    })?;
    let filename = format!(
        "saturn-canvas-{}.tar.gz",
        chrono::Utc::now().format("%Y%m%d-%H%M%S")
    );
    Ok((
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "application/gzip".to_string()),
            (header::CONTENT_LENGTH, len.to_string()),
            (
                header::CONTENT_DISPOSITION,
                format!("attachment; filename=\"{filename}\""),
            ),
        ],
        axum::body::Body::from_stream(tokio_util::io::ReaderStream::with_capacity(
            tokio::fs::File::from_std(spool),
            64 * 1024,
        )),
    )
        .into_response())
}

async fn import_canvas(
    State(state): State<AppState>,
    Extension(restore_slot): Extension<Arc<Semaphore>>,
    multipart: CanvasMultipart,
) -> Result<Response, ApiError> {
    let Ok(permit) = restore_slot.try_acquire_owned() else {
        return Err(ApiError::conflict(
            "import_busy",
            "Another canvas restore is running. Try again shortly.",
        ));
    };
    let db_path = &state.config.database.path;
    let max = state.config.canvas_import_upload_limit() as u64;
    let input = tokio::time::timeout(upload_deadline(max), spool_restore(multipart, db_path, max))
        .await
        .map_err(|_| upload_timeout())??;
    // Keep the slot until staging finishes, even if the client disconnects.
    // On success no other request can replace the accepted files before reboot.
    let task = tokio::spawn(async move {
        let response = stage_and_restart(state, input).await;
        if response.status().is_success() {
            permit.forget();
        }
        response
    });
    task.await
        .map_err(|error| BackupError::Io(io::Error::other(error)).into())
}

async fn spool_restore(
    mut multipart: CanvasMultipart,
    db_path: &str,
    max: u64,
) -> Result<File, ApiError> {
    let mut field = multipart
        .next_field()
        .await
        .map_err(|error| upload_parse_error(error, max))?
        .filter(|field| field.name() == Some("file"))
        .ok_or_else(|| {
            ApiError::bad_request("no_file", "Provide one archive file in the file field")
        })?;
    let dir = Path::new(db_path)
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
        .to_path_buf();
    let (volume, input) = tokio::task::spawn_blocking(move || {
        // An anonymous spool stays on the DB volume and is discarded on error,
        // cancellation, or process exit, even if a blocking write completes late.
        Ok::<_, io::Error>((File::open(&dir)?, tempfile::tempfile_in(&dir)?))
    })
    .await
    .map_err(io::Error::other)
    .and_then(|spooled| spooled)
    .map_err(BackupError::Io)?;
    let mut output = tokio::fs::File::from_std(input);
    write_file(&mut field, &volume, &mut output, max, |_| {}).await?;
    drop(field);
    if multipart
        .next_field()
        .await
        .map_err(|error| upload_parse_error(error, max))?
        .is_some()
    {
        return Err(ApiError::bad_request(
            "multipart_error",
            "Provide exactly one archive file",
        ));
    }
    // Catch a delayed allocation failure before any archive validation.
    output.sync_data().await.map_err(BackupError::Io)?;
    output.rewind().await.map_err(BackupError::Io)?;
    Ok(output.into_std().await)
}

async fn stage_and_restart(state: AppState, input: File) -> Response {
    let database = &state.config.database;
    let max = state.config.canvas_import_expanded_limit();
    match backup::stage_import_reader(input, &database.path, database.viz_path.as_deref(), max)
        .await
    {
        Ok(staged_viz) => {
            tracing::warn!(
                staged_positions = staged_viz,
                "canvas import staged — restarting to apply"
            );
            // Respond, then exit after the grace so the client sees success.
            tokio::spawn(async {
                tokio::time::sleep(RESTART_DELAY).await;
                std::process::exit(IMPORT_RESTART_EXIT_CODE);
            });
            let body = serde_json::json!({
                "status": "restarting",
                "staged_positions": staged_viz,
            });
            (
                StatusCode::OK,
                [(header::CONTENT_TYPE, "application/json")],
                body.to_string(),
            )
                .into_response()
        }
        Err(e) => ApiError::from(e).into_response(),
    }
}

async fn write_file(
    field: &mut CanvasField<'_>,
    volume: &File,
    output: &mut tokio::fs::File,
    max: u64,
    mut observe: impl FnMut(&[u8]),
) -> Result<(), ApiError> {
    let mut len = 0u64;
    let mut credit = 0usize;
    while let Some(chunk) = field
        .chunk()
        .await
        .map_err(|error| upload_parse_error(error, max))?
    {
        len = len.saturating_add(chunk.len() as u64);
        if len > max {
            return Err(upload_too_large(max));
        }
        if chunk.is_empty() {
            continue;
        }
        if credit < chunk.len() {
            credit = backup::staging_write_credit(volume).map_err(BackupError::Io)?;
            if credit < chunk.len() {
                return Err(insufficient_storage());
            }
        }
        credit -= chunk.len();
        observe(&chunk);
        output.write_all(&chunk).await.map_err(BackupError::Io)?;
    }
    output.flush().await.map_err(BackupError::Io)?;
    Ok(())
}

fn upload_parse_error(error: CanvasMultipartError, max: u64) -> ApiError {
    if matches!(error, CanvasMultipartError::Framing) {
        ApiError::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            "multipart_too_large",
            "Canvas upload form framing exceeds 16 KiB",
        )
    } else if error.status() == StatusCode::PAYLOAD_TOO_LARGE {
        upload_too_large(max)
    } else {
        ApiError::bad_request("multipart_error", "Could not read the import upload")
    }
}

fn upload_timeout() -> ApiError {
    ApiError::new(
        StatusCode::REQUEST_TIMEOUT,
        "import_upload_timeout",
        "Canvas upload timed out",
    )
}

fn upload_too_large(cap: u64) -> ApiError {
    ApiError::new(
        StatusCode::PAYLOAD_TOO_LARGE,
        "archive_too_large",
        format!("Compressed canvas upload exceeds the upload limit ({cap} bytes)"),
    )
}

fn insufficient_storage() -> ApiError {
    ApiError::new(
        StatusCode::INSUFFICIENT_STORAGE,
        "insufficient_storage",
        "Not enough free space on the canvas storage volume. Free disk space or grow the volume, then retry.",
    )
}

impl From<BackupError> for ApiError {
    fn from(e: BackupError) -> Self {
        let (status, code, message) = match e {
            BackupError::MissingRuntimeDb => (
                StatusCode::BAD_REQUEST,
                "invalid_archive",
                "Archive is missing the saturn.db member — not a Saturn canvas export".into(),
            ),
            BackupError::Archive(_) => (
                StatusCode::BAD_REQUEST,
                "invalid_archive",
                "File is not a valid canvas export archive".into(),
            ),
            BackupError::IntegrityFailed => (
                StatusCode::BAD_REQUEST,
                "corrupt_database",
                "Uploaded database failed its integrity check".into(),
            ),
            BackupError::SchemaTooNew { found, max } => (
                StatusCode::BAD_REQUEST,
                "schema_too_new",
                format!(
                    "Export is from a newer Saturn (schema v{found} > supported v{max}); upgrade first"
                ),
            ),
            BackupError::ExpandedTooLarge { cap } => (
                StatusCode::PAYLOAD_TOO_LARGE,
                "file_too_large",
                format!("Expanded canvas archive exceeds the expanded size limit ({cap} bytes)"),
            ),
            BackupError::TooLarge { cap } => (
                StatusCode::PAYLOAD_TOO_LARGE,
                "projection_too_large",
                format!("Archive data exceeds an import limit ({cap} bytes)"),
            ),
            BackupError::InsufficientStorage => return insufficient_storage(),
            BackupError::Io(ref error) if backup::io_storage_full(error) => {
                return insufficient_storage()
            }
            BackupError::Sqlx(ref error) if backup::sqlite_storage_full(error) => {
                return insufficient_storage()
            }
            BackupError::Io(_) | BackupError::Sqlx(_) => {
                tracing::error!(error = %e, "canvas import failed");
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "import_failed",
                    "Failed to stage canvas import".into(),
                )
            }
        };
        ApiError::new(status, code, message)
    }
}
