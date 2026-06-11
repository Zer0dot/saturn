//! edit_file tool - surgical find-and-replace with optimistic concurrency.

use super::file_lock;
use super::protected::validate_tool_path;
use super::read_file::{resolve_path, sha256_hex};
use super::{ToolContext, ToolResult};
use crate::db;
use genai::chat::Tool;
use serde_json::{json, Value};
use tracing::debug;

pub fn tool() -> Tool {
    Tool::new("edit_file")
        .with_description(
            "Edit a file using find-and-replace. Requires a prior read_file call for optimistic \
             concurrency — you must supply the expected_hash from that read. By default, \
             old_string must appear exactly once; set replace_all=true for multiple replacements.",
        )
        .with_schema(json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "Path to the file to edit (relative or absolute)"
                },
                "old_string": {
                    "type": "string",
                    "description": "Exact text to find and replace"
                },
                "new_string": {
                    "type": "string",
                    "description": "Replacement text"
                },
                "expected_hash": {
                    "type": "string",
                    "description": "SHA256 hash from a prior read_file call"
                },
                "replace_all": {
                    "type": "boolean",
                    "description": "Replace all occurrences (default: false)"
                }
            },
            "required": ["path", "old_string", "new_string", "expected_hash"]
        }))
}

pub async fn exec(ctx: &ToolContext<'_>, args: &Value) -> ToolResult {
    let Some(path_str) = args.get("path").and_then(|v| v.as_str()) else {
        return ToolResult::Error("Missing 'path'".into());
    };
    let Some(old_string) = args.get("old_string").and_then(|v| v.as_str()) else {
        return ToolResult::Error("Missing 'old_string'".into());
    };
    let Some(new_string) = args.get("new_string").and_then(|v| v.as_str()) else {
        return ToolResult::Error("Missing 'new_string'".into());
    };
    let Some(expected_hash) = args.get("expected_hash").and_then(|v| v.as_str()) else {
        return ToolResult::Error("Missing 'expected_hash'".into());
    };
    let replace_all = args
        .get("replace_all")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    // Resolve to absolute path
    let path = resolve_path(path_str);
    let abs_path = path.to_string_lossy().to_string();

    if let Err(e) = validate_tool_path(ctx.sandbox, ctx.protected_paths, &path, "edited") {
        return ToolResult::Error(e);
    }

    debug!(
        agent_id = %ctx.agent_id,
        path = %abs_path,
        replace_all = %replace_all,
        "edit_file: starting"
    );

    // Serialize writes to the same path to prevent TOCTOU races
    let lock = file_lock(&abs_path);
    let _guard = lock.lock().await;

    // 1. Check file_reads — agent must have read this file
    match db::get_file_read(ctx.pool, ctx.agent_id, &abs_path).await {
        Ok(Some(_)) => {}
        Ok(None) => {
            return ToolResult::Error(format!(
                "You must read_file before editing. No read recorded for '{}'",
                path_str
            ));
        }
        Err(e) => {
            return ToolResult::Error(format!("Failed to check file read record: {}", e));
        }
    };

    // 2. Read current file from disk
    let contents = match tokio::fs::read_to_string(&path).await {
        Ok(c) => c,
        Err(e) => return ToolResult::Error(format!("Failed to read '{}': {}", path_str, e)),
    };

    // 3. Compute current hash and compare to expected_hash
    let current_hash = sha256_hex(&contents);
    if current_hash != expected_hash {
        return ToolResult::Error(format!(
            "File has changed since you read it. Expected {}, got {}. Re-read the file.",
            expected_hash, current_hash
        ));
    }

    // 4. Count occurrences of old_string
    let count = contents.matches(old_string).count();

    if count == 0 {
        return ToolResult::Error("old_string not found in file".into());
    }

    if !replace_all && count > 1 {
        return ToolResult::Error(format!(
            "old_string found {} times. Use replace_all=true or provide more context to make it unique.",
            count
        ));
    }

    // 5. Perform replacement
    let new_contents = if replace_all {
        contents.replace(old_string, new_string)
    } else {
        contents.replacen(old_string, new_string, 1)
    };

    let replacements = count;

    // 6. Write file to disk
    if let Err(e) = tokio::fs::write(&path, &new_contents).await {
        return ToolResult::Error(format!("Failed to write '{}': {}", path_str, e));
    }

    // 7. Compute new hash and update file_reads
    let new_hash = sha256_hex(&new_contents);

    if let Err(e) = db::upsert_file_read(ctx.pool, ctx.agent_id, &abs_path, &new_hash).await {
        tracing::warn!(
            agent_id = %ctx.agent_id,
            path = %abs_path,
            error = %e,
            "edit_file: failed to update file read hash in DB"
        );
    }

    debug!(
        agent_id = %ctx.agent_id,
        path = %abs_path,
        new_hash = %new_hash,
        replacements = %replacements,
        "edit_file: complete"
    );

    ToolResult::Success(json!({
        "new_hash": new_hash,
        "replacements": replacements
    }))
}
