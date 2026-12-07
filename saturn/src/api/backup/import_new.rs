use super::{
    error_response, import_error, insufficient_storage, sync_upload, upload_deadline,
    upload_parse_error, upload_timeout, write_file, AppState, CanvasMultipart,
};
use crate::api::{auth::CurrentUser, canvases};
use crate::backup::{
    self,
    import_new::{self, ImportError, Upload},
};
use crate::db;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use sha2::{Digest, Sha256};
use std::os::unix::fs::OpenOptionsExt;

pub(super) async fn import_as_new(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    headers: HeaderMap,
    multipart: CanvasMultipart,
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
    multipart: CanvasMultipart,
) -> Response {
    let upload = match Upload::start(&state.config, &state.pool).await {
        Ok(Some(upload)) => upload,
        Ok(None) => return unavailable(),
        Err(error) => return publication_error(error),
    };
    // Open the path before the timed stream. If the timeout drops an async
    // write, it can still target only this old inode, not a reused path.
    let archive = upload.archive_path();
    let output = (|| {
        let volume = std::fs::File::open(archive.parent().expect("staging directory"))?;
        let output = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&archive)?;
        Ok::<_, std::io::Error>((volume, tokio::fs::File::from_std(output)))
    })();
    let (volume, output) = match output {
        Ok(output) => output,
        Err(error) => {
            let _ = upload.clear(&state.pool).await;
            return publication_error(ImportError::Io(error));
        }
    };
    let max = state.config.canvas_import_upload_limit() as u64;
    let body = tokio::time::timeout(
        upload_deadline(max),
        read_body(multipart, volume, output, max),
    )
    .await;
    let (name, hash) = match body {
        Ok(Ok(body)) => body,
        result => {
            if let Err(error) = upload.clear(&state.pool).await {
                tracing::warn!(%error, "canvas import upload scratch cleanup pending");
            }
            return match result {
                Err(_) => upload_timeout(),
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
        max_expanded_bytes: state.config.canvas_import_expanded_limit(),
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
    mut multipart: CanvasMultipart,
    volume: std::fs::File,
    mut output: tokio::fs::File,
    max: u64,
) -> Result<(String, String), Response> {
    let mut name = None;
    let mut hash = None;
    while let Some(mut field) = multipart
        .next_field()
        .await
        .map_err(|error| upload_parse_error(error, max))?
    {
        match field.name() {
            Some("name") if name.is_none() => {
                let mut bytes = Vec::new();
                while let Some(chunk) = field
                    .chunk()
                    .await
                    .map_err(|error| upload_parse_error(error, max))?
                {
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
                let mut sha = Sha256::new();
                write_file(&mut field, &volume, &mut output, max, |chunk| {
                    sha.update(chunk)
                })
                .await?;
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
    sync_upload(&output).await?;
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
        ImportError::Db(error) if backup::sqlite_storage_full(&error) => insufficient_storage(),
        ImportError::Db(error) => crate::api::db_error(error),
        ImportError::Io(error) if backup::io_storage_full(&error) => insufficient_storage(),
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

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::extract::{FromRequest, Request};
    use bytes::Bytes;
    use futures::stream;

    #[tokio::test]
    async fn new_canvas_upload_streams_exact_file_and_name_in_either_order() {
        const NAME: &[u8] =
            b"--BOUNDARY\r\nContent-Disposition: form-data; name=\"name\"\r\n\r\nRestored\r\n";
        const FILE: &[u8] =
            b"--BOUNDARY\r\nContent-Disposition: form-data; name=\"file\"\r\n\r\narchive bytes\r\n";
        let archive = b"archive bytes";
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("bundle.tar.gz");
        for fields in [[NAME, FILE], [FILE, NAME]] {
            let bytes = Bytes::from([fields[0], fields[1], b"--BOUNDARY--\r\n"].concat());
            let body = Body::from_stream(stream::iter(
                (0..bytes.len()).map(move |i| Ok::<_, std::io::Error>(bytes.slice(i..i + 1))),
            ));
            let request = Request::post("/canvases/import")
                .header("content-type", "multipart/form-data; boundary=BOUNDARY")
                .body(body)
                .unwrap();
            let multipart = CanvasMultipart::from_request(request, &()).await.unwrap();
            let volume = std::fs::File::open(tmp.path()).unwrap();
            let output = tokio::fs::File::create(&path).await.unwrap();
            let (name, hash) = read_body(multipart, volume, output, archive.len() as u64)
                .await
                .unwrap();
            assert_eq!(name, "Restored");
            assert_eq!(hash, hex::encode(Sha256::digest(archive)));
            assert_eq!(std::fs::read(&path).unwrap(), archive);
        }
    }
}
