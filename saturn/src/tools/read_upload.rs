//! Read an uploaded file by filename.

use super::{ToolContext, ToolResult};
use genai::chat::Tool;
use serde_json::{json, Value};
use std::path::Path;

pub fn tool() -> Tool {
    Tool::new("read_upload")
        .with_description(
            "Read an uploaded file by filename. Use this for files referenced as [File: name (type)] in history.",
        )
        .with_schema(json!({
            "type": "object",
            "properties": {
                "filename": {
                    "type": "string",
                    "description": "The filename (e.g. 'abc123.png')"
                }
            },
            "required": ["filename"]
        }))
}

pub async fn exec(ctx: &ToolContext<'_>, args: &Value) -> ToolResult {
    let Some(filename) = args.get("filename").and_then(|v| v.as_str()) else {
        return ToolResult::Error("Missing 'filename'".into());
    };

    // Reject path separators to prevent traversal
    if filename.contains('/') || filename.contains('\\') {
        return ToolResult::Error("Filename must not contain path separators".into());
    }

    let path = Path::new(ctx.uploads_dir).join(filename);
    if !path.exists() {
        return ToolResult::Error(format!("Upload not found: {}", filename));
    }

    let fs_user = ctx.config.bash.user.clone();
    let read_path = path.clone();
    let parts_res = match super::agent_fs::with_agent_fs(fs_user.as_deref(), move || {
        super::read_file::read_as_content_parts(&read_path)
    })
    .await
    {
        Ok(r) => r,
        Err(e) => return ToolResult::Error(format!("Failed to read upload: {}", e)),
    };

    match parts_res {
        Ok(parts) => {
            let has_binary = parts
                .iter()
                .any(|p| matches!(p, genai::chat::ContentPart::Binary(_)));
            if has_binary {
                ToolResult::SuccessWithBinary(
                    json!({
                        "type": "binary",
                        "filename": filename,
                    }),
                    parts,
                )
            } else {
                let text = parts
                    .into_iter()
                    .find_map(|p| match p {
                        genai::chat::ContentPart::Text(t) => Some(t),
                        _ => None,
                    })
                    .unwrap_or_default();
                ToolResult::Success(json!({
                    "type": "text",
                    "filename": filename,
                    "content": text,
                }))
            }
        }
        Err(e) => ToolResult::Error(format!("Failed to read upload: {}", e)),
    }
}
