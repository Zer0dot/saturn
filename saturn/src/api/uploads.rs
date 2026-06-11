//! File upload endpoint.

use super::{error_response, AppState};
use axum::extract::{DefaultBodyLimit, Multipart, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::Router;
use sha2::{Digest, Sha256};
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

    // Extract the first file field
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

    // Get original filename for extension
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

    // Read all bytes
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

    // Validate size
    if data.len() > max_size {
        return error_response(
            StatusCode::PAYLOAD_TOO_LARGE,
            "file_too_large",
            &format!("File size {} exceeds maximum {}", data.len(), max_size),
        );
    }

    // Content-addressed filename: SHA-256 prefix + extension
    let hash = Sha256::digest(&data);
    let hash_prefix = &format!("{:x}", hash)[..16];
    let filename = format!("{}.{}", hash_prefix, ext);
    let dest = Path::new(upload_dir).join(&filename);

    // Skip write if identical content already exists
    if !dest.exists() {
        if let Err(e) = tokio::fs::write(&dest, &data).await {
            tracing::error!("Failed to write upload to {:?}: {}", dest, e);
            return error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "write_error",
                "Failed to store uploaded file",
            );
        }
    }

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
