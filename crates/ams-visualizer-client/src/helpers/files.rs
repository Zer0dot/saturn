//! Parse `[File: filename (mime/type)]` placeholders from a history entry's
//! content into structured `FileRef` records. Used by the Files panel to
//! aggregate attachments across all agents without coupling to rendering.

use serde_json::Value;

use crate::models::{FileRef, HistoryEntry};

/// Scan a history entry's content for `[File: filename (mime/type)]` markers
/// and return a vector of `FileRef` records tagged with the owning agent.
/// Walks string, object (Text), and array (Content parts) shapes.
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

/// Scan a plain text string for `[File: filename (mime/type)]` markers.
/// Mirrors the parse logic in `render_text_with_files` at
/// `src/components/card/history.rs`. Keep in sync.
fn scan_text(text: &str, agent_id: &str, created_at: f64, out: &mut Vec<FileRef>) {
    let mut remaining = text;
    while let Some(start) = remaining.find("[File: ") {
        let after_tag = &remaining[start + 7..]; // skip "[File: "
        if let Some(end) = after_tag.find(']') {
            let inner = &after_tag[..end]; // "filename (mime/type)"
            if let Some((filename, mime_rest)) = inner.rsplit_once(" (") {
                let mime_type = mime_rest.trim_end_matches(')');
                out.push(FileRef {
                    filename: filename.to_string(),
                    mime_type: mime_type.to_string(),
                    agent_id: agent_id.to_string(),
                    created_at,
                });
            }
            remaining = &after_tag[end + 1..];
        } else {
            break;
        }
    }
}
