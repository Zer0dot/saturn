//! Canvas export / import endpoints.
//!
//! `GET /canvas/export` streams a `.tar.gz` (scrubbed runtime DB + opaque
//! positions DB). `POST /canvas/import` accepts such an archive, validates and
//! stages it, then exits the process so the next boot loads the imported state
//! cleanly (no live hot-swap of an open pool). On hosted Fly tenants the
//! supervised non-zero exit triggers an automatic machine restart; locally the
//! operator restarts the runtime (and the visualizer server, for positions).

use super::{error_response, AppState};
use crate::backup::{self, BackupError};
use axum::extract::{DefaultBodyLimit, Multipart, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::Router;
use std::time::Duration;

/// Exit code that requests a post-import restart. The Docker entrypoint
/// recognizes it and relaunches the process stack in-place (so the staged
/// import applies on the next boot) regardless of the container's restart
/// policy; on Fly the non-zero exit also restarts the Machine. Outside Docker
/// (bare `cargo run` / binary self-host) there's no supervisor — the operator
/// restarts. Keep in sync with `IMPORT_RESTART_CODE` in `docker/entrypoint.sh`.
const IMPORT_RESTART_EXIT_CODE: i32 = 75;

/// Grace window before exiting, so the 200 response flushes to the client
/// before the socket drops.
const RESTART_DELAY: Duration = Duration::from_millis(750);

pub fn routes(import_max_bytes: usize) -> Router<AppState> {
    Router::new()
        .route("/canvas/export", get(export_canvas))
        .route("/canvas/import", post(import_canvas))
        // Override the global 1MB `/api/v1` ceiling for these routes — a full
        // DB with history is far larger. (export carries no request body.)
        .layer(DefaultBodyLimit::max(import_max_bytes))
}

async fn export_canvas(State(state): State<AppState>) -> Response {
    let db_path = state.config.database.path.clone();
    let viz_path = state.config.database.viz_path.clone();
    let bytes = match backup::export_bundle(&state.pool, &db_path, viz_path.as_deref()).await {
        Ok(b) => b,
        Err(e) => {
            tracing::error!(error = %e, "canvas export failed");
            return error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "export_failed",
                "Failed to build canvas export",
            );
        }
    };
    let filename = format!(
        "saturn-canvas-{}.tar.gz",
        chrono::Utc::now().format("%Y%m%d-%H%M%S")
    );
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "application/gzip".to_string()),
            (
                header::CONTENT_DISPOSITION,
                format!("attachment; filename=\"{filename}\""),
            ),
        ],
        bytes,
    )
        .into_response()
}

async fn import_canvas(State(state): State<AppState>, mut multipart: Multipart) -> Response {
    let field = match multipart.next_field().await {
        Ok(Some(f)) => f,
        Ok(None) => {
            return error_response(
                StatusCode::BAD_REQUEST,
                "no_file",
                "No file field in multipart request",
            )
        }
        Err(e) => {
            return error_response(
                StatusCode::BAD_REQUEST,
                "multipart_error",
                &format!("Failed to parse multipart: {e}"),
            )
        }
    };
    let bytes = match field.bytes().await {
        Ok(b) => b,
        Err(e) => {
            return error_response(
                StatusCode::BAD_REQUEST,
                "read_error",
                &format!("Failed to read upload: {e}"),
            )
        }
    };

    let db_path = state.config.database.path.clone();
    let viz_path = state.config.database.viz_path.clone();
    let max = state.config.database.import_max_bytes as u64;
    match backup::stage_import(&bytes, &db_path, viz_path.as_deref(), max).await {
        Ok(staged_viz) => {
            tracing::warn!(
                staged_positions = staged_viz,
                "canvas import staged — restarting to apply"
            );
            // Respond first, then exit after a short grace period so the
            // client learns the import succeeded and can show a reconnecting
            // state. The staged file applies on the next boot.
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
        Err(e) => import_error(e),
    }
}

fn import_error(e: BackupError) -> Response {
    match e {
        BackupError::MissingRuntimeDb => error_response(
            StatusCode::BAD_REQUEST,
            "invalid_archive",
            "Archive is missing the saturn.db member — not a Saturn canvas export",
        ),
        BackupError::Archive(_) => error_response(
            StatusCode::BAD_REQUEST,
            "invalid_archive",
            "File is not a valid canvas export archive",
        ),
        BackupError::IntegrityFailed => error_response(
            StatusCode::BAD_REQUEST,
            "corrupt_database",
            "Uploaded database failed its integrity check",
        ),
        BackupError::SchemaTooNew { found, max } => error_response(
            StatusCode::BAD_REQUEST,
            "schema_too_new",
            &format!(
                "Export is from a newer Saturn (schema v{found} > supported v{max}); upgrade first"
            ),
        ),
        BackupError::TooLarge { cap } => error_response(
            StatusCode::PAYLOAD_TOO_LARGE,
            "file_too_large",
            &format!("Archive exceeds the maximum size ({cap} bytes)"),
        ),
        BackupError::Io(_) | BackupError::Sqlx(_) => {
            tracing::error!(error = %e, "canvas import failed");
            error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "import_failed",
                "Failed to stage canvas import",
            )
        }
    }
}
