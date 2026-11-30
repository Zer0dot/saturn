//! edit_file tool - surgical find-and-replace with optimistic concurrency.

use super::file_lock;
use super::protected::validate_agent_tool_path;
use super::read_file::{read_verified, resolve_path, write_and_track, WriteMode};
use super::{ToolContext, ToolResult};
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
                    "description": "Path to the file to edit. Relative paths resolve in your private workspace; use absolute paths for files elsewhere (e.g. the shared workspace)."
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

    let path = resolve_path(ctx, path_str);
    let abs_path = path.to_string_lossy().to_string();

    if let Err(e) = validate_agent_tool_path(ctx, &path, "edited").await {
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
    let path_guard = lock.lock_owned().await;

    let verified =
        match read_verified(ctx, &path, path_str, &abs_path, expected_hash, "editing").await {
            Ok(verified) => verified,
            Err(e) => return e,
        };
    let contents = &verified.contents;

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

    let new_contents = if replace_all {
        contents.replace(old_string, new_string)
    } else {
        contents.replacen(old_string, new_string, 1)
    };

    let replacements = count;

    let new_hash = match write_and_track(
        ctx,
        &path,
        path_str,
        &abs_path,
        &new_contents,
        WriteMode::Replace(verified),
        path_guard,
    )
    .await
    {
        Ok(h) => h,
        Err(e) => return e,
    };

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
