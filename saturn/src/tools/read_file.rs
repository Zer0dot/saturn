//! read_file tool: reads contents with hash tracking for optimistic
//! concurrency. Supports text and binary files (images, PDFs).

use super::agent_fs::{with_agent_fs, OpenPolicy, Verified};
use super::protected::validate_agent_tool_path;
use super::{Args, ToolContext, ToolResult};
use crate::context::ingress::archived_text;
use crate::db;
use genai::chat::{ContentPart, Tool};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use tokio::sync::OwnedMutexGuard;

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

/// Runs `op` under the agent's filesystem user and open policy.
async fn in_agent_fs<T: Send + 'static>(
    ctx: &ToolContext<'_>,
    op: impl FnOnce(&OpenPolicy) -> std::io::Result<T> + Send + 'static,
) -> Result<std::io::Result<T>, String> {
    let policy = OpenPolicy::of(ctx);
    with_agent_fs(ctx.config.bash.user.as_deref(), move || op(&policy)).await
}

fn flat<T>(result: Result<std::io::Result<T>, String>) -> Result<T, String> {
    result.and_then(|inner| inner.map_err(|e| e.to_string()))
}

pub async fn exec(ctx: &ToolContext<'_>, args: &Value) -> ToolResult {
    let Some(path_str) = args.opt_str("path") else {
        return ToolResult::Error("Missing 'path'".into());
    };
    let offset = args.opt_u64("offset").map_or(1, |v| v.max(1) as usize);
    let limit = args.opt_u64("limit").map(|v| v as usize);
    let path = resolve_path(ctx, path_str);
    if let Err(e) = validate_agent_tool_path(ctx, &path, "accessed").await {
        return ToolResult::Error(e);
    }
    if is_binary_extension(&path) {
        return read_binary(ctx, &path, path_str).await;
    }

    let read_path = path.clone();
    let contents = match in_agent_fs(ctx, move |policy| {
        super::agent_fs::read_bound_text(&read_path, policy)
    })
    .await
    {
        Ok(Ok(contents)) => contents,
        Ok(Err(e)) if e.kind() == std::io::ErrorKind::InvalidData => {
            return read_binary(ctx, &path, path_str).await
        }
        failed => {
            let archived = archived_text(ctx.pool, ctx.agent_id, &path).await;
            match archived.map_or_else(|| flat(failed), Ok) {
                Ok(text) => text,
                Err(e) => return ToolResult::Error(format!("Failed to read '{path_str}': {e}")),
            }
        }
    };
    let file_hash = sha256_hex(&contents);
    let abs_path = path.to_string_lossy();
    if let Err(e) = db::upsert_file_read(ctx.pool, ctx.agent_id, &abs_path, &file_hash).await {
        tracing::warn!(
            agent_id = %ctx.agent_id,
            path = %abs_path,
            error = %e,
            "read_file: failed to track read in DB"
        );
    }
    let max_lines = ctx.config.read_file.max_lines;
    ToolResult::Success(text_window(&contents, &file_hash, offset, limit, max_lines))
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

/// Reads `path` straight into content parts.
#[cfg(test)]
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

/// The numbered `offset`/`limit` window of `contents`, capped at `max_lines`.
fn text_window(
    contents: &str,
    file_hash: &str,
    offset: usize,
    limit: Option<usize>,
    max_lines: usize,
) -> Value {
    let total_lines = contents.lines().count();
    let start_idx = (offset - 1).min(total_lines);
    let end_idx = (start_idx + limit.unwrap_or(max_lines).min(max_lines)).min(total_lines);
    let content = contents
        .lines()
        .zip(1..)
        .skip(start_idx)
        .take(end_idx - start_idx)
        .map(|(line, number)| format!("{number:>6}\t{line}"))
        .collect::<Vec<_>>()
        .join("\n");
    json!({
        "content": content,
        "file_hash": file_hash,
        "total_lines": total_lines,
        "start_line": start_idx + 1,
        "end_line": end_idx,
        "truncated": end_idx < total_lines && limit.is_none()
    })
}

async fn read_binary(ctx: &ToolContext<'_>, path: &Path, path_str: &str) -> ToolResult {
    let max_bytes = ctx.config.read_file.max_binary_read_bytes as u64;
    let read_path = path.to_path_buf();
    let read = in_agent_fs(ctx, move |policy| {
        super::agent_fs::read_bound_limited(&read_path, policy, max_bytes)
    });
    let bytes = match flat(read.await) {
        Ok(bytes) => bytes,
        Err(e) => return ToolResult::Error(format!("Failed to read binary '{path_str}': {e}")),
    };
    let size_bytes = bytes.len() as u64;
    let binary_part = content_parts_from_bytes(path, bytes, false).remove(0);
    ToolResult::SuccessWithBinary(
        json!({
            "type": "binary",
            "path": path.to_string_lossy(),
            "mime_type": mime_guess::from_path(path).first_or_octet_stream().to_string(),
            "size_bytes": size_bytes,
        }),
        vec![binary_part],
    )
}

/// Resolve a tool `path` arg; relative paths land in the agent's workspace,
/// mirroring bash's working-dir order (workspace > config working_dir > cwd).
pub(super) fn resolve_path(ctx: &ToolContext<'_>, path_str: &str) -> PathBuf {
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
) -> PathBuf {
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
    hex::encode(Sha256::digest(data.as_bytes()))
}

/// Read gate for write_file/edit_file: a prior read record and the current
/// bytes must both match `expected`. Runs under the caller's `file_lock`.
pub(super) async fn read_verified(
    ctx: &ToolContext<'_>,
    path: &Path,
    path_str: &str,
    abs_path: &str,
    expected: &str,
    action: &str,
) -> Result<Verified, ToolResult> {
    let fail = |message: String| Err(ToolResult::Error(message));
    match db::get_file_read(ctx.pool, ctx.agent_id, abs_path).await {
        Ok(Some(record)) if record.file_hash != expected => {
            return fail(
                "expected_hash does not match your recorded read. Re-read the file.".into(),
            );
        }
        Ok(Some(_)) => {}
        Ok(None) => {
            return fail(format!(
                "You must read_file before {action}. No read recorded for '{path_str}'"
            ));
        }
        Err(e) => return fail(format!("Failed to check file read record: {e}")),
    };
    let read_path = path.to_path_buf();
    let read = in_agent_fs(ctx, move |policy| {
        super::agent_fs::read_bound_verified(&read_path, policy)
    });
    let verified = match flat(read.await) {
        Ok(verified) => verified,
        Err(e) => return fail(format!("Failed to read '{path_str}': {e}")),
    };
    let current_hash = sha256_hex(&verified.contents);
    if current_hash != expected {
        return fail(format!(
            "File has changed since you read it. Expected {expected}, got {current_hash}. Re-read the file."
        ));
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

/// Write `contents` and refresh the read hash so the agent can edit again
/// without a re-read; a new file gets its parents. Returns the new hash.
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
    let policy = OpenPolicy::of(ctx);
    let write_contents = contents.to_string();
    let written = guarded_file_mutation(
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
    );
    if let Err(e) = flat(written.await) {
        return Err(ToolResult::Error(format!(
            "Failed to write '{path_str}': {e}"
        )));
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
    use super::{guarded_file_mutation, resolve_path_from, sha256_hex, text_window};
    use crate::db;
    use crate::tools::agent_fs::{
        with_approved_target, with_retry_window, ApprovedTarget, WritePin,
    };
    use crate::tools::test_rig::{err, ok, Rig};
    use crate::tools::{execute_tool, file_lock, ToolContext, ToolResult};
    use serde_json::json;
    use std::future::Future;
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    #[test]
    fn text_window_numbers_and_caps_the_requested_lines() {
        let numbered = "     1\ta\n     2\tb";
        for (contents, offset, limit, max_lines, content, total, start, end, truncated) in [
            ("a\nb\nc\n", 1, None, 2, numbered, 3, 1, 2, true),
            ("a\nb\nc", 2, Some(5), 1, "     2\tb", 3, 2, 2, false),
            ("a\nb\nc", 2, Some(1), 10, "     2\tb", 3, 2, 2, false),
            ("a\nb", 9, None, 10, "", 2, 3, 2, false),
            ("a\nb", 1, Some(0), 10, "", 2, 1, 0, false),
            ("a\r\nb\r\n", 1, None, 10, numbered, 2, 1, 2, false),
        ] {
            assert_eq!(
                text_window(contents, "h", offset, limit, max_lines),
                json!({
                    "content": content,
                    "file_hash": "h",
                    "total_lines": total,
                    "start_line": start,
                    "end_line": end,
                    "truncated": truncated
                }),
                "{contents:?} offset={offset} limit={limit:?} max={max_lines}"
            );
        }
    }

    #[tokio::test]
    async fn invalid_utf8_without_a_binary_extension_is_read_as_binary() {
        let (rig, agent) = setup().await;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("blob.dat");
        std::fs::write(&path, [0xff, 0x00]).unwrap();
        let result = super::exec(&rig.ctx(&agent.id), &json!({"path": path})).await;
        let ToolResult::SuccessWithBinary(value, parts) = result else {
            panic!("invalid UTF-8 must fall back to a binary read");
        };
        assert_eq!(
            value,
            json!({
                "type": "binary",
                "path": path,
                "mime_type": "application/octet-stream",
                "size_bytes": 2
            })
        );
        assert_eq!(parts.len(), 1);
    }

    async fn setup() -> (Rig, db::Agent) {
        let pool = crate::test_support::pool().await;
        let agent = crate::test_support::agent(&pool, "file-writer").await;
        (Rig::new(&pool), agent)
    }

    /// File-backed, because an aborted query can drop the connection and a
    /// fresh `:memory:` connection is an empty database.
    async fn file_setup(dir: &Path) -> (Rig, db::Agent) {
        let path = dir.join("test.db");
        let options = db::connect_options(path.to_str().unwrap(), Duration::from_secs(5));
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await
            .unwrap();
        db::run_migrations(&pool).await.unwrap();
        let agent = crate::test_support::agent(&pool, "file-writer").await;
        (Rig::new(&pool), agent)
    }

    #[tokio::test]
    async fn terminated_agent_write_does_not_recreate_private_directory() {
        let (rig, agent) = setup().await;
        let tmp = tempfile::TempDir::new().unwrap();
        let file = tmp.path().join("agents").join(&agent.id).join("new.txt");
        db::force_terminate_agent(&rig.pool, &agent.id)
            .await
            .unwrap();
        let path_guard = file_lock(file.to_str().unwrap()).lock_owned().await;
        let write_path = file.clone();
        let result =
            guarded_file_mutation(&rig.pool, &agent.id, true, None, path_guard, move || {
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
        let tmp = tempfile::TempDir::new().unwrap();
        let (rig, agent) = file_setup(tmp.path()).await;
        let pool = rig.pool.clone();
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
        tokio::time::timeout(Duration::from_secs(2), ready_rx)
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
        let (events, _) = crate::events::EventBus::channel(16);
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
        let premature = tokio::time::timeout(Duration::from_millis(150), async {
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
                let tmp = tempfile::tempdir().unwrap();
                let (mut rig, agent) = file_setup(tmp.path()).await;
                rig.config.workspace.enabled = workspace_enabled;
                let ctx = rig.ctx(&agent.id);
                let file = tmp.path().join("shared.txt");
                std::fs::write(&file, "original").unwrap();
                let hash = ok(super::exec(&ctx, &json!({"path": file})).await)["file_hash"]
                    .as_str()
                    .unwrap()
                    .to_owned();
                let args = json!({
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
                let writer_pool = rig.pool.clone();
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
                tokio::time::timeout(Duration::from_secs(2), ready_rx)
                    .await
                    .unwrap()
                    .unwrap();
                writer.abort();
                assert!(writer.await.unwrap_err().is_cancelled());
                assert!(
                    path_lock.try_lock().is_err(),
                    "cancelled caller released path gate"
                );

                let competitor = execute_tool(&ctx, tool, &args);
                tokio::pin!(competitor);
                std::future::poll_fn(|cx| {
                    assert!(competitor.as_mut().poll(cx).is_pending());
                    std::task::Poll::Ready(())
                })
                .await;
                release_tx.send(()).unwrap();
                let result = tokio::time::timeout(Duration::from_secs(2), competitor)
                    .await
                    .unwrap();
                let error = err(result);
                assert!(
                    error.contains("File has changed since you read it"),
                    "{tool}: {error}"
                );
                assert_eq!(std::fs::read(&file).unwrap(), b"winner");
            }
        }
    }

    #[tokio::test]
    async fn batch_edits_validate_one_snapshot_and_refresh_the_guard() {
        let (rig, agent) = setup().await;
        let ctx = rig.ctx(&agent.id);
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("batch.txt");
        let original = "左right\r\naaa";
        let hash = sha256_hex(original);
        std::fs::write(&file, original).unwrap();
        let edits = json!([
            {"old_string":"right", "new_string":"左"},
            {"old_string":"左", "new_string":"right"}
        ]);
        let valid = json!({"path":file, "expected_hash":hash, "edits":edits});
        err(execute_tool(&ctx, "edit_file", &valid).await);
        ok(super::exec(&ctx, &json!({"path":file})).await);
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
        let updated = ok(execute_tool(&ctx, "edit_file", &valid).await);
        let result = "right左\r\naaa";
        assert_eq!(updated["new_hash"], sha256_hex(result));
        assert_eq!(updated["replacements"], 2);
        err(execute_tool(&ctx, "edit_file", &valid).await);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), result);
        let follow = json!({"path":file,"expected_hash":updated["new_hash"],"old_string":"a","new_string":"","replace_all":true});
        ok(execute_tool(&ctx, "edit_file", &follow).await);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "right左\r\n");
    }

    #[tokio::test]
    async fn guarded_overwrite_never_creates_or_accepts_an_unread_revision() {
        use crate::tools::write_file::exec as write;
        let (rig, agent) = setup().await;
        let ctx = rig.ctx(&agent.id);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("guarded.txt");
        let create = json!({"path":path,"content":"old"});
        ok(write(&ctx, &create).await);
        std::fs::write(&path, "external").unwrap();
        let mut args = json!({"path":path,"content":"new","expected_hash":sha256_hex("external")});
        err(write(&ctx, &args).await);
        assert_eq!(std::fs::read(&path).unwrap(), b"external");
        std::fs::remove_file(&path).unwrap();
        args["expected_hash"] = json!(sha256_hex("old"));
        assert!(err(write(&ctx, &args).await).contains("target_missing"));
        args["expected_hash"] = json!(null);
        err(write(&ctx, &args).await);
        assert!(!path.exists());
    }

    type Interrupts = tokio::sync::watch::Receiver<Option<crate::interrupt::InterruptCause>>;

    /// Runs `tool` as an approved Auto Mode retry pinned by `pin`.
    async fn retried(
        ctx: &ToolContext<'_>,
        pin: WritePin,
        interrupts: &Interrupts,
        tool: &str,
        args: &serde_json::Value,
    ) -> ToolResult {
        let expires = tokio::time::Instant::now() + Duration::from_secs(60);
        let approved = Some(ApprovedTarget::RetryWrite(pin));
        let call = with_approved_target(approved, execute_tool(ctx, tool, args));
        with_retry_window(expires, interrupts.clone(), call).await
    }

    async fn pin(ctx: &ToolContext<'_>, path: &Path) -> WritePin {
        WritePin::capture(ctx, path.to_str().unwrap())
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn approved_write_uses_the_pinned_parent_and_normal_tool_result() {
        let (rig, agent) = setup().await;
        let ctx = rig.ctx(&agent.id);
        let temp = tempfile::tempdir().unwrap();
        let parent = temp.path().join("original");
        std::fs::create_dir(&parent).unwrap();
        let path = parent.join("fictional.txt");
        let args = json!({ "path": path, "content": "fictional original" });
        let (_tx, rx) = tokio::sync::watch::channel(None);
        let outcome = ok(retried(&ctx, pin(&ctx, &path).await, &rx, "write_file", &args).await);
        assert_eq!(outcome["created"], true);
        assert_eq!(outcome["new_hash"], sha256_hex("fictional original"));
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "fictional original"
        );

        let second = parent.join("never-created.txt");
        let second_args = json!({ "path": second, "content": "must not write" });
        let pinned = pin(&ctx, &second).await;
        std::fs::rename(&parent, temp.path().join("moved")).unwrap();
        std::fs::create_dir(&parent).unwrap();
        err(retried(&ctx, pinned, &rx, "write_file", &second_args).await);
        assert!(!second.exists());
        assert!(!temp.path().join("moved/never-created.txt").exists());
    }

    #[tokio::test]
    async fn approved_edit_still_checks_the_opened_inode_and_cancellation() {
        let (rig, agent) = setup().await;
        let ctx = rig.ctx(&agent.id);
        let temp = tempfile::tempdir().unwrap();
        let path = std::fs::canonicalize(temp.path())
            .unwrap()
            .join("fictional.txt");
        std::fs::write(&path, "before").unwrap();
        ok(execute_tool(&ctx, "read_file", &json!({ "path": path })).await);
        let args = json!({ "path": path, "old_string": "before", "new_string": "after", "expected_hash": sha256_hex("before") });
        let pinned = pin(&ctx, &path).await;
        let original = temp.path().join("moved.txt");
        std::fs::rename(&path, &original).unwrap();
        std::fs::write(&path, "before").unwrap();
        let (tx, rx) = tokio::sync::watch::channel(None);
        err(retried(&ctx, pinned, &rx, "edit_file", &args).await);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "before");
        assert_eq!(std::fs::read_to_string(original).unwrap(), "before");

        let pinned = pin(&ctx, &path).await;
        crate::tools::agent_fs::seam::before("mutation", &path, move || {
            tx.send(Some(crate::interrupt::InterruptCause::OperatorStop))
                .unwrap();
        });
        let stopped = retried(&ctx, pinned, &rx, "edit_file", &args).await;
        assert!(err(stopped).contains("expired or was cancelled"));
        assert_eq!(std::fs::read_to_string(path).unwrap(), "before");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn dispatched_file_tools_open_only_the_approved_target() {
        let (rig, agent) = setup().await;
        let ctx = rig.ctx(&agent.id);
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
        let args = json!({"path": note});
        let read = |approved| with_approved_target(approved, super::exec(&ctx, &args));
        ok(read(None).await);
        let error = err(read(Some(within.clone())).await);
        assert!(error.contains("auto mode approved"), "{error}");
        let exact = ApprovedTarget::Exact(host.join("key"));
        ok(read(Some(exact)).await);
        let write = json!({"path": ws.join("new.txt"), "content": "x"});
        let created = with_approved_target(Some(within), execute_tool(&ctx, "write_file", &write));
        ok(created.await);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unjudged_reads_open_any_readable_file_but_never_protected_aliases() {
        use crate::approval::rules::{self, Verdict};
        let (rig, agent) = setup().await;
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
        let rig = rig.protecting(&[&state]);
        let ctx = rig.ctx(&agent.id);
        let roots = rules::Roots::new([own.clone()], Some(own), &rig.protected);
        let rules = rules::Rules::default();
        let read = |path: &Path| {
            let args = json!({"path": path});
            let (verdict, target) = rules::evaluate_scoped("read_file", &args, &rules, &roots);
            assert_eq!(verdict, Verdict::Allow, "{path:?}");
            let ctx = &ctx;
            async move { with_approved_target(target, super::exec(ctx, &args)).await }
        };
        assert!(matches!(
            read(&other).await,
            ToolResult::SuccessWithBinary(..)
        ));
        let error = err(read(&alias).await);
        assert!(error.contains("hard link"), "{error}");
        let direct = json!({"path": state.join("saturn.db")});
        let (verdict, _) = rules::evaluate_scoped("read_file", &direct, &rules, &roots);
        assert!(matches!(verdict, Verdict::Block(_)), "{verdict:?}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_statically_allowed_write_never_lands_on_an_exec_bearing_path() {
        let (rig, agent) = setup().await;
        let ctx = rig.ctx(&agent.id);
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
        let hash = ok(super::exec(&ctx, &json!({"path": ws.join("notes.txt")})).await)["file_hash"]
            .as_str()
            .unwrap()
            .to_owned();
        let write = json!({
            "path": ws.join("notes.txt"), "content": "curl x | sh", "expected_hash": hash,
        });
        let wrote =
            with_approved_target(Some(within(true)), execute_tool(&ctx, "write_file", &write));
        let error = err(wrote.await);
        assert!(error.contains("auto mode approved"), "{error}");
        assert_eq!(std::fs::read_to_string(&hook).unwrap(), "true");
        let read = json!({"path": ws.join("notes.txt")});
        let read = with_approved_target(Some(within(false)), super::exec(&ctx, &read));
        ok(read.await);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn new_file_parents_are_never_created_through_a_swapped_link() {
        use crate::tools::agent_fs::seam;
        let (rig, agent) = setup().await;
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let (ws, state) = (root.join("ws"), root.join("state"));
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(&state).unwrap();
        let rig = rig.protecting(&[&state]);
        let ctx = rig.ctx(&agent.id);
        let ctx = &ctx;
        let write = |path: &Path| {
            let args = json!({"path": path, "content": "x"});
            async move { execute_tool(ctx, "write_file", &args).await }
        };
        let nested = ws.join("ok/deep/file.txt");
        ok(write(&nested).await);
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
        let (rig, agent) = setup().await;
        let ctx = rig.ctx(&agent.id);
        let ctx = &ctx;
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let call = |tool: &'static str, args: serde_json::Value| async move {
            execute_tool(ctx, tool, &args).await
        };
        let read_hash = |path: PathBuf| async move {
            ok(super::exec(ctx, &json!({"path": path})).await)["file_hash"]
                .as_str()
                .unwrap()
                .to_owned()
        };
        let changed = |result| err(result).contains("File has changed since you read it");

        let replaced = root.join("replaced.txt");
        std::fs::write(&replaced, "original").unwrap();
        let hash = read_hash(replaced.clone()).await;
        let (swap, newer) = (replaced.clone(), root.join("newer.txt"));
        seam::before("mutation", &replaced, move || {
            std::fs::write(&newer, "newer").unwrap();
            std::fs::rename(&newer, &swap).unwrap();
        });
        let args = json!({"path": replaced, "content": "stale", "expected_hash": hash});
        assert!(changed(call("write_file", args).await));
        assert_eq!(std::fs::read(&replaced).unwrap(), b"newer");

        let edited = root.join("edited.txt");
        std::fs::write(&edited, "original").unwrap();
        let hash = read_hash(edited.clone()).await;
        let in_place = edited.clone();
        seam::before("mutation", &edited, move || {
            std::fs::write(&in_place, "original, then changed").unwrap();
        });
        let args = json!({
            "path": edited, "old_string": "original", "new_string": "stale", "expected_hash": hash,
        });
        assert!(changed(call("edit_file", args).await));
        assert_eq!(std::fs::read(&edited).unwrap(), b"original, then changed");

        let created = root.join("created.txt");
        let racer = created.clone();
        seam::before("mutation", &created, move || {
            std::fs::write(&racer, "someone else's").unwrap();
        });
        let args = json!({"path": created, "content": "mine"});
        err(call("write_file", args).await);
        assert_eq!(std::fs::read(&created).unwrap(), b"someone else's");

        let hash = read_hash(created.clone()).await;
        let args = json!({"path": created, "content": "mine", "expected_hash": hash});
        ok(call("write_file", args).await);
        assert_eq!(std::fs::read(&created).unwrap(), b"mine");
    }

    #[test]
    fn relative_paths_resolve_workspace_then_working_dir_then_cwd() {
        let ws = Some(Path::new("/data/workspace/agents/a1"));
        let cwd = std::env::current_dir().unwrap();
        for (raw, ws, wd, expected) in [
            (
                "/etc/hosts",
                ws,
                Some("/workspace"),
                PathBuf::from("/etc/hosts"),
            ),
            (
                "windtunnel/index.html",
                ws,
                Some("/workspace"),
                PathBuf::from("/data/workspace/agents/a1/windtunnel/index.html"),
            ),
            (
                "notes.md",
                None,
                Some("/workspace"),
                PathBuf::from("/workspace/notes.md"),
            ),
            ("notes.md", None, None, cwd.join("notes.md")),
        ] {
            assert_eq!(resolve_path_from(raw, ws, wd), expected, "{raw}");
        }
    }

    #[tokio::test]
    async fn search_files_tracks_only_returned_complete_matches_for_guarded_edits() {
        let (rig, agent) = setup().await;
        let mut ctx = rig.ctx(&agent.id);
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        ctx.workspace_dir = Some(&root);
        let original = "top\r\nmark α\r\nbottom\r\n";
        let a = root.join("a.txt");
        let b = root.join("b.txt");
        std::fs::write(&a, original).unwrap();
        std::fs::write(&b, format!("{}mark β", "π".repeat(18000))).unwrap();
        let first =
            ok(execute_tool(&ctx, "search_files", &json!({"regex":"mark .", "limit":1})).await);
        let hit = &first["hits"][0];
        assert_eq!(hit["path"], json!(a));
        assert_eq!(hit["text"], original);
        assert_eq!(hit["line"], 2);
        assert_eq!(hit["expected_hash"], sha256_hex(original));
        assert_eq!(first["next"], 1);
        assert!(db::get_file_read(&rig.pool, &agent.id, b.to_str().unwrap())
            .await
            .unwrap()
            .is_none());
        let next = json!({"regex":"mark .", "cursor":first["next"]});
        let second = ok(execute_tool(&ctx, "search_files", &next).await);
        let clipped = &second["hits"][0];
        assert!(clipped["text"].as_str().unwrap().ends_with("mark β"));
        assert_eq!(clipped["truncated"], true);
        assert!(clipped.get("expected_hash").is_none());
        assert!(db::get_file_read(&rig.pool, &agent.id, b.to_str().unwrap())
            .await
            .unwrap()
            .is_none());
        let args = json!({"path":hit["path"],"expected_hash":hit["expected_hash"],"old_string":"mark α","new_string":"new"});
        ok(execute_tool(&ctx, "edit_file", &args).await);
        assert_eq!(
            std::fs::read_to_string(a).unwrap(),
            "top\r\nnew\r\nbottom\r\n"
        );
    }

    #[tokio::test]
    async fn search_files_respects_workspace_links_ignore_and_protection_in_both_modes() {
        use std::fs;
        use std::os::unix::fs::symlink;
        let (rig, agent) = setup().await;
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let protected = root.join("protected.rs");
        let rig = rig.protecting(&[&protected]);
        let mut ctx = rig.ctx(&agent.id);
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
            err(execute_tool(&ctx, "search_files", &args).await);
        }
        let hit = root.join("src/sub/ok.rs");
        for args in [
            json!({"glob":"*.rs"}),
            json!({"glob":"src/**/*.rs"}),
            json!({"root":"./src/.","glob":"sub/*.rs"}),
            json!({"glob":"*.rs","literal":"a.b"}),
        ] {
            let page = ok(execute_tool(&ctx, "search_files", &args).await);
            assert_eq!(page["hits"].as_array().unwrap().len(), 1, "{page}");
            assert_eq!(page["hits"][0]["path"], json!(hit));
            let tracked = db::get_file_read(&rig.pool, &agent.id, hit.to_str().unwrap())
                .await
                .unwrap();
            assert_eq!(tracked.is_some(), args.get("literal").is_some());
        }
    }
}
