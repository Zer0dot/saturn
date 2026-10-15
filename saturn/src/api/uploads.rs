//! File upload endpoint.

use super::{error_response, AppState};
use axum::extract::{DefaultBodyLimit, Multipart, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::Router;
use sha2::{Digest, Sha256};
use std::io;
use std::path::Path;

pub fn routes(max_file_size_bytes: usize) -> Router<AppState> {
    Router::new()
        .route("/files", post(upload_file))
        .layer(DefaultBodyLimit::max(max_file_size_bytes + 512_000)) // config + 500KB multipart overhead
}

async fn upload_file(State(state): State<AppState>, mut multipart: Multipart) -> Response {
    if !state.config.uploads.enabled {
        return error_response(
            StatusCode::FORBIDDEN,
            "uploads_disabled",
            "File uploads are disabled",
        );
    }

    let max_size = state.config.uploads.max_file_size_bytes;
    let upload_dir = &state.config.uploads.dir;

    let field = match multipart.next_field().await {
        Ok(Some(f)) => f,
        Ok(None) => {
            return error_response(
                StatusCode::BAD_REQUEST,
                "no_file",
                "No file field in multipart request",
            );
        }
        Err(e) => {
            return error_response(
                StatusCode::BAD_REQUEST,
                "multipart_error",
                &format!("Failed to parse multipart: {}", e),
            );
        }
    };

    let original_name = field.file_name().unwrap_or("upload").to_string();
    let ext: String = Path::new(&original_name)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("bin")
        .to_lowercase()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(10)
        .collect();
    let ext = if ext.is_empty() {
        "bin".to_string()
    } else {
        ext
    };

    let data = match field.bytes().await {
        Ok(b) => b,
        Err(e) => {
            return error_response(
                StatusCode::BAD_REQUEST,
                "read_error",
                &format!("Failed to read file data: {}", e),
            );
        }
    };

    if data.len() > max_size {
        return error_response(
            StatusCode::PAYLOAD_TOO_LARGE,
            "file_too_large",
            &format!("File size {} exceeds maximum {}", data.len(), max_size),
        );
    }

    let root = Path::new(upload_dir).to_path_buf();
    let store_bytes = data.clone();
    let store_ext = ext.clone();
    // Both deduplication and storage must use pinned worker-visible inodes.
    // A pre-existing name is not proof that its bytes are the uploaded bytes.
    let filename = match crate::tools::agent_fs::with_agent_fs(None, move || {
        store_upload(&root, &store_bytes, &store_ext)
    })
    .await
    {
        Ok(Ok(filename)) => filename,
        Ok(Err(error)) if unsafe_upload_path(&error) => {
            return error_response(StatusCode::FORBIDDEN, "access_denied", "Access denied");
        }
        Ok(Err(error)) => {
            tracing::error!(%error, "failed to store upload");
            return error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "write_error",
                "Failed to store uploaded file",
            );
        }
        Err(error) => {
            tracing::error!(%error, "upload write worker scope failed");
            return error_response(StatusCode::FORBIDDEN, "access_denied", "Access denied");
        }
    };

    let rel_path = format!("{}/{}", upload_dir, filename);
    let mime_type = mime_guess::from_ext(&ext)
        .first_or_octet_stream()
        .to_string();
    let size_bytes = data.len();

    tracing::info!(
        path = %rel_path,
        size = size_bytes,
        mime = %mime_type,
        "File uploaded"
    );

    let body = serde_json::json!({
        "path": rel_path,
        "size_bytes": size_bytes,
        "mime_type": mime_type,
    });

    (
        StatusCode::CREATED,
        [(axum::http::header::CONTENT_TYPE, "application/json")],
        body.to_string(),
    )
        .into_response()
}

/// Called only inside a worker filesystem scope. Content collisions preserve
/// the original object and select the full digest; unsafe names fail closed.
pub(super) fn store_upload(root: &Path, bytes: &[u8], extension: &str) -> io::Result<String> {
    let digest = hex::encode(Sha256::digest(bytes));
    for stem in [&digest[..16], digest.as_str()] {
        let filename = format!("{stem}.{extension}");
        let path = root.join(&filename);
        match crate::tools::agent_fs::read_upload(root, &path) {
            Ok(existing) if existing == bytes => return Ok(filename),
            Ok(_) => continue,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        crate::tools::agent_fs::write_upload(root, Path::new(&filename), bytes)?;
        // Recheck the securely opened inode, never a canonicalized core path.
        if crate::tools::agent_fs::read_upload(root, &path)? == bytes {
            return Ok(filename);
        }
        return Err(io::Error::other("stored upload contents changed"));
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "upload digest name contains different bytes",
    ))
}

pub(super) fn unsafe_upload_path(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::PermissionDenied | io::ErrorKind::InvalidInput
    ) || {
        #[cfg(unix)]
        {
            matches!(
                error.raw_os_error(),
                Some(libc::EXDEV | libc::ELOOP | libc::ENOTDIR)
            )
        }
        #[cfg(not(unix))]
        {
            false
        }
    }
}
