//! write_file tool - create new files or overwrite existing ones with optimistic concurrency.

use super::file_lock;
use super::protected::validate_agent_tool_path;
use super::read_file::{read_verified, resolve_path, write_and_track, WriteMode};
use super::{ToolContext, ToolResult};
use genai::chat::Tool;
use serde_json::{json, Value};
use tracing::debug;

pub fn tool() -> Tool {
    Tool::new("write_file")
        .with_description(
            "Omit expected_hash to create with parents; supply it to replace only. Returns new SHA256.",
        )
        .with_schema(json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "Path to the file to write. Relative paths resolve in your private workspace; use absolute paths for files elsewhere (e.g. the shared workspace)."
                },
                "content": {
                    "type": "string",
                    "description": "Full file content to write"
                },
                "expected_hash": {
                    "type": "string",
                    "description": "SHA256 hash from a prior read_file call (required if file already exists)"
                }
            },
            "required": ["path", "content"]
        }))
}

pub async fn exec(ctx: &ToolContext<'_>, args: &Value) -> ToolResult {
    let Some(path_str) = args.get("path").and_then(|v| v.as_str()) else {
        return ToolResult::Error("Missing 'path'".into());
    };
    let Some(content) = args.get("content").and_then(|v| v.as_str()) else {
        return ToolResult::Error("Missing 'content'".into());
    };
    let expected_hash = match args.get("expected_hash") {
        None => None,
        Some(Value::String(hash)) => Some(hash.as_str()),
        Some(_) => return ToolResult::Error("expected_hash must be a string".into()),
    };

    let path = resolve_path(ctx, path_str);
    let abs_path = path.to_string_lossy().to_string();

    if let Err(e) = validate_agent_tool_path(ctx, &path, "written").await {
        return ToolResult::Error(e);
    }

    debug!(
        agent_id = %ctx.agent_id,
        path = %abs_path,
        has_expected_hash = %expected_hash.is_some(),
        "write_file: starting"
    );

    // Serialize writes per path to prevent TOCTOU races
    let lock = file_lock(&abs_path);
    let path_guard = lock.lock_owned().await;

    let exists_path = path.clone();
    let file_exists =
        match super::agent_fs::with_agent_fs(ctx.config.bash.user.as_deref(), move || {
            exists_path.try_exists()
        })
        .await
        {
            Ok(Ok(exists)) => exists,
            Ok(Err(e)) => return ToolResult::Error(format!("Cannot inspect file: {e}")),
            Err(e) => return ToolResult::Error(e),
        };

    let mode = if file_exists {
        let Some(expected) = expected_hash else {
            return ToolResult::Error(
                "File already exists. Provide expected_hash from a read_file call, \
                 or use edit_file for surgical changes."
                    .into(),
            );
        };

        match read_verified(ctx, &path, path_str, &abs_path, expected, "overwriting").await {
            Ok(verified) => WriteMode::Replace(verified),
            Err(e) => return e,
        }
    } else if expected_hash.is_some() {
        return ToolResult::Error("target_missing: cannot overwrite a missing file".into());
    } else {
        WriteMode::Create
    };

    let new_hash =
        match write_and_track(ctx, &path, path_str, &abs_path, content, mode, path_guard).await {
            Ok(h) => h,
            Err(e) => return e,
        };

    debug!(
        agent_id = %ctx.agent_id,
        path = %abs_path,
        new_hash = %new_hash,
        created = %!file_exists,
        "write_file: complete"
    );

    ToolResult::Success(json!({
        "new_hash": new_hash,
        "created": !file_exists
    }))
}
