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
    let upload_dir = &state.config.uploads.dir;

    let canonical_upload_dir = match std::fs::canonicalize(upload_dir) {
        Ok(p) => p,
        Err(_) => {
            return error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "config_error",
                "Upload directory not found",
            );
        }
    };

    // Canonicalize to prevent path traversal via ../
    let requested = std::path::Path::new(upload_dir).join(&path);
    let canonical_file = match std::fs::canonicalize(&requested) {
        Ok(p) => p,
        Err(_) => {
            return error_response(StatusCode::NOT_FOUND, "not_found", "File not found");
        }
    };

    if !canonical_file.starts_with(&canonical_upload_dir) {
        return error_response(StatusCode::FORBIDDEN, "access_denied", "Access denied");
    }

    let data = match tokio::fs::read(&canonical_file).await {
        Ok(d) => d,
        Err(_) => {
            return error_response(StatusCode::NOT_FOUND, "not_found", "File not found");
        }
    };

    let mime = mime_guess::from_path(&canonical_file)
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
