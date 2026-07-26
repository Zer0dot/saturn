//! write_file tool - create new files or overwrite existing ones with optimistic concurrency.

use super::agent_fs::with_agent_fs;
use super::file_lock;
use super::protected::validate_tool_path;
use super::read_file::{resolve_path, sha256_hex};
use super::{ToolContext, ToolResult};
use crate::db;
use genai::chat::Tool;
use serde_json::{json, Value};
use tracing::debug;

pub fn tool() -> Tool {
    Tool::new("write_file")
        .with_description(
            "Write content to a file. Creates the file (and parent directories) if it doesn't exist. \
             If the file already exists, you must provide expected_hash from a prior read_file call \
             for optimistic concurrency. Returns the new SHA256 hash for use in subsequent edits.",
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
    let expected_hash = args.get("expected_hash").and_then(|v| v.as_str());

    let path = resolve_path(ctx, path_str);
    let abs_path = path.to_string_lossy().to_string();

    if let Err(e) = validate_tool_path(ctx.sandbox, ctx.protected_paths, &path, "written") {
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
    let _guard = lock.lock().await;

    let fs_user = ctx.config.bash.user.clone();
    let file_exists = path.exists();

    if file_exists {
        let Some(expected) = expected_hash else {
            return ToolResult::Error(
                "File already exists. Provide expected_hash from a read_file call, \
                 or use edit_file for surgical changes."
                    .into(),
            );
        };

        match db::get_file_read(ctx.pool, ctx.agent_id, &abs_path).await {
            Ok(Some(_)) => {}
            Ok(None) => {
                return ToolResult::Error(format!(
                    "You must read_file before overwriting. No read recorded for '{}'",
                    path_str
                ));
            }
            Err(e) => {
                return ToolResult::Error(format!("Failed to check file read record: {}", e));
            }
        };

        let read_path = path.clone();
        let current_contents = match with_agent_fs(fs_user.as_deref(), move || {
            std::fs::read_to_string(&read_path)
        })
        .await
        {
            Ok(Ok(c)) => c,
            Ok(Err(e)) => {
                return ToolResult::Error(format!("Failed to read '{}': {}", path_str, e))
            }
            Err(e) => return ToolResult::Error(format!("Failed to read '{}': {}", path_str, e)),
        };

        let current_hash = sha256_hex(&current_contents);
        if current_hash != expected {
            return ToolResult::Error(format!(
                "File has changed since you read it. Expected {}, got {}. Re-read the file.",
                expected, current_hash
            ));
        }
    }

    let write_path = path.clone();
    let content_owned = content.to_string();
    let write_res = with_agent_fs(fs_user.as_deref(), move || {
        if !file_exists {
            if let Some(parent) = write_path.parent() {
                if !parent.exists() {
                    std::fs::create_dir_all(parent)?;
                }
            }
        }
        std::fs::write(&write_path, content_owned.as_bytes())
    })
    .await;
    match write_res {
        Ok(Ok(())) => {}
        Ok(Err(e)) => return ToolResult::Error(format!("Failed to write '{}': {}", path_str, e)),
        Err(e) => return ToolResult::Error(format!("Failed to write '{}': {}", path_str, e)),
    }

    let new_hash = sha256_hex(content);

    if let Err(e) = db::upsert_file_read(ctx.pool, ctx.agent_id, &abs_path, &new_hash).await {
        tracing::warn!(
            agent_id = %ctx.agent_id,
            path = %abs_path,
            error = %e,
            "write_file: failed to update file read hash in DB"
        );
    }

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
