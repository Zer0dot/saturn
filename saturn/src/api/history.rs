use super::{ensure_agent_exists, validate_pagination, ApiError, AppState};
use crate::db::{self, HistoryOrder};
use crate::history_projection::deliver_files;
use crate::prefix::media::show_by_name;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::Json;
use serde_json::Value;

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
) -> Result<Response, ApiError> {
    if let Err(resp) = validate_pagination(query.limit, query.offset) {
        return Ok(resp);
    }
    let invalid = |message| Err(ApiError::bad_request("invalid_query_param", message));
    if query.before_seq.is_some_and(|seq| seq <= 0) {
        return invalid("before_seq must be positive");
    }
    if query.before_seq.is_some() && query.offset != 0 {
        return invalid("before_seq cannot be combined with offset");
    }
    ensure_agent_exists(&state, &id).await?;
    let entries = db::get_history_entries_before(
        &state.pool,
        &id,
        query.limit,
        query.offset,
        query.order.unwrap_or_default(),
        query.before_seq,
    )
    .await?;
    Ok(Json(prepare_entries(&state, entries, false).await?).into_response())
}

async fn prepare_entries(
    state: &AppState,
    mut entries: Vec<Value>,
    strict: bool,
) -> Result<Vec<Value>, ApiError> {
    entries.iter_mut().for_each(show_by_name);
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
        Ok(Err(_)) if !strict => Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "access_denied",
            "Cannot prepare chat history attachments",
        )),
        _ => Err(ApiError::new(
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
        let projected = deliver_files(entry, uploads_dir, max_bytes);
        if strict {
            projected?;
        }
    }
    Ok(entries)
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine as _;
    use genai::chat::{Binary, ChatMessage, ContentPart, MessageContent};
    use serde_json::json;

    fn encoded(content_type: &str, bytes: &[u8], name: &str) -> Binary {
        let data = base64::engine::general_purpose::STANDARD.encode(bytes);
        Binary::from_base64(content_type, data, Some(name.to_string()))
    }

    #[test]
    fn persisted_pdf_projects_to_served_exact_bytes() {
        let temp = tempfile::tempdir().unwrap();
        let bytes = include_bytes!("../../tests/fixtures/anthropic_attachments/minimal.pdf");
        let binary = encoded("application/octet-stream", bytes, "legacy.bin");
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
    fn projection_ignores_binary_shaped_nested_tool_data() {
        let temp = tempfile::tempdir().unwrap();
        let binary = encoded(
            "application/octet-stream",
            b"private tool payload",
            "private.bin",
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
}
