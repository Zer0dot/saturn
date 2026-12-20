use super::{db_error, ensure_agent_exists, error_response, validate_pagination, AppState};
use crate::db::{self, HistoryOrder};
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::Json;
use base64::Engine as _;
use genai::chat::{Binary, BinarySource};
use serde_json::{json, Value};
use std::path::Path as FsPath;

mod sync;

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
    axum::Router::new()
        .route("/agents/{id}/history", get(get_history))
        .route("/agents/{id}/history/sync", post(sync::sync))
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

    if let Err(resp) = ensure_agent_exists(&state, &id).await {
        return resp;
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
    match prepare_entries(&state, entries, false).await {
        Ok(entries) => Json(entries).into_response(),
        Err(response) => response,
    }
}

async fn prepare_entries(
    state: &AppState,
    entries: Vec<Value>,
    strict: bool,
) -> Result<Vec<Value>, Response> {
    if !entries.iter().any(history_entry_has_binary) {
        return Ok(entries);
    }
    let uploads_dir = state.config.uploads.dir.clone();
    let max_bytes = state.config.uploads.max_file_size_bytes;
    match tokio::task::spawn_blocking(move || {
        crate::tools::agent_fs::with_agent_fs_blocking(None, || {
            project_history_attachments(entries, &uploads_dir, max_bytes, strict)
        })
    })
    .await
    {
        Ok(Ok(Ok(entries))) => Ok(entries),
        Ok(Err(_)) if !strict => Err(error_response(
            StatusCode::FORBIDDEN,
            "access_denied",
            "Cannot prepare chat history attachments",
        )),
        _ => Err(error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "history_projection_failed",
            "Failed to prepare chat history",
        )),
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
    strict: bool,
) -> std::io::Result<Vec<Value>> {
    for entry in &mut entries {
        let Some(content) = entry.get_mut("content") else {
            continue;
        };
        let parts = match content {
            Value::Array(parts) => parts.as_mut_slice(),
            part => std::slice::from_mut(part),
        };
        let mut delivered = false;
        for part in parts {
            match project_part(part, uploads_dir, max_bytes) {
                Ok(projected) => delivered |= projected,
                Err(error) if strict => return Err(error),
                Err(_) => (),
            }
        }
        if delivered && entry.get("from").and_then(Value::as_str) == Some("self") {
            entry["from"] = Value::String("self:delivered".to_string());
        }
    }
    Ok(entries)
}

fn project_part(part: &mut Value, uploads_dir: &str, max_bytes: usize) -> std::io::Result<bool> {
    let binary = part.as_object().and_then(|object| {
        object
            .get("Binary")
            .or_else(|| object.get("binary"))
            .and_then(|raw| serde_json::from_value::<Binary>(raw.clone()).ok())
    });
    let Some(binary) = binary else {
        return Ok(false);
    };
    let Some((filename, mime)) = materialize_binary(&binary, uploads_dir, max_bytes)? else {
        return Ok(false);
    };
    *part = json!({"Text": format!("[File: {filename} ({mime})]")});
    Ok(true)
}

fn materialize_binary(
    binary: &Binary,
    uploads_dir: &str,
    max_bytes: usize,
) -> std::io::Result<Option<(String, String)>> {
    let BinarySource::Base64(encoded) = &binary.source else {
        return Ok(None);
    };
    let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(encoded.as_bytes()) else {
        return Ok(None);
    };
    if bytes.len() > max_bytes {
        return Ok(None);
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
    // The caller entered the worker view before any filesystem operation.
    // Storage uses pinned regular inodes, not check-then-reopen paths.
    let filename = super::uploads::store_upload(FsPath::new(uploads_dir), &bytes, extension)?;
    Ok(Some((filename, mime.to_string())))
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
            true,
        )
        .unwrap();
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
    fn sync_rejects_storage_failure_while_get_keeps_the_original() {
        let blocked = tempfile::NamedTempFile::new().unwrap();
        let dir = blocked.path().to_str().unwrap();
        let binary = Binary::from_base64("text/plain", "YQ==", None);
        let entry = json!({"content":[{"Binary":binary}]});
        assert!(project_history_attachments(vec![entry.clone()], dir, 1024, true).is_err());
        assert_eq!(
            project_history_attachments(vec![entry.clone()], dir, 1024, false).unwrap(),
            vec![entry]
        );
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
        assert!(
            materialize_binary(&base64_binary, temp.path().to_str().unwrap(), 1)
                .unwrap()
                .is_none()
        );
        assert!(
            materialize_binary(&url_binary, temp.path().to_str().unwrap(), 1024)
                .unwrap()
                .is_none()
        );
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
        let projected = project_history_attachments(
            vec![entry.clone()],
            temp.path().to_str().unwrap(),
            1024,
            true,
        )
        .unwrap();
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
            let (filename, mime) = materialize_binary(&binary, temp.path().to_str().unwrap(), 1024)
                .unwrap()
                .unwrap();
            assert!(filename.ends_with(".bin"), "{filename}");
            assert_eq!(mime, "application/octet-stream");
        }
    }
}
