use super::{db_error, error_response, validate_pagination, AppState};
use crate::db::{self, HistoryOrder};
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Json;
use base64::Engine as _;
use genai::chat::{Binary, BinarySource};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::path::Path as FsPath;

#[derive(serde::Deserialize)]
pub struct HistoryQuery {
    #[serde(default = "default_limit")]
    limit: i64,
    #[serde(default)]
    offset: i64,
    #[serde(default)]
    order: Option<HistoryOrder>,
    #[serde(default)]
    before_seq: Option<i64>,
}

fn default_limit() -> i64 {
    50
}

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new().route("/agents/{id}/history", get(get_history))
}

async fn get_history(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(query): Query<HistoryQuery>,
) -> Response {
    if let Err(resp) = validate_pagination(query.limit, query.offset) {
        return resp;
    }

    if query.before_seq.is_some_and(|seq| seq <= 0) {
        return error_response(
            StatusCode::BAD_REQUEST,
            "invalid_query_param",
            "before_seq must be positive",
        );
    }
    if query.before_seq.is_some() && query.offset != 0 {
        return error_response(
            StatusCode::BAD_REQUEST,
            "invalid_query_param",
            "before_seq cannot be combined with offset",
        );
    }

    match db::get_agent(&state.pool, &id).await {
        Ok(None) => return error_response(StatusCode::NOT_FOUND, "not_found", "Agent not found"),
        Err(e) => return db_error(e),
        _ => {}
    }

    let order = query.order.unwrap_or_default();
    let entries = match db::get_history_entries_before(
        &state.pool,
        &id,
        query.limit,
        query.offset,
        order,
        query.before_seq,
    )
    .await
    {
        Ok(entries) => entries,
        Err(e) => return db_error(e),
    };
    if !entries.iter().any(history_entry_has_binary) {
        return Json(entries).into_response();
    }
    let uploads_dir = state.config.uploads.dir.clone();
    let max_bytes = state.config.uploads.max_file_size_bytes;
    match tokio::task::spawn_blocking(move || {
        project_history_attachments(entries, &uploads_dir, max_bytes)
    })
    .await
    {
        Ok(entries) => Json(entries).into_response(),
        Err(error) => {
            tracing::error!(%error, "history attachment projection task failed");
            error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "history_projection_failed",
                "Failed to prepare chat history",
            )
        }
    }
}

fn history_entry_has_binary(entry: &Value) -> bool {
    entry.get("content").is_some_and(|content| match content {
        Value::Array(parts) => parts.iter().any(part_has_binary),
        part => part_has_binary(part),
    })
}

fn part_has_binary(part: &Value) -> bool {
    part.as_object()
        .is_some_and(|object| object.contains_key("Binary") || object.contains_key("binary"))
}

fn project_history_attachments(
    mut entries: Vec<Value>,
    uploads_dir: &str,
    max_bytes: usize,
) -> Vec<Value> {
    for entry in &mut entries {
        let delivered = entry
            .get_mut("content")
            .is_some_and(|content| project_content(content, uploads_dir, max_bytes));
        if delivered && entry.get("from").and_then(Value::as_str) == Some("self") {
            entry["from"] = Value::String("self:delivered".to_string());
        }
    }
    entries
}

fn project_content(content: &mut Value, uploads_dir: &str, max_bytes: usize) -> bool {
    match content {
        Value::Array(parts) => {
            let mut delivered = false;
            for part in parts {
                delivered |= project_part(part, uploads_dir, max_bytes);
            }
            delivered
        }
        part => project_part(part, uploads_dir, max_bytes),
    }
}

fn project_part(part: &mut Value, uploads_dir: &str, max_bytes: usize) -> bool {
    let binary = part.as_object().and_then(|object| {
        object
            .get("Binary")
            .or_else(|| object.get("binary"))
            .and_then(|raw| serde_json::from_value::<Binary>(raw.clone()).ok())
    });
    let Some(binary) = binary else {
        return false;
    };
    let Some((filename, mime)) = materialize_binary(&binary, uploads_dir, max_bytes) else {
        return false;
    };
    *part = json!({"Text": format!("[File: {filename} ({mime})]")});
    true
}

fn materialize_binary(
    binary: &Binary,
    uploads_dir: &str,
    max_bytes: usize,
) -> Option<(String, String)> {
    let BinarySource::Base64(encoded) = &binary.source else {
        return None;
    };
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(encoded.as_bytes())
        .ok()?;
    if bytes.len() > max_bytes {
        return None;
    }

    let is_pdf = is_pdf_bytes(&bytes);
    let (mime, extension) = if is_pdf {
        ("application/pdf", "pdf")
    } else {
        // The files endpoint derives Content-Type from the extension. Do not
        // let a legacy/provider-supplied name mint active same-origin HTML,
        // SVG, or another executable type. Unknown bytes remain downloadable.
        ("application/octet-stream", "bin")
    };
    let digest = hex::encode(Sha256::digest(&bytes));
    let directory = FsPath::new(uploads_dir);
    std::fs::create_dir_all(directory).ok()?;
    let mut filename = format!("{}.{}", &digest[..16], extension);
    let mut destination = directory.join(&filename);
    if destination.exists() && std::fs::read(&destination).ok().as_deref() != Some(bytes.as_slice())
    {
        filename = format!("{digest}.{extension}");
        destination = directory.join(&filename);
    }
    if !destination.exists() {
        std::fs::write(&destination, &bytes).ok()?;
    }
    let canonical_dir = std::fs::canonicalize(directory).ok()?;
    let canonical_file = std::fs::canonicalize(&destination).ok()?;
    if !canonical_file.starts_with(canonical_dir)
        || std::fs::read(&canonical_file).ok().as_deref() != Some(bytes.as_slice())
    {
        return None;
    }
    Some((filename, mime.to_string()))
}

fn is_pdf_bytes(bytes: &[u8]) -> bool {
    let header_end = bytes.len().min(1024);
    let header = bytes[..header_end].windows(8).any(|window| {
        window[0..5] == *b"%PDF-"
            && window[5].is_ascii_digit()
            && window[6] == b'.'
            && window[7].is_ascii_digit()
    });
    let trailer_start = bytes.len().saturating_sub(1024);
    header && bytes[trailer_start..].windows(5).any(|w| w == b"%%EOF")
}

#[cfg(test)]
mod tests {
    use super::*;
    use genai::chat::{ChatMessage, ContentPart, MessageContent};

    #[test]
    fn persisted_pdf_projects_to_served_exact_bytes() {
        let temp = tempfile::tempdir().unwrap();
        let bytes = include_bytes!("../../tests/fixtures/anthropic_attachments/minimal.pdf");
        let binary = Binary::from_base64(
            "application/octet-stream",
            base64::engine::general_purpose::STANDARD.encode(bytes),
            Some("legacy.bin".to_string()),
        );
        let message = ChatMessage::user(MessageContent::from_parts(vec![ContentPart::Binary(
            binary,
        )]));
        let mut entry = serde_json::to_value(message).unwrap();
        entry["created_at"] = json!(1);
        entry["from"] = json!("self");

        let projected = project_history_attachments(
            vec![entry],
            temp.path().to_str().unwrap(),
            bytes.len() + 1,
        );
        let text = projected[0]["content"][0]["Text"].as_str().unwrap();
        assert_eq!(projected[0]["from"], "self:delivered");
        assert!(text.ends_with(".pdf (application/pdf)]"), "{text}");
        let filename = text
            .strip_prefix("[File: ")
            .unwrap()
            .split_once(" (")
            .unwrap()
            .0;
        assert_eq!(std::fs::read(temp.path().join(filename)).unwrap(), bytes);
    }

    #[test]
    fn projection_rejects_oversize_and_url_sources() {
        let temp = tempfile::tempdir().unwrap();
        let encoded = base64::engine::general_purpose::STANDARD.encode(b"too large");
        let base64_binary = Binary::from_base64(
            "application/octet-stream",
            encoded,
            Some("file.bin".to_string()),
        );
        let url_binary = Binary::from_url(
            "application/pdf",
            "https://example.invalid/private.pdf",
            Some("private.pdf".to_string()),
        );
        assert!(materialize_binary(&base64_binary, temp.path().to_str().unwrap(), 1).is_none());
        assert!(materialize_binary(&url_binary, temp.path().to_str().unwrap(), 1024).is_none());
        assert!(temp.path().read_dir().unwrap().next().is_none());
    }

    #[test]
    fn projection_ignores_binary_shaped_nested_tool_data() {
        let temp = tempfile::tempdir().unwrap();
        let binary = Binary::from_base64(
            "application/octet-stream",
            base64::engine::general_purpose::STANDARD.encode(b"private tool payload"),
            Some("private.bin".to_string()),
        );
        let nested = serde_json::to_value(binary).unwrap();
        let entry = json!({
            "role": "Tool",
            "content": [{"ToolResponse": {"content": {"Binary": nested}}}],
            "from": "self"
        });
        assert!(!history_entry_has_binary(&entry));
        let projected =
            project_history_attachments(vec![entry.clone()], temp.path().to_str().unwrap(), 1024);
        assert_eq!(projected, vec![entry]);
        assert!(temp.path().read_dir().unwrap().next().is_none());
    }

    #[test]
    fn unverified_types_cannot_create_active_downloads() {
        let temp = tempfile::tempdir().unwrap();
        for (content_type, name) in [
            ("application/pdf", "fake.pdf"),
            ("text/html", "active.html"),
            ("image/svg+xml", "active.svg"),
        ] {
            let binary = Binary::from_base64(
                content_type,
                base64::engine::general_purpose::STANDARD.encode(b"not verified media"),
                Some(name.to_string()),
            );
            let (filename, mime) =
                materialize_binary(&binary, temp.path().to_str().unwrap(), 1024).unwrap();
            assert!(filename.ends_with(".bin"), "{filename}");
            assert_eq!(mime, "application/octet-stream");
        }
    }
}
