//! File serving endpoint for uploaded binary content.

use super::{error_response, AppState};
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;

pub fn routes() -> Router<AppState> {
    Router::new().route("/files/{*path}", get(serve_file))
}

async fn serve_file(State(state): State<AppState>, Path(path): Path<String>) -> Response {
    let root = std::path::PathBuf::from(&state.config.uploads.dir);
    let requested = root.join(&path);
    // Resolve and open the regular inode in one worker-scoped operation. Do
    // not canonicalize here and later reopen a mutable pathname as core.
    let data = match crate::tools::agent_fs::with_agent_fs(None, move || {
        crate::tools::agent_fs::read_upload(&root, &requested)
    })
    .await
    {
        Ok(Ok(data)) => data,
        Ok(Err(error)) if super::uploads::unsafe_upload_path(&error) => {
            return error_response(StatusCode::FORBIDDEN, "access_denied", "Access denied");
        }
        Ok(Err(_)) => {
            return error_response(StatusCode::NOT_FOUND, "not_found", "File not found");
        }
        Err(error) => {
            tracing::error!(%error, "upload read worker scope failed");
            return error_response(StatusCode::FORBIDDEN, "access_denied", "Access denied");
        }
    };

    let mime = mime_guess::from_path(&path)
        .first_or_octet_stream()
        .to_string();

    (
        StatusCode::OK,
        [
            (axum::http::header::CONTENT_TYPE, mime),
            (
                axum::http::header::CACHE_CONTROL,
                "private, max-age=86400".to_string(),
            ),
            (
                axum::http::header::CONTENT_DISPOSITION,
                "attachment".to_string(),
            ),
            (
                axum::http::header::X_CONTENT_TYPE_OPTIONS,
                "nosniff".to_string(),
            ),
        ],
        data,
    )
        .into_response()
}
