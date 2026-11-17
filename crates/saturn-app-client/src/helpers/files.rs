//! Parse `[File: filename (mime/type)]` placeholders from history-entry
//! content into `FileRef` records for the Files panel.

use serde_json::Value;

use crate::models::{FileRef, HistoryEntry};

/// Served URL for a `POST /files` upload path (or bare filename). Uploads
/// live flat in one dir, so the basename is the whole route key.
pub fn upload_url(path: &str) -> String {
    let name = path.rsplit('/').next().unwrap_or(path);
    format!("{}/files/{name}", crate::net::api::BASE_URL)
}

pub use saturn_app_client::ui::file_markers::{parse_file_markers, FileMarkerToken};

/// Scan a history entry's content (string, object, or array shapes) for file
/// markers, returning `FileRef`s tagged with the owning agent.
pub fn parse_file_refs(entry: &HistoryEntry, agent_id: &str) -> Vec<FileRef> {
    let mut out = Vec::new();
    collect_from_value(&entry.content, agent_id, entry.created_at, &mut out);
    out
}

fn collect_from_value(value: &Value, agent_id: &str, created_at: f64, out: &mut Vec<FileRef>) {
    match value {
        Value::String(s) => scan_text(s, agent_id, created_at, out),
        Value::Object(map) => {
            // Common content-part shapes: {"Text": "..."} or {"text": "..."}
            if let Some(text) = map.get("Text").or(map.get("text")).and_then(|v| v.as_str()) {
                scan_text(text, agent_id, created_at, out);
            }
            // ToolResponse contents can also carry file markers inside the payload
            if let Some(tr) = map.get("ToolResponse").or(map.get("tool_response")) {
                if let Some(content) = tr.get("content").and_then(|v| v.as_str()) {
                    scan_text(content, agent_id, created_at, out);
                }
            }
        }
        Value::Array(arr) => {
            for item in arr {
                collect_from_value(item, agent_id, created_at, out);
            }
        }
        _ => {}
    }
}

fn scan_text(text: &str, agent_id: &str, created_at: f64, out: &mut Vec<FileRef>) {
    for token in parse_file_markers(text) {
        if let FileMarkerToken::File { filename, mime } = token {
            out.push(FileRef {
                filename,
                mime_type: mime,
                agent_id: agent_id.to_string(),
                created_at,
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upload_url_takes_basename_of_server_path() {
        assert_eq!(
            upload_url("data/uploads/abc123.png"),
            "/api/v1/files/abc123.png"
        );
        assert_eq!(upload_url("abc123.png"), "/api/v1/files/abc123.png");
    }

    #[test]
    fn upload_url_stays_inside_the_canvas_prefix() {
        saturn_app_client::canvas::with_prefix("/c/abc", || {
            assert_eq!(
                upload_url("data/uploads/abc123.png"),
                "/c/abc/api/v1/files/abc123.png"
            );
        });
    }
}
