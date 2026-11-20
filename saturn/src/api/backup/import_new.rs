use super::{error_response, import_error, AppState};
use crate::api::{auth::CurrentUser, canvases};
use crate::backup::import_new::{self, ImportError, Upload};
use crate::db;
use axum::extract::{Multipart, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use sha2::{Digest, Sha256};
use std::os::unix::fs::OpenOptionsExt;
use std::time::Duration;
use tokio::io::AsyncWriteExt;

pub(super) async fn import_as_new(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    headers: HeaderMap,
    multipart: Multipart,
) -> Response {
    let Some(key) = headers
        .get("idempotency-key")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| uuid::Uuid::parse_str(value).ok())
        .filter(|key| !key.is_nil())
    else {
        return error_response(
            StatusCode::BAD_REQUEST,
            "invalid_import_key",
            "Import requires a request ID",
        );
    };
    let key = key.to_string();
    match db::user_store::is_attached(&state.pool).await {
        Ok(true) => {}
        Ok(false) => return unavailable(),
        Err(error) => return crate::api::db_error(error),
    }
    match db::may_create_canvas(&state.pool, &user.id).await {
        Ok(true) => {}
        Ok(false) => return publication_error(ImportError::Denied),
        Err(error) => return crate::api::db_error(error),
    }
    match import_new::run_owned(run_import(state, user.id, key, multipart)).await {
        Ok(response) => response,
        Err(error) => publication_error(ImportError::Io(std::io::Error::other(error))),
    }
}

async fn run_import(
    state: AppState,
    creator: String,
    key: String,
    multipart: Multipart,
) -> Response {
    let upload = match Upload::start(&state.config, &state.pool).await {
        Ok(Some(upload)) => upload,
        Ok(None) => return unavailable(),
        Err(error) => return publication_error(error),
    };
    // Open the path before the timed stream. If the timeout drops an async
    // write, it can still target only this old inode, not a reused path.
    let output = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(upload.archive_path());
    let output = match output {
        Ok(output) => tokio::fs::File::from_std(output),
        Err(error) => {
            let _ = upload.clear(&state.pool).await;
            return publication_error(ImportError::Io(error));
        }
    };
    let max = state.config.database.import_max_bytes as u64;
    let body =
        tokio::time::timeout(Duration::from_secs(300), read_body(multipart, output, max)).await;
    let (name, hash) = match body {
        Ok(Ok(body)) => body,
        result => {
            if let Err(error) = upload.clear(&state.pool).await {
                tracing::warn!(%error, "canvas import upload scratch cleanup pending");
            }
            return match result {
                Err(_) => error_response(
                    StatusCode::REQUEST_TIMEOUT,
                    "import_upload_timeout",
                    "Canvas upload timed out",
                ),
                Ok(Err(response)) => response,
                Ok(Ok(_)) => unreachable!(),
            };
        }
    };
    let request = import_new::Request {
        creator: &creator,
        source_canvas: &state.config.paths.canvas_id,
        key: &key,
        name: &name,
        archive_sha256: &hash,
        max_bytes: max,
    };
    match upload.finish(&state.pool, request).await {
        Ok(result) => {
            let canvas = result.canvas;
            let status = if result.created {
                StatusCode::CREATED
            } else {
                StatusCode::OK
            };
            (status, Json(serde_json::json!({"id": canvas.id, "name": canvas.name, "path": canvas.path()}))).into_response()
        }
        Err(error) => publication_error(error),
    }
}

async fn read_body(
    mut multipart: Multipart,
    mut output: tokio::fs::File,
    max: u64,
) -> Result<(String, String), Response> {
    use axum::extract::multipart::MultipartError;
    fn invalid_body(error: MultipartError) -> Response {
        if error.status() == StatusCode::PAYLOAD_TOO_LARGE {
            return too_large();
        }
        error_response(
            StatusCode::BAD_REQUEST,
            "invalid_archive",
            "Could not read the import upload",
        )
    }
    fn too_large() -> Response {
        error_response(
            StatusCode::PAYLOAD_TOO_LARGE,
            "archive_too_large",
            "Canvas archive exceeds the upload limit",
        )
    }
    let mut name = None;
    let mut hash = None;
    while let Some(mut field) = multipart.next_field().await.map_err(invalid_body)? {
        match field.name() {
            Some("name") if name.is_none() => {
                let mut bytes = Vec::new();
                while let Some(chunk) = field.chunk().await.map_err(invalid_body)? {
                    if bytes.len().saturating_add(chunk.len()) > 1024 {
                        return Err(canvases::invalid_name());
                    }
                    bytes.extend_from_slice(&chunk);
                }
                name = Some(
                    std::str::from_utf8(&bytes)
                        .ok()
                        .and_then(canvases::validated_name)
                        .ok_or_else(canvases::invalid_name)?
                        .to_owned(),
                );
            }
            Some("file") if hash.is_none() => {
                let mut length = 0u64;
                let mut sha = Sha256::new();
                while let Some(chunk) = field.chunk().await.map_err(invalid_body)? {
                    length = length.saturating_add(chunk.len() as u64);
                    if length > max {
                        return Err(too_large());
                    }
                    sha.update(&chunk);
                    output
                        .write_all(&chunk)
                        .await
                        .map_err(|error| publication_error(ImportError::Io(error)))?;
                }
                output
                    .flush()
                    .await
                    .map_err(|error| publication_error(ImportError::Io(error)))?;
                hash = Some(hex::encode(sha.finalize()));
            }
            _ => {
                return Err(error_response(
                    StatusCode::BAD_REQUEST,
                    "invalid_archive",
                    "Provide one canvas name and one archive file",
                ))
            }
        }
    }
    let name = name.ok_or_else(canvases::invalid_name)?;
    let hash = hash.ok_or_else(|| {
        error_response(
            StatusCode::BAD_REQUEST,
            "invalid_archive",
            "Choose a canvas archive file",
        )
    })?;
    Ok((name, hash))
}

fn unavailable() -> Response {
    error_response(
        StatusCode::NOT_FOUND,
        "canvases_unavailable",
        "This runtime cannot create a separate canvas",
    )
}

fn publication_error(error: ImportError) -> Response {
    match error {
        ImportError::Busy => error_response(
            StatusCode::CONFLICT,
            "import_busy",
            "Another canvas import is running. Try again shortly.",
        ),
        ImportError::Conflict => error_response(
            StatusCode::CONFLICT,
            "import_conflict",
            "This request was already used for a different or removed canvas",
        ),
        ImportError::Limit => error_response(
            StatusCode::CONFLICT,
            "canvas_limit",
            "This host has reached its canvas limit",
        ),
        ImportError::Denied => error_response(
            StatusCode::FORBIDDEN,
            "not_canvas_member",
            "Only member sessions may create a canvas",
        ),
        ImportError::Archive(error) => import_error(error),
        ImportError::Db(error) => crate::api::db_error(error),
        ImportError::Io(error) => {
            tracing::warn!(%error, "new canvas publication could not be confirmed");
            error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "import_unconfirmed",
                "Canvas import was not confirmed. Retry the same request.",
            )
        }
    }
}
