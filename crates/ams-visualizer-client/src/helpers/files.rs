//! Parse `[File: filename (mime/type)]` placeholders from a history entry's
//! content into structured `FileRef` records. Used by the Files panel to
//! aggregate attachments across all agents without coupling to rendering.

use serde_json::Value;

use crate::models::{FileRef, HistoryEntry};

/// Token in a message body: literal text or a parsed `[File: ...]` marker.
#[derive(Debug, Clone)]
pub enum FileMarkerToken<'a> {
    Text(&'a str),
    File { filename: String, mime: String },
}

/// Walk `text` and yield interleaved `Text` segments and parsed `File` markers.
/// Malformed markers (missing close `]`, missing ` (mime)` split) fall back to
/// `Text` covering the offending region so callers can render it as plain text.
pub fn parse_file_markers(text: &str) -> Vec<FileMarkerToken<'_>> {
    let mut out: Vec<FileMarkerToken<'_>> = Vec::new();
    let mut cursor = 0usize;
    while let Some(rel_start) = text[cursor..].find("[File: ") {
        let start = cursor + rel_start;
        let inner_start = start + 7; // skip "[File: "
        let after_tag = &text[inner_start..];
        let Some(end_rel) = after_tag.find(']') else {
            break;
        };
        let inner = &after_tag[..end_rel]; // "filename (mime/type)"
        let after_close = inner_start + end_rel + 1;
        if let Some((filename, mime_rest)) = inner.rsplit_once(" (") {
            if start > cursor {
                out.push(FileMarkerToken::Text(&text[cursor..start]));
            }
            let mime_type = mime_rest.trim_end_matches(')');
            out.push(FileMarkerToken::File {
                filename: filename.to_string(),
                mime: mime_type.to_string(),
            });
            cursor = after_close;
        } else {
            if start > cursor {
                out.push(FileMarkerToken::Text(&text[cursor..start]));
            }
            out.push(FileMarkerToken::Text(&text[start..after_close]));
            cursor = after_close;
        }
    }
    if cursor < text.len() {
        out.push(FileMarkerToken::Text(&text[cursor..]));
    }
    out
}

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
