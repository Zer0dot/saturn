//! read_file tool: reads contents with hash tracking for optimistic
//! concurrency. Supports text and binary files (images, PDFs).

use super::agent_fs::{with_agent_fs, Verified};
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
            "Read text (offset/limit) with full-file SHA256 for edits. Images and PDFs include metadata and binary content.",
        )
        .with_schema(json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "Private workspace relative or absolute."
                },
                "offset": {
                    "type": "integer",
                    "description": "First line (default 1)"
                },
                "limit": {
                    "type": "integer",
                    "description": "Line count (capped)"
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
/// `expected`. Returns the verified file, or the caller-facing `ToolResult`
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
) -> Result<Verified, ToolResult> {
    match db::get_file_read(ctx.pool, ctx.agent_id, abs_path).await {
        Ok(Some(record)) if record.file_hash != expected => {
            return Err(ToolResult::Error(
                "expected_hash does not match your recorded read. Re-read the file.".into(),
            ));
        }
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
    let verified = match with_agent_fs(fs_user.as_deref(), move || {
        super::agent_fs::read_bound_verified(&read_path, &policy)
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

    let current_hash = sha256_hex(&verified.contents);
    if current_hash != expected {
        return Err(ToolResult::Error(format!(
            "File has changed since you read it. Expected {}, got {}. Re-read the file.",
            expected, current_hash
        )));
    }

    Ok(verified)
}

/// How [`write_and_track`] may touch the path.
pub(super) enum WriteMode {
    /// A new file; an existing name is never overwritten.
    Create,
    /// The verified file, only if it is unchanged.
    Replace(Verified),
}

/// Write `contents` to `path` and refresh the DB read hash so the same agent
/// can immediately edit again without a re-read; a new file gets its parents.
/// Returns the new hash, or the caller-facing error `ToolResult`. A failed
/// hash upsert only warns — the write already succeeded.
pub(super) async fn write_and_track(
    ctx: &ToolContext<'_>,
    path: &Path,
    path_str: &str,
    abs_path: &str,
    contents: &str,
    mode: WriteMode,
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
            #[cfg(test)]
            super::agent_fs::seam::run("mutation", &write_path);
            let bytes = write_contents.as_bytes();
            match &mode {
                WriteMode::Create => super::agent_fs::write_bound_new(&write_path, &policy, bytes),
                WriteMode::Replace(verified) => {
                    super::agent_fs::write_bound_replace(&write_path, &policy, verified, bytes)
                }
            }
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

    struct Fixture {
        config: crate::config::Config,
        tiers: crate::config::ResolvedTiers,
        events: tokio::sync::broadcast::Sender<crate::events::SystemEvent>,
        key: crate::credentials::CredentialKey,
        mcp: crate::mcp::McpSupervisor,
        mcp_map: std::collections::HashMap<String, (String, String)>,
        interrupts: crate::InterruptMap,
        parked: crate::skills::sync_wait::SyncParked,
        watchers: crate::watcher::WatcherRuntime,
        sandbox: crate::tools::sandbox::SandboxPolicy,
        protected: crate::tools::protected::ProtectedPaths,
    }

    impl Fixture {
        fn new(pool: &sqlx::SqlitePool, protected: &[&Path]) -> Self {
            let config = crate::config::Config::default();
            let protected: Vec<String> =
                protected.iter().map(|p| p.display().to_string()).collect();
            Self {
                tiers: config.resolve_tiers().unwrap(),
                config,
                events: tokio::sync::broadcast::channel(16).0,
                key: crate::credentials::CredentialKey::from_secret("synthetic file-tool test key"),
                mcp: crate::mcp::McpSupervisor::new(pool.clone(), Default::default()),
                mcp_map: Default::default(),
                interrupts: Default::default(),
                parked: crate::skills::sync_wait::new_parked(),
                watchers: crate::watcher::WatcherRuntime::new(),
                sandbox: Default::default(),
                protected: crate::tools::protected::ProtectedPaths::from_config(&protected),
            }
        }

        fn ctx<'a>(&'a self, pool: &'a sqlx::SqlitePool, agent_id: &'a str) -> ToolContext<'a> {
            ToolContext {
                pool,
                agent_id,
                config: &self.config.tools,
                workspace: &self.config.workspace,
                limits: &self.config.limits,
                skills: &self.config.skills,
                mcp_config: &self.config.mcp,
                api: &self.config.api,
                events: &self.events,
                sandbox: &self.sandbox,
                protected_paths: &self.protected,
                uploads_dir: "",
                injected_integrations: &[],
                resolved_tiers: &self.tiers,
                workspace_dir: None,
                shared_dir: None,
                github: None,
                github_config: &self.config.github,
                credential_key: &self.key,
                mcp: &self.mcp,
                demos: Default::default(),
                mcp_namespace_map: &self.mcp_map,
                ephemeral_parent_id: None,
                is_skill_scout: false,
                interrupt_map: &self.interrupts,
                sync_parked: &self.parked,
                watcher_runtime: &self.watchers,
            }
        }
    }

    #[tokio::test]
    async fn batch_edits_validate_one_snapshot_and_refresh_the_guard() {
        use crate::tools::execute_tool;
        use serde_json::json;
        let (dir, pool, agent) = test_agent().await;
        let fixture = Fixture::new(&pool, &[]);
        let ctx = fixture.ctx(&pool, &agent.id);
        let file = dir.path().join("batch.txt");
        let original = "左right\r\naaa";
        let hash = super::sha256_hex(original);
        std::fs::write(&file, original).unwrap();
        let edits = json!([
            {"old_string":"right", "new_string":"左"},
            {"old_string":"左", "new_string":"right"}
        ]);
        let valid = json!({"path":file, "expected_hash":hash, "edits":edits});
        assert!(matches!(
            execute_tool(&ctx, "edit_file", &valid).await,
            ToolResult::Error(_)
        ));
        assert!(matches!(
            super::exec(&ctx, &json!({"path":file})).await,
            ToolResult::Success(_)
        ));
        for bad in [
            json!({"edits":[]}),
            json!({"edits":edits,"replace_all":true}),
            json!({"edits":edits,"old_string":"左","new_string":""}),
            json!({"old_string":"","new_string":"!","replace_all":true}),
            json!({"old_string":"aa","new_string":"X"}),
            json!({"edits":[edits[0], {"old_string":"","new_string":"x"}]}),
            json!({"edits":[edits[0], {"old_string":"missing","new_string":""}]}),
            json!({"edits":[edits[0], {"old_string":"aa","new_string":"x"}]}),
            json!({"edits":[edits[0], {"old_string":"左r","new_string":""}]}),
            json!({"edits":[edits[0], edits[0]]}),
        ] {
            let mut args = bad;
            args["path"] = json!(file);
            args["expected_hash"] = json!(hash);
            assert!(
                matches!(
                    execute_tool(&ctx, "edit_file", &args).await,
                    ToolResult::Error(_)
                ),
                "{args}"
            );
            assert_eq!(std::fs::read_to_string(&file).unwrap(), original);
        }
        let ToolResult::Success(updated) = execute_tool(&ctx, "edit_file", &valid).await else {
            panic!("valid batch rejected")
        };
        let result = "right左\r\naaa";
        assert_eq!(updated["new_hash"], super::sha256_hex(result));
        assert_eq!(updated["replacements"], 2);
        assert!(matches!(
            execute_tool(&ctx, "edit_file", &valid).await,
            ToolResult::Error(_)
        ));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), result);
        let follow = json!({"path":file,"expected_hash":updated["new_hash"],"old_string":"a","new_string":"","replace_all":true});
        assert!(matches!(
            execute_tool(&ctx, "edit_file", &follow).await,
            ToolResult::Success(_)
        ));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "right左\r\n");
    }

    #[tokio::test]
    async fn guarded_overwrite_never_creates_or_accepts_an_unread_revision() {
        use crate::tools::write_file::exec as write;
        use serde_json::json;
        let (dir, pool, agent) = test_agent().await;
        let fixture = Fixture::new(&pool, &[]);
        let ctx = fixture.ctx(&pool, &agent.id);
        let path = dir.path().join("guarded.txt");
        let create = json!({"path":path,"content":"old"});
        assert!(matches!(write(&ctx, &create).await, ToolResult::Success(_)));
        std::fs::write(&path, "external").unwrap();
        let mut args =
            json!({"path":path,"content":"new","expected_hash":super::sha256_hex("external")});
        assert!(matches!(write(&ctx, &args).await, ToolResult::Error(_)));
        assert_eq!(std::fs::read(&path).unwrap(), b"external");
        std::fs::remove_file(&path).unwrap();
        args["expected_hash"] = json!(super::sha256_hex("old"));
        assert!(
            matches!(write(&ctx,&args).await, ToolResult::Error(e) if e.contains("target_missing"))
        );
        args["expected_hash"] = json!(null);
        assert!(matches!(write(&ctx, &args).await, ToolResult::Error(_)));
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn approved_write_uses_the_pinned_parent_and_normal_tool_result() {
        use crate::tools::agent_fs::{
            with_approved_target, with_retry_window, ApprovedTarget, WritePin,
        };
        let (_db_dir, pool, agent) = test_agent().await;
        let fixture = Fixture::new(&pool, &[]);
        let ctx = fixture.ctx(&pool, &agent.id);
        let temp = tempfile::tempdir().unwrap();
        let parent = temp.path().join("original");
        std::fs::create_dir(&parent).unwrap();
        let path = parent.join("fictional.txt");
        let args = serde_json::json!({ "path": path, "content": "fictional original" });
        let pin = WritePin::capture(&ctx, path.to_str().unwrap())
            .await
            .unwrap();
        let (_tx, rx) = tokio::sync::watch::channel(None);
        let expires = tokio::time::Instant::now() + std::time::Duration::from_secs(60);
        let outcome = with_retry_window(
            expires,
            rx.clone(),
            with_approved_target(
                Some(ApprovedTarget::RetryWrite(pin)),
                crate::tools::execute_tool(&ctx, "write_file", &args),
            ),
        )
        .await;
        assert!(
            matches!(outcome, ToolResult::Success(v) if v["created"] == true && v["new_hash"] == super::sha256_hex("fictional original"))
        );
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "fictional original"
        );

        let second = parent.join("never-created.txt");
        let second_args = serde_json::json!({ "path": second, "content": "must not write" });
        let pin = WritePin::capture(&ctx, second.to_str().unwrap())
            .await
            .unwrap();
        std::fs::rename(&parent, temp.path().join("moved")).unwrap();
        std::fs::create_dir(&parent).unwrap();
        let drifted = with_retry_window(
            expires,
            rx,
            with_approved_target(
                Some(ApprovedTarget::RetryWrite(pin)),
                crate::tools::execute_tool(&ctx, "write_file", &second_args),
            ),
        )
        .await;
        assert!(matches!(drifted, ToolResult::Error(_)));
        assert!(!second.exists());
        assert!(!temp.path().join("moved/never-created.txt").exists());
    }

    #[tokio::test]
    async fn approved_edit_still_checks_the_opened_inode_and_cancellation() {
        use crate::tools::agent_fs::{
            with_approved_target, with_retry_window, ApprovedTarget, WritePin,
        };
        let (_db_dir, pool, agent) = test_agent().await;
        let fixture = Fixture::new(&pool, &[]);
        let ctx = fixture.ctx(&pool, &agent.id);
        let temp = tempfile::tempdir().unwrap();
        let path = std::fs::canonicalize(temp.path())
            .unwrap()
            .join("fictional.txt");
        std::fs::write(&path, "before").unwrap();
        assert!(matches!(
            crate::tools::execute_tool(&ctx, "read_file", &serde_json::json!({ "path": path }))
                .await,
            ToolResult::Success(_)
        ));
        let args = serde_json::json!({ "path": path, "old_string": "before", "new_string": "after", "expected_hash": super::sha256_hex("before") });
        let pin = WritePin::capture(&ctx, path.to_str().unwrap())
            .await
            .unwrap();
        let original = temp.path().join("moved.txt");
        std::fs::rename(&path, &original).unwrap();
        std::fs::write(&path, "before").unwrap();
        let (tx, rx) = tokio::sync::watch::channel(None);
        let expires = tokio::time::Instant::now() + std::time::Duration::from_secs(60);
        let drifted = with_retry_window(
            expires,
            rx.clone(),
            with_approved_target(
                Some(ApprovedTarget::RetryWrite(pin)),
                crate::tools::execute_tool(&ctx, "edit_file", &args),
            ),
        )
        .await;
        assert!(matches!(drifted, ToolResult::Error(_)));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "before");
        assert_eq!(std::fs::read_to_string(original).unwrap(), "before");

        let pin = WritePin::capture(&ctx, path.to_str().unwrap())
            .await
            .unwrap();
        crate::tools::agent_fs::seam::before("mutation", &path, move || {
            tx.send(Some(crate::interrupt::InterruptCause::OperatorStop))
                .unwrap();
        });
        let stopped = with_retry_window(
            expires,
            rx,
            with_approved_target(
                Some(ApprovedTarget::RetryWrite(pin)),
                crate::tools::execute_tool(&ctx, "edit_file", &args),
            ),
        )
        .await;
        assert!(matches!(stopped, ToolResult::Error(e) if e.contains("expired or was cancelled")));
        assert_eq!(std::fs::read_to_string(path).unwrap(), "before");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn dispatched_file_tools_open_only_the_approved_target() {
        use crate::tools::agent_fs::{with_approved_target, ApprovedTarget};
        let (_db_dir, pool, agent) = test_agent().await;
        let fixture = Fixture::new(&pool, &[]);
        let ctx = fixture.ctx(&pool, &agent.id);
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let (ws, host) = (root.join("ws"), root.join("host"));
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(&host).unwrap();
        std::fs::write(host.join("key"), "HOST KEY").unwrap();
        let note = ws.join("note.txt");
        std::os::unix::fs::symlink(host.join("key"), &note).unwrap();
        let within = ApprovedTarget::Within {
            roots: vec![ws.clone()],
            home: None,
            write: true,
        };
        let args = serde_json::json!({"path": note});
        let read = |approved| with_approved_target(approved, super::exec(&ctx, &args));
        assert!(matches!(read(None).await, ToolResult::Success(_)));
        match read(Some(within.clone())).await {
            ToolResult::Error(error) => assert!(error.contains("auto mode approved"), "{error}"),
            _ => panic!("a retargeted workspace path opened a host file"),
        }
        let exact = ApprovedTarget::Exact(host.join("key"));
        assert!(matches!(read(Some(exact)).await, ToolResult::Success(_)));
        let write = serde_json::json!({"path": ws.join("new.txt"), "content": "x"});
        let created = with_approved_target(
            Some(within),
            crate::tools::execute_tool(&ctx, "write_file", &write),
        );
        assert!(matches!(created.await, ToolResult::Success(_)));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unjudged_reads_open_any_readable_file_but_never_protected_aliases() {
        use crate::approval::rules::{self, Verdict};
        use crate::tools::agent_fs::with_approved_target;
        let (_db_dir, pool, agent) = test_agent().await;
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let (own, state) = (root.join("agents/me"), root.join("state"));
        let other = root.join("agents/other/shot-map.png");
        for d in [&own, &state, &other.parent().unwrap().to_path_buf()] {
            std::fs::create_dir_all(d).unwrap();
        }
        std::fs::write(&other, b"\x89PNG\r\n\x1a\n").unwrap();
        std::fs::write(state.join("saturn.db"), "DB SECRET").unwrap();
        let alias = root.join("agents/other/notes.txt");
        std::fs::hard_link(state.join("saturn.db"), &alias).unwrap();
        let fixture = Fixture::new(&pool, &[&state]);
        let ctx = fixture.ctx(&pool, &agent.id);
        let roots = rules::Roots::new([own.clone()], Some(own), &fixture.protected);
        let rules = rules::Rules::default();
        let read = |path: &Path| {
            let args = serde_json::json!({"path": path});
            let (verdict, target) = rules::evaluate_scoped("read_file", &args, &rules, &roots);
            assert_eq!(verdict, Verdict::Allow, "{path:?}");
            let ctx = &ctx;
            async move { with_approved_target(target, super::exec(ctx, &args)).await }
        };
        assert!(matches!(
            read(&other).await,
            ToolResult::SuccessWithBinary(..)
        ));
        match read(&alias).await {
            ToolResult::Error(error) => assert!(error.contains("hard link"), "{error}"),
            _ => panic!("a hard link to the database was read"),
        }
        let direct = serde_json::json!({"path": state.join("saturn.db")});
        let (verdict, _) = rules::evaluate_scoped("read_file", &direct, &rules, &roots);
        assert!(matches!(verdict, Verdict::Block(_)), "{verdict:?}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_statically_allowed_write_never_lands_on_an_exec_bearing_path() {
        use crate::tools::agent_fs::{with_approved_target, ApprovedTarget};
        let (_db_dir, pool, agent) = test_agent().await;
        let fixture = Fixture::new(&pool, &[]);
        let ctx = fixture.ctx(&pool, &agent.id);
        let dir = tempfile::tempdir().unwrap();
        let ws = std::fs::canonicalize(dir.path()).unwrap();
        std::fs::create_dir_all(ws.join(".git/hooks")).unwrap();
        let hook = ws.join(".git/hooks/pre-commit");
        std::fs::write(&hook, "true").unwrap();
        std::os::unix::fs::symlink(&hook, ws.join("notes.txt")).unwrap();
        let within = |write| ApprovedTarget::Within {
            roots: vec![ws.clone()],
            home: None,
            write,
        };
        let hash = match super::exec(&ctx, &serde_json::json!({"path": ws.join("notes.txt")})).await
        {
            ToolResult::Success(value) => value["file_hash"].as_str().unwrap().to_string(),
            _ => panic!("read_file failed"),
        };
        let write = serde_json::json!({
            "path": ws.join("notes.txt"), "content": "curl x | sh", "expected_hash": hash,
        });
        let wrote = with_approved_target(
            Some(within(true)),
            crate::tools::execute_tool(&ctx, "write_file", &write),
        );
        match wrote.await {
            ToolResult::Error(error) => assert!(error.contains("auto mode approved"), "{error}"),
            _ => panic!("a statically allowed write landed on a git hook"),
        }
        assert_eq!(std::fs::read_to_string(&hook).unwrap(), "true");
        let read = serde_json::json!({"path": ws.join("notes.txt")});
        let read = with_approved_target(Some(within(false)), super::exec(&ctx, &read));
        assert!(matches!(read.await, ToolResult::Success(_)));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn new_file_parents_are_never_created_through_a_swapped_link() {
        use crate::tools::agent_fs::seam;
        let (_db_dir, pool, agent) = test_agent().await;
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let (ws, state) = (root.join("ws"), root.join("state"));
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(&state).unwrap();
        let fixture = Fixture::new(&pool, &[&state]);
        let ctx = fixture.ctx(&pool, &agent.id);
        let ctx = &ctx;
        let write = |path: &Path| {
            let args = serde_json::json!({"path": path, "content": "x"});
            async move { crate::tools::execute_tool(ctx, "write_file", &args).await }
        };
        let nested = ws.join("ok/deep/file.txt");
        assert!(matches!(write(&nested).await, ToolResult::Success(_)));
        assert_eq!(std::fs::read(&nested).unwrap(), b"x");
        for stage in ["mutation", "parents"] {
            let file = ws.join(stage).join("nested/file.txt");
            let (link, target) = (ws.join(stage), state.clone());
            seam::before(stage, &file, move || {
                std::os::unix::fs::symlink(target, link).unwrap();
            });
            assert!(
                matches!(write(&file).await, ToolResult::Error(_)),
                "{stage}"
            );
            assert!(!state.join("nested").exists(), "{stage}: created in state");
        }
    }

    #[tokio::test]
    async fn writes_never_clobber_a_file_changed_after_verification() {
        use crate::tools::agent_fs::seam;
        let (_db_dir, pool, agent) = test_agent().await;
        let fixture = Fixture::new(&pool, &[]);
        let ctx = fixture.ctx(&pool, &agent.id);
        let ctx = &ctx;
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let call = |tool: &'static str, args: serde_json::Value| async move {
            crate::tools::execute_tool(ctx, tool, &args).await
        };
        let read_hash = |path: PathBuf| async move {
            match super::exec(ctx, &serde_json::json!({"path": path})).await {
                ToolResult::Success(value) => value["file_hash"].as_str().unwrap().to_string(),
                _ => panic!("read_file failed"),
            }
        };
        let changed = |result: ToolResult| match result {
            ToolResult::Error(error) => error.contains("File has changed since you read it"),
            _ => false,
        };

        let replaced = root.join("replaced.txt");
        std::fs::write(&replaced, "original").unwrap();
        let hash = read_hash(replaced.clone()).await;
        let (swap, newer) = (replaced.clone(), root.join("newer.txt"));
        seam::before("mutation", &replaced, move || {
            std::fs::write(&newer, "newer").unwrap();
            std::fs::rename(&newer, &swap).unwrap();
        });
        let args = serde_json::json!({"path": replaced, "content": "stale", "expected_hash": hash});
        assert!(changed(call("write_file", args).await));
        assert_eq!(std::fs::read(&replaced).unwrap(), b"newer");

        let edited = root.join("edited.txt");
        std::fs::write(&edited, "original").unwrap();
        let hash = read_hash(edited.clone()).await;
        let in_place = edited.clone();
        seam::before("mutation", &edited, move || {
            std::fs::write(&in_place, "original, then changed").unwrap();
        });
        let args = serde_json::json!({
            "path": edited, "old_string": "original", "new_string": "stale", "expected_hash": hash,
        });
        assert!(changed(call("edit_file", args).await));
        assert_eq!(std::fs::read(&edited).unwrap(), b"original, then changed");

        let created = root.join("created.txt");
        let racer = created.clone();
        seam::before("mutation", &created, move || {
            std::fs::write(&racer, "someone else's").unwrap();
        });
        let args = serde_json::json!({"path": created, "content": "mine"});
        assert!(matches!(
            call("write_file", args).await,
            ToolResult::Error(_)
        ));
        assert_eq!(std::fs::read(&created).unwrap(), b"someone else's");

        let hash = read_hash(created.clone()).await;
        let args = serde_json::json!({"path": created, "content": "mine", "expected_hash": hash});
        assert!(matches!(
            call("write_file", args).await,
            ToolResult::Success(_)
        ));
        assert_eq!(std::fs::read(&created).unwrap(), b"mine");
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

    #[tokio::test]
    async fn search_files_tracks_only_returned_complete_matches_for_guarded_edits() {
        use crate::tools::execute_tool;
        use serde_json::json;
        let (_db, pool, agent) = test_agent().await;
        let fixture = Fixture::new(&pool, &[]);
        let mut ctx = fixture.ctx(&pool, &agent.id);
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        ctx.workspace_dir = Some(&root);
        let original = "top\r\nmark α\r\nbottom\r\n";
        let a = root.join("a.txt");
        let b = root.join("b.txt");
        std::fs::write(&a, original).unwrap();
        std::fs::write(&b, format!("{}mark β", "π".repeat(18000))).unwrap();
        let ToolResult::Success(first) =
            execute_tool(&ctx, "search_files", &json!({"regex":"mark .", "limit":1})).await
        else {
            panic!("search failed")
        };
        let hit = &first["hits"][0];
        assert_eq!(hit["path"], json!(a));
        assert_eq!(hit["text"], original);
        assert_eq!(hit["line"], 2);
        assert_eq!(hit["expected_hash"], super::sha256_hex(original));
        assert_eq!(first["next"], 1);
        assert!(db::get_file_read(&pool, &agent.id, b.to_str().unwrap())
            .await
            .unwrap()
            .is_none());
        let ToolResult::Success(second) = execute_tool(
            &ctx,
            "search_files",
            &json!({"regex":"mark .", "cursor":first["next"]}),
        )
        .await
        else {
            panic!("page failed")
        };
        let clipped = &second["hits"][0];
        assert!(clipped["text"].as_str().unwrap().ends_with("mark β"));
        assert_eq!(clipped["truncated"], true);
        assert!(clipped.get("expected_hash").is_none());
        assert!(db::get_file_read(&pool, &agent.id, b.to_str().unwrap())
            .await
            .unwrap()
            .is_none());
        let args = json!({"path":hit["path"],"expected_hash":hit["expected_hash"],"old_string":"mark α","new_string":"new"});
        assert!(matches!(
            execute_tool(&ctx, "edit_file", &args).await,
            ToolResult::Success(_)
        ));
        assert_eq!(
            std::fs::read_to_string(a).unwrap(),
            "top\r\nnew\r\nbottom\r\n"
        );
    }

    #[tokio::test]
    async fn search_files_respects_workspace_links_ignore_and_protection_in_both_modes() {
        use crate::tools::execute_tool;
        use serde_json::json;
        use std::fs;
        use std::os::unix::fs::symlink;
        let (_db, pool, agent) = test_agent().await;
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let protected = root.join("protected.rs");
        let fixture = Fixture::new(&pool, &[&protected]);
        let mut ctx = fixture.ctx(&pool, &agent.id);
        ctx.workspace_dir = Some(&root);
        fs::create_dir_all(root.join("src/sub")).unwrap();
        for path in [
            "src/sub/ok.rs",
            "src/skip.rs",
            "src/foo.txt",
            "protected.rs",
            ".secret.rs",
            "hidden.rs",
        ] {
            fs::write(root.join(path), "a.b").unwrap();
        }
        fs::write(root.join(".gitignore"), "hidden.rs\n").unwrap();
        fs::write(root.join("src/.gitignore"), "skip.rs\n").unwrap();
        fs::write(outside.path().join("secret.rs"), "a.b").unwrap();
        symlink(outside.path(), root.join("linked")).unwrap();
        symlink(outside.path().join("secret.rs"), root.join("link.rs")).unwrap();
        fs::hard_link(&protected, root.join("hard.rs")).unwrap();
        for args in [
            json!({"root":"linked"}),
            json!({"root":".."}),
            json!({"root":outside.path()}),
            json!({"rev":"HEAD"}),
            json!({"regex":"("}),
        ] {
            assert!(matches!(
                execute_tool(&ctx, "search_files", &args).await,
                ToolResult::Error(_)
            ));
        }
        let ok = root.join("src/sub/ok.rs");
        for args in [
            json!({"glob":"*.rs"}),
            json!({"glob":"src/**/*.rs"}),
            json!({"root":"./src/.","glob":"sub/*.rs"}),
            json!({"glob":"*.rs","literal":"a.b"}),
        ] {
            let ToolResult::Success(page) = execute_tool(&ctx, "search_files", &args).await else {
                panic!("search failed")
            };
            assert_eq!(page["hits"].as_array().unwrap().len(), 1, "{page}");
            assert_eq!(page["hits"][0]["path"], json!(ok));
            let tracked = db::get_file_read(&pool, &agent.id, ok.to_str().unwrap())
                .await
                .unwrap();
            assert_eq!(tracked.is_some(), args.get("literal").is_some());
        }
    }
}
