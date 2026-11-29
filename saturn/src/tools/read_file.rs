//! read_file tool: reads contents with hash tracking for optimistic
//! concurrency. Supports text and binary files (images, PDFs).

use super::agent_fs::with_agent_fs;
use super::protected::validate_agent_tool_path;
use super::{ToolContext, ToolResult};
use crate::db;
use genai::chat::{ContentPart, Tool};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::path::Path;
use tokio::sync::OwnedMutexGuard;
use tracing::debug;

pub fn tool() -> Tool {
    Tool::new("read_file")
        .with_description(
            "Read a file's contents. Returns content, SHA256 hash, and metadata. \
             The hash is used for optimistic concurrency: you must provide it when editing. \
             Use offset/limit to read large files in windows (hash is always of the full file). \
             Supports binary files (images: png/jpg/gif/webp, documents: pdf) — returns metadata \
             and the binary content is automatically made visible to you.",
        )
        .with_schema(json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "Path to the file to read. Relative paths resolve in your private workspace; use absolute paths for files elsewhere (e.g. the shared workspace)."
                },
                "offset": {
                    "type": "integer",
                    "description": "Start line (1-based, default: 1)"
                },
                "limit": {
                    "type": "integer",
                    "description": "Maximum number of lines to return (default: all, capped by config)"
                }
            },
            "required": ["path"]
        }))
}

pub async fn exec(ctx: &ToolContext<'_>, args: &Value) -> ToolResult {
    let Some(path_str) = args.get("path").and_then(|v| v.as_str()) else {
        return ToolResult::Error("Missing 'path'".into());
    };

    let offset = args
        .get("offset")
        .and_then(|v| v.as_u64())
        .map(|v| v.max(1) as usize)
        .unwrap_or(1);

    let limit = args
        .get("limit")
        .and_then(|v| v.as_u64())
        .map(|v| v as usize);

    let path = resolve_path(ctx, path_str);
    let abs_path = path.to_string_lossy().to_string();

    if let Err(e) = validate_agent_tool_path(ctx, &path, "accessed").await {
        return ToolResult::Error(e);
    }

    debug!(
        agent_id = %ctx.agent_id,
        path = %abs_path,
        offset = %offset,
        limit = ?limit,
        "read_file: reading"
    );

    if is_binary_extension(&path) {
        return read_binary(ctx, &path, path_str).await;
    }

    let fs_user = ctx.config.bash.user.clone();
    let read_path = path.clone();
    let policy = super::agent_fs::OpenPolicy::of(ctx);
    let read_res = match with_agent_fs(fs_user.as_deref(), move || {
        super::agent_fs::read_bound_text(&read_path, &policy)
    })
    .await
    {
        Ok(r) => r,
        Err(e) => return ToolResult::Error(format!("Failed to read '{}': {}", path_str, e)),
    };

    match read_res {
        Ok(contents) => {
            let file_hash = sha256_hex(&contents);

            if let Err(e) =
                db::upsert_file_read(ctx.pool, ctx.agent_id, &abs_path, &file_hash).await
            {
                tracing::warn!(
                    agent_id = %ctx.agent_id,
                    path = %abs_path,
                    error = %e,
                    "read_file: failed to track read in DB"
                );
            }

            read_text(ctx, &path, &file_hash, &contents, offset, limit)
        }
        Err(e) => {
            if e.kind() == std::io::ErrorKind::InvalidData {
                debug!(
                    agent_id = %ctx.agent_id,
                    path = %abs_path,
                    "read_file: text read failed (invalid UTF-8), falling back to binary"
                );
                read_binary(ctx, &path, path_str).await
            } else {
                ToolResult::Error(format!("Failed to read '{}': {}", path_str, e))
            }
        }
    }
}

/// Returns true for file extensions known to be binary (images, PDFs).
pub fn is_binary_extension(path: &Path) -> bool {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_lowercase();
    matches!(
        ext.as_str(),
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "pdf"
    )
}

/// Read a file into `ContentPart`s — Binary (by extension or UTF-8 fallback)
/// or Text. The caller MUST perform the actual call inside the worker filesystem
/// domain and apply its relevant containment/protected-path policy. Earlier
/// pathname validation alone is not authority to read from the core filesystem.
pub fn read_as_content_parts(path: &Path) -> Result<Vec<ContentPart>, std::io::Error> {
    let bytes = super::agent_fs::read_regular(path)?;
    Ok(explicit_parts_from_bytes(path, bytes))
}

pub(crate) fn attachment_parts_from_bytes(path: &Path, bytes: Vec<u8>) -> Vec<ContentPart> {
    let mime = mime_guess::from_path(path).first_or_octet_stream();
    let media = mime.essence_str().starts_with("image/")
        || mime.essence_str().starts_with("audio/")
        || mime.essence_str().starts_with("video/")
        || is_binary_extension(path);
    if !media && (mime.essence_str().starts_with("text/") || std::str::from_utf8(&bytes).is_ok()) {
        use sha2::Digest;
        let filename = path.file_name().and_then(|n| n.to_str()).unwrap_or("file");
        let hash = hex::encode(Sha256::digest(&bytes));
        return vec![ContentPart::Text(format!(
            "[File: {filename} ({mime})] at {}; {} bytes; sha256={hash}. Use read_upload with filename or read_file to read it explicitly.",
            path.display(), bytes.len()
        ))];
    }
    content_parts_from_bytes(path, bytes, false)
}

pub(crate) fn explicit_parts_from_bytes(path: &Path, bytes: Vec<u8>) -> Vec<ContentPart> {
    let mime = mime_guess::from_path(path).first_or_octet_stream();
    let inline_text = (mime.essence_str().starts_with("text/")
        && !matches!(mime.essence_str(), "text/html" | "text/xml"))
        || matches!(
            mime.essence_str(),
            "application/json" | "application/javascript"
        );
    content_parts_from_bytes(path, bytes, inline_text)
}

/// Convert already pinned/captured bytes without reopening a mutable path.
pub(crate) fn content_parts_from_bytes(
    path: &Path,
    bytes: Vec<u8>,
    inline_text: bool,
) -> Vec<ContentPart> {
    if inline_text && !is_binary_extension(path) {
        if let Ok(contents) = std::str::from_utf8(&bytes) {
            let filename = path.file_name().and_then(|n| n.to_str()).unwrap_or("file");
            return vec![ContentPart::Text(format!(
                "\n--- File: {filename} ---\n{contents}\n--- End file ---"
            ))];
        }
    }
    use base64::Engine as _;
    vec![ContentPart::from_binary_base64(
        mime_guess::from_path(path)
            .first_or_octet_stream()
            .to_string(),
        base64::engine::general_purpose::STANDARD.encode(bytes),
        path.file_name()
            .and_then(|name| name.to_str())
            .map(str::to_owned),
    )]
}

/// Read a text file, applying offset/limit windowing.
fn read_text(
    ctx: &ToolContext<'_>,
    path: &Path,
    file_hash: &str,
    contents: &str,
    offset: usize,
    limit: Option<usize>,
) -> ToolResult {
    let abs_path = path.to_string_lossy();

    let all_lines: Vec<&str> = contents.lines().collect();
    let total_lines = all_lines.len();

    let start_idx = (offset - 1).min(total_lines);

    let max_lines = ctx.config.read_file.max_lines;
    let effective_limit = match limit {
        Some(l) => l.min(max_lines),
        None => max_lines,
    };

    let end_idx = (start_idx + effective_limit).min(total_lines);
    let truncated = end_idx < total_lines && limit.is_none();

    let window: Vec<String> = all_lines[start_idx..end_idx]
        .iter()
        .enumerate()
        .map(|(i, line)| format!("{:>6}\t{}", start_idx + i + 1, line))
        .collect();
    let content = window.join("\n");

    debug!(
        agent_id = %ctx.agent_id,
        path = %abs_path,
        hash = %file_hash,
        total_lines = %total_lines,
        "read_file: text read complete"
    );

    ToolResult::Success(json!({
        "content": content,
        "file_hash": file_hash,
        "total_lines": total_lines,
        "start_line": start_idx + 1,
        "end_line": end_idx,
        "truncated": truncated
    }))
}

/// Read a binary file, returning metadata + binary content part.
async fn read_binary(ctx: &ToolContext<'_>, path: &Path, path_str: &str) -> ToolResult {
    let abs_path = path.to_string_lossy();

    let fs_user = ctx.config.bash.user.clone();
    let max_bytes = ctx.config.read_file.max_binary_read_bytes as u64;
    let read_path = path.to_path_buf();
    let policy = super::agent_fs::OpenPolicy::of(ctx);
    let bytes = match with_agent_fs(fs_user.as_deref(), move || {
        super::agent_fs::read_bound_limited(&read_path, &policy, max_bytes)
    })
    .await
    {
        Ok(Ok(bytes)) => bytes,
        Ok(Err(error)) => {
            return ToolResult::Error(format!("Failed to read binary '{path_str}': {error}"))
        }
        Err(error) => {
            return ToolResult::Error(format!("Failed to read binary '{path_str}': {error}"))
        }
    };
    let size_bytes = bytes.len() as u64;
    let binary_part = content_parts_from_bytes(path, bytes, false).remove(0);

    let mime_type = mime_guess::from_path(path)
        .first_or_octet_stream()
        .to_string();

    debug!(
        agent_id = %ctx.agent_id,
        path = %abs_path,
        mime = %mime_type,
        size = size_bytes,
        "read_file: binary read complete"
    );

    ToolResult::SuccessWithBinary(
        json!({
            "type": "binary",
            "path": abs_path,
            "mime_type": mime_type,
            "size_bytes": size_bytes,
        }),
        vec![binary_part],
    )
}

/// Resolve a tool `path` arg; relative paths land in the agent's workspace,
/// mirroring bash's working-dir order (workspace > config working_dir > cwd).
pub(super) fn resolve_path(ctx: &ToolContext<'_>, path_str: &str) -> std::path::PathBuf {
    resolve_path_from(
        path_str,
        ctx.workspace_dir,
        ctx.config.bash.working_dir.as_deref(),
    )
}

pub(super) fn resolve_path_from(
    path_str: &str,
    workspace_dir: Option<&Path>,
    working_dir: Option<&str>,
) -> std::path::PathBuf {
    let path = Path::new(path_str);
    if path.is_absolute() {
        path.to_path_buf()
    } else if let Some(ws) = workspace_dir {
        ws.join(path)
    } else if let Some(wd) = working_dir {
        Path::new(wd).join(path)
    } else {
        std::env::current_dir().unwrap_or_default().join(path)
    }
}

pub(super) fn sha256_hex(data: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data.as_bytes());
    hex::encode(hasher.finalize())
}

/// Optimistic-concurrency read gate shared by write_file/edit_file: require a
/// prior read record, re-read the file, and verify its hash still matches
/// `expected`. Returns the current contents, or the caller-facing `ToolResult`
/// error to return verbatim. Runs under the caller's `file_lock` guard, so the
/// re-read and hash check can't race a concurrent write. `action` names the
/// operation in the "must read_file before …" message (e.g. "overwriting").
pub(super) async fn read_verified(
    ctx: &ToolContext<'_>,
    path: &Path,
    path_str: &str,
    abs_path: &str,
    expected: &str,
    action: &str,
) -> Result<String, ToolResult> {
    match db::get_file_read(ctx.pool, ctx.agent_id, abs_path).await {
        Ok(Some(_)) => {}
        Ok(None) => {
            return Err(ToolResult::Error(format!(
                "You must read_file before {}. No read recorded for '{}'",
                action, path_str
            )));
        }
        Err(e) => {
            return Err(ToolResult::Error(format!(
                "Failed to check file read record: {}",
                e
            )));
        }
    };

    let fs_user = ctx.config.bash.user.clone();
    let read_path = path.to_path_buf();
    let policy = super::agent_fs::OpenPolicy::of(ctx);
    let current_contents = match with_agent_fs(fs_user.as_deref(), move || {
        super::agent_fs::read_bound_text(&read_path, &policy)
    })
    .await
    {
        Ok(Ok(c)) => c,
        Ok(Err(e)) => {
            return Err(ToolResult::Error(format!(
                "Failed to read '{}': {}",
                path_str, e
            )))
        }
        Err(e) => {
            return Err(ToolResult::Error(format!(
                "Failed to read '{}': {}",
                path_str, e
            )))
        }
    };

    let current_hash = sha256_hex(&current_contents);
    if current_hash != expected {
        return Err(ToolResult::Error(format!(
            "File has changed since you read it. Expected {}, got {}. Re-read the file.",
            expected, current_hash
        )));
    }

    Ok(current_contents)
}

/// Write `contents` to `path` and refresh the DB read hash so the same agent
/// can immediately edit again without a re-read. Creates parent dirs first when
/// `create_parents` is set (write_file's new-file case). Returns the new hash,
/// or the caller-facing error `ToolResult`. A failed hash upsert only warns —
/// the write already succeeded.
pub(super) async fn write_and_track(
    ctx: &ToolContext<'_>,
    path: &Path,
    path_str: &str,
    abs_path: &str,
    contents: &str,
    create_parents: bool,
    path_guard: OwnedMutexGuard<()>,
) -> Result<String, ToolResult> {
    let write_path = path.to_path_buf();
    let policy = super::agent_fs::OpenPolicy::of(ctx);
    let write_contents = contents.to_string();
    let write_res = guarded_file_mutation(
        ctx.pool,
        ctx.agent_id,
        ctx.workspace.enabled,
        ctx.config.bash.user.clone(),
        path_guard,
        move || {
            if create_parents {
                if let Some(parent) = write_path.parent() {
                    if !parent.exists() {
                        std::fs::create_dir_all(parent)?;
                    }
                }
            }
            super::agent_fs::write_bound(&write_path, &policy, write_contents.as_bytes())
        },
    )
    .await;
    match write_res {
        Ok(Ok(())) => {}
        Ok(Err(e)) => {
            return Err(ToolResult::Error(format!(
                "Failed to write '{}': {}",
                path_str, e
            )))
        }
        Err(e) => {
            return Err(ToolResult::Error(format!(
                "Failed to write '{}': {}",
                path_str, e
            )))
        }
    }

    let new_hash = sha256_hex(contents);

    if let Err(e) = db::upsert_file_read(ctx.pool, ctx.agent_id, abs_path, &new_hash).await {
        tracing::warn!(
            agent_id = %ctx.agent_id,
            path = %abs_path,
            error = %e,
            "failed to update file read hash in DB"
        );
    }

    Ok(new_hash)
}

/// Retain path then workspace exclusion until detached worker I/O finishes.
async fn guarded_file_mutation(
    pool: &sqlx::SqlitePool,
    agent_id: &str,
    workspace_enabled: bool,
    fs_user: Option<String>,
    path_guard: OwnedMutexGuard<()>,
    mutation: impl FnOnce() -> std::io::Result<()> + Send + 'static,
) -> Result<std::io::Result<()>, String> {
    let pool = pool.clone();
    let agent_id = agent_id.to_string();
    tokio::spawn(async move {
        let _path_guard = path_guard;
        let _guard = if workspace_enabled {
            Some(crate::workspace::lock_agent_workspace(&agent_id).await)
        } else {
            None
        };
        if workspace_enabled {
            match db::get_agent(&pool, &agent_id).await {
                Ok(Some(agent)) if agent.status != db::AgentStatus::Terminated => {}
                Ok(_) => return Err("agent terminated before file write".to_string()),
                Err(e) => return Err(format!("could not check agent status: {e}")),
            }
        }
        with_agent_fs(fs_user.as_deref(), mutation).await
    })
    .await
    .map_err(|e| format!("write task join error: {e}"))?
}

#[cfg(test)]
mod tests {
    use super::{guarded_file_mutation, resolve_path_from};
    use crate::db;
    use crate::tools::{file_lock, ToolContext, ToolResult};
    use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
    use std::future::Future;
    use std::path::{Path, PathBuf};

    async fn test_agent() -> (tempfile::TempDir, sqlx::SqlitePool, db::Agent) {
        let db_dir = tempfile::TempDir::new().unwrap();
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(
                SqliteConnectOptions::new()
                    .filename(db_dir.path().join("test.db"))
                    .create_if_missing(true)
                    .foreign_keys(true),
            )
            .await
            .unwrap();
        db::run_migrations(&pool).await.unwrap();
        let agent = db::create_agent(
            &pool,
            "file-writer",
            None,
            None,
            None,
            None,
            None,
            None,
            false,
        )
        .await
        .unwrap();
        (db_dir, pool, agent)
    }

    #[tokio::test]
    async fn terminated_agent_write_does_not_recreate_private_directory() {
        let (_db_dir, pool, agent) = test_agent().await;
        let tmp = tempfile::TempDir::new().unwrap();
        let file = tmp.path().join("agents").join(&agent.id).join("new.txt");
        db::force_terminate_agent(&pool, &agent.id).await.unwrap();
        let path_guard = file_lock(file.to_str().unwrap()).lock_owned().await;
        let write_path = file.clone();
        let result = guarded_file_mutation(&pool, &agent.id, true, None, path_guard, move || {
            std::fs::create_dir_all(write_path.parent().unwrap())?;
            super::super::agent_fs::write_regular(&write_path, b"late write")
        })
        .await;
        assert!(result.is_err());
        assert!(!file.parent().unwrap().exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cancelled_file_tool_finishes_mutation_before_termination_cleanup() {
        let (_db_dir, pool, agent) = test_agent().await;
        let tmp = tempfile::TempDir::new().unwrap();
        let dir = tmp.path().join("agents").join(&agent.id);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("blocked-write");
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let pool2 = pool.clone();
        let id = agent.id.clone();
        let path_guard = file_lock(file.to_str().unwrap()).lock_owned().await;
        let writer = tokio::spawn(async move {
            // Regular-inode-only writes reject FIFO. Block at the internal
            // mutation boundary, then perform an actual regular-file write.
            guarded_file_mutation(&pool2, &id, true, None, path_guard, move || {
                ready_tx.send(()).unwrap();
                release_rx.recv().unwrap();
                super::super::agent_fs::write_regular(&file, b"completed regular write")
            })
            .await
        });
        tokio::time::timeout(std::time::Duration::from_secs(2), ready_rx)
            .await
            .expect("writer reached the synchronous mutation boundary")
            .unwrap();
        writer.abort();
        let _ = writer.await;
        let ws = crate::config::WorkspaceConfig {
            enabled: true,
            root: tmp.path().display().to_string(),
            ..Default::default()
        };
        let (events, _) = tokio::sync::broadcast::channel(16);
        let pool2 = pool.clone();
        let id = agent.id.clone();
        let termination = tokio::spawn(async move {
            crate::lifecycle::terminate(
                &pool2,
                &events,
                &ws,
                &crate::InterruptMap::default(),
                &id,
                "test",
            )
            .await
            .unwrap()
        });
        let premature = tokio::time::timeout(std::time::Duration::from_millis(150), async {
            loop {
                if db::get_agent(&pool, &agent.id)
                    .await
                    .unwrap()
                    .unwrap()
                    .status
                    == db::AgentStatus::Terminated
                {
                    return;
                }
                tokio::task::yield_now().await;
            }
        })
        .await;
        assert!(
            premature.is_err(),
            "a cancelled write released the cleanup gate"
        );
        release_tx.send(()).unwrap();
        let outcome = termination.await.unwrap();
        assert!(outcome.transitioned && outcome.workspace_cleaned);
        assert!(!dir.exists());
    }

    #[tokio::test]
    async fn cancelled_mutation_keeps_stale_competitors_behind_path_gate() {
        for workspace_enabled in [false, true] {
            for tool in ["write_file", "edit_file"] {
                let (_db_dir, pool, agent) = test_agent().await;
                let tmp = tempfile::tempdir().unwrap();
                let file = tmp.path().join("shared.txt");
                std::fs::write(&file, "original").unwrap();
                let mut config = crate::config::Config::default();
                config.workspace.enabled = workspace_enabled;
                let ctx = ToolContext {
                    pool: &pool,
                    agent_id: &agent.id,
                    config: &config.tools,
                    workspace: &config.workspace,
                    limits: &config.limits,
                    skills: &config.skills,
                    mcp_config: &config.mcp,
                    api: &config.api,
                    events: &tokio::sync::broadcast::channel(16).0,
                    sandbox: &Default::default(),
                    protected_paths: &Default::default(),
                    uploads_dir: tmp.path().to_str().unwrap(),
                    injected_integrations: &[],
                    resolved_tiers: &config.resolve_tiers().unwrap(),
                    workspace_dir: None,
                    shared_dir: None,
                    github: None,
                    github_config: &config.github,
                    credential_key: &crate::credentials::CredentialKey::from_secret(
                        "synthetic file-tool test key",
                    ),
                    mcp: &crate::mcp::McpSupervisor::new(pool.clone(), Default::default()),
                    demos: Default::default(),
                    mcp_namespace_map: &std::collections::HashMap::new(),
                    ephemeral_parent_id: None,
                    is_skill_scout: false,
                    interrupt_map: &crate::InterruptMap::default(),
                    sync_parked: &crate::skills::sync_wait::new_parked(),
                    watcher_runtime: &crate::watcher::WatcherRuntime::new(),
                };
                let hash = match super::exec(&ctx, &serde_json::json!({"path": file})).await {
                    ToolResult::Success(value) => value["file_hash"].as_str().unwrap().to_string(),
                    _ => panic!("read_file did not record the original hash"),
                };
                let args = serde_json::json!({
                    "path": file,
                    "content": "stale overwrite",
                    "old_string": "original",
                    "new_string": "stale edit",
                    "expected_hash": hash,
                });
                let path_lock = file_lock(file.to_str().unwrap());
                let path_guard = path_lock.clone().lock_owned().await;
                let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
                let (release_tx, release_rx) = std::sync::mpsc::channel();
                let writer_pool = pool.clone();
                let writer_id = agent.id.clone();
                let write_path = file.clone();
                let writer = tokio::spawn(async move {
                    guarded_file_mutation(
                        &writer_pool,
                        &writer_id,
                        workspace_enabled,
                        None,
                        path_guard,
                        move || {
                            ready_tx.send(()).unwrap();
                            release_rx.recv().unwrap();
                            super::super::agent_fs::write_regular(&write_path, b"winner")
                        },
                    )
                    .await
                });
                tokio::time::timeout(std::time::Duration::from_secs(2), ready_rx)
                    .await
                    .unwrap()
                    .unwrap();
                writer.abort();
                assert!(writer.await.unwrap_err().is_cancelled());
                assert!(
                    path_lock.try_lock().is_err(),
                    "cancelled caller released path gate"
                );

                let competitor = crate::tools::execute_tool(&ctx, tool, &args);
                tokio::pin!(competitor);
                std::future::poll_fn(|cx| {
                    assert!(competitor.as_mut().poll(cx).is_pending());
                    std::task::Poll::Ready(())
                })
                .await;
                release_tx.send(()).unwrap();
                let result = tokio::time::timeout(std::time::Duration::from_secs(2), competitor)
                    .await
                    .unwrap();
                match result {
                    ToolResult::Error(error) => assert!(
                        error.contains("File has changed since you read it"),
                        "{tool}: {error}"
                    ),
                    _ => panic!("{tool} accepted a stale hash after cancellation"),
                }
                assert_eq!(std::fs::read(&file).unwrap(), b"winner");
            }
        }
    }

    #[test]
    fn absolute_path_passes_through() {
        let ws = Path::new("/data/workspace/agents/a1");
        let resolved = resolve_path_from("/etc/hosts", Some(ws), Some("/workspace"));
        assert_eq!(resolved, PathBuf::from("/etc/hosts"));
    }

    #[test]
    fn relative_path_lands_in_agent_workspace() {
        let ws = Path::new("/data/workspace/agents/a1");
        let resolved = resolve_path_from("windtunnel/index.html", Some(ws), Some("/workspace"));
        assert_eq!(
            resolved,
            PathBuf::from("/data/workspace/agents/a1/windtunnel/index.html")
        );
    }

    #[test]
    fn relative_path_falls_back_to_config_working_dir() {
        let resolved = resolve_path_from("notes.md", None, Some("/workspace"));
        assert_eq!(resolved, PathBuf::from("/workspace/notes.md"));
    }

    #[test]
    fn relative_path_falls_back_to_cwd_last() {
        let resolved = resolve_path_from("notes.md", None, None);
        let expected = std::env::current_dir().unwrap().join("notes.md");
        assert_eq!(resolved, expected);
    }
}
