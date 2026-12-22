//! File serving endpoint for uploaded binary content.

use super::{ApiError, AppState};
use axum::extract::{Path, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;

pub fn routes() -> Router<AppState> {
    Router::new().route("/files/{*path}", get(serve_file))
}

async fn serve_file(
    State(state): State<AppState>,
    Path(path): Path<String>,
) -> Result<Response, ApiError> {
    let root = std::path::PathBuf::from(&state.config.uploads.dir);
    let requested = root.join(&path);
    let denied = || ApiError::new(StatusCode::FORBIDDEN, "access_denied", "Access denied");
    // Resolve and open the regular inode in one worker-scoped operation. Do
    // not canonicalize here and later reopen a mutable pathname as core.
    let data = match crate::tools::agent_fs::with_agent_fs(None, move || {
        crate::tools::agent_fs::read_upload(&root, &requested)
    })
    .await
    {
        Ok(Ok(data)) => data,
        Ok(Err(error)) if super::uploads::unsafe_upload_path(&error) => return Err(denied()),
        Ok(Err(_)) => return Err(ApiError::not_found("not_found", "File not found")),
        Err(error) => {
            tracing::error!(%error, "upload read worker scope failed");
            return Err(denied());
        }
    };
    let mime = mime_guess::from_path(&path).first_or_octet_stream();
    let headers = [
        (header::CONTENT_TYPE, mime.as_ref()),
        (header::CACHE_CONTROL, "private, max-age=86400"),
        (header::CONTENT_DISPOSITION, "attachment"),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
    ];
    Ok((headers, data).into_response())
}
