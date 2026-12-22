use super::{
    insufficient_storage, upload_deadline, upload_parse_error, upload_timeout, write_file,
    AppState, CanvasMultipart,
};
use crate::api::{auth::CurrentUser, canvases, ApiError};
use crate::backup::{
    self,
    import_new::{self, ImportError, Upload},
    BackupError,
};
use crate::db;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use sha2::{Digest, Sha256};
use std::os::unix::fs::OpenOptionsExt;

const UNAVAILABLE: &str = "This runtime cannot create a separate canvas";

pub(super) async fn import_as_new(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    headers: HeaderMap,
    multipart: CanvasMultipart,
) -> Result<Response, ApiError> {
    let key = import_key(&headers)?;
    canvases::require_registry(&state, UNAVAILABLE).await?;
    if !db::may_create_canvas(&state.pool, &user.id).await? {
        return Err(ImportError::Denied.into());
    }
    import_new::run_owned(run_import(state, user.id, key, multipart))
        .await
        .map_err(|error| ImportError::Io(std::io::Error::other(error)))?
}

fn import_key(headers: &HeaderMap) -> Result<String, ApiError> {
    headers
        .get("idempotency-key")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| uuid::Uuid::parse_str(value).ok())
        .filter(|key| !key.is_nil())
        .map(|key| key.to_string())
        .ok_or_else(|| ApiError::bad_request("invalid_import_key", "Import requires a request ID"))
}

async fn run_import(
    state: AppState,
    creator: String,
    key: String,
    multipart: CanvasMultipart,
) -> Result<Response, ApiError> {
    let upload = Upload::start(&state.config, &state.pool)
        .await?
        .ok_or_else(|| ApiError::not_found("canvases_unavailable", UNAVAILABLE))?;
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
            return Err(ImportError::Io(error).into());
        }
    };
    let max = state.config.canvas_import_upload_limit() as u64;
    let body = tokio::time::timeout(
        upload_deadline(max),
        read_body(multipart, volume, output, max),
    )
    .await
    .unwrap_or_else(|_| Err(upload_timeout()));
    let (name, hash) = match body {
        Ok(body) => body,
        Err(error) => {
            if let Err(error) = upload.clear(&state.pool).await {
                tracing::warn!(%error, "canvas import upload scratch cleanup pending");
            }
            return Err(error);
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
    let result = upload.finish(&state.pool, request).await?;
    let status = if result.created {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    let canvas = result.canvas;
    let body = serde_json::json!({"id": canvas.id, "name": canvas.name, "path": canvas.path()});
    Ok((status, Json(body)).into_response())
}

async fn read_body(
    mut multipart: CanvasMultipart,
    volume: std::fs::File,
    mut output: tokio::fs::File,
    max: u64,
) -> Result<(String, String), ApiError> {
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
                return Err(ApiError::bad_request(
                    "invalid_archive",
                    "Provide one canvas name and one archive file",
                ))
            }
        }
    }
    let name = name.ok_or_else(canvases::invalid_name)?;
    let hash = hash
        .ok_or_else(|| ApiError::bad_request("invalid_archive", "Choose a canvas archive file"))?;
    // Catch a delayed allocation failure before any publication.
    output.sync_data().await.map_err(BackupError::Io)?;
    Ok((name, hash))
}

impl From<ImportError> for ApiError {
    fn from(error: ImportError) -> Self {
        match error {
            ImportError::Busy => ApiError::conflict(
                "import_busy",
                "Another canvas import is running. Try again shortly.",
            ),
            ImportError::Conflict => ApiError::conflict(
                "import_conflict",
                "This request was already used for a different or removed canvas",
            ),
            ImportError::Limit => {
                ApiError::conflict("canvas_limit", "This host has reached its canvas limit")
            }
            ImportError::Denied => ApiError::new(
                StatusCode::FORBIDDEN,
                "not_canvas_member",
                "Only member sessions may create a canvas",
            ),
            ImportError::Archive(error) => error.into(),
            ImportError::Db(error) if backup::sqlite_storage_full(&error) => insufficient_storage(),
            ImportError::Db(error) => error.into(),
            ImportError::Io(error) if backup::io_storage_full(&error) => insufficient_storage(),
            ImportError::Io(error) => {
                tracing::warn!(%error, "new canvas publication could not be confirmed");
                ApiError::new(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "import_unconfirmed",
                    "Canvas import was not confirmed. Retry the same request.",
                )
            }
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

    #[test]
    fn import_requires_a_real_uuid_request_id() {
        let mut headers = HeaderMap::new();
        for value in [
            None,
            Some("nope"),
            Some("00000000-0000-0000-0000-000000000000"),
        ] {
            if let Some(value) = value {
                headers.insert("idempotency-key", value.parse().unwrap());
            }
            let error = import_key(&headers).unwrap_err();
            assert_eq!(error.status, StatusCode::BAD_REQUEST, "{value:?}");
            assert_eq!(error.code, "invalid_import_key", "{value:?}");
        }
        let id = "7f0e8c1e-5b1a-4c58-9d3e-0a6f1f2b3c4d";
        headers.insert("idempotency-key", id.to_uppercase().parse().unwrap());
        assert_eq!(import_key(&headers).unwrap(), id);
    }

    #[test]
    fn import_failures_keep_their_status_and_code() {
        let io = |kind| ImportError::Io(std::io::Error::from(kind));
        for (error, status, code) in [
            (ImportError::Busy, 409, "import_busy"),
            (ImportError::Conflict, 409, "import_conflict"),
            (ImportError::Limit, 409, "canvas_limit"),
            (ImportError::Denied, 403, "not_canvas_member"),
            (ImportError::Db(sqlx::Error::RowNotFound), 500, "db_error"),
            (
                io(std::io::ErrorKind::StorageFull),
                507,
                "insufficient_storage",
            ),
            (
                io(std::io::ErrorKind::BrokenPipe),
                500,
                "import_unconfirmed",
            ),
        ] {
            let error = ApiError::from(error);
            assert_eq!((error.status.as_u16(), error.code.as_str()), (status, code));
        }
    }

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
