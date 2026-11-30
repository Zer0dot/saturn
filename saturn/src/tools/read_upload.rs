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

    let root = Path::new(ctx.uploads_dir).to_path_buf();
    let path = root.join(filename);

    let fs_user = ctx.config.bash.user.clone();
    let read_path = path.clone();
    let protected = ctx.protected_paths.clone();
    let parts_res = match super::agent_fs::with_agent_fs(fs_user.as_deref(), move || {
        super::agent_fs::read_upload_protected(&root, &read_path, &protected)
            .map(|bytes| super::read_file::explicit_parts_from_bytes(&read_path, bytes))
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
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            ToolResult::Error(format!("Upload not found: {}", filename))
        }
        Err(e) => ToolResult::Error(format!("Failed to read upload: {}", e)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine as _;
    use genai::chat::BinarySource;

    async fn read(root: &Path, filename: &str) -> ToolResult {
        read_with(root, filename, &Default::default()).await
    }

    async fn read_with(
        root: &Path,
        filename: &str,
        protected: &crate::tools::protected::ProtectedPaths,
    ) -> ToolResult {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .connect_lazy("sqlite::memory:")
            .unwrap();
        let config = crate::config::Config::default();
        let ctx = ToolContext {
            pool: &pool,
            agent_id: "upload-reader",
            config: &config.tools,
            workspace: &config.workspace,
            limits: &config.limits,
            skills: &config.skills,
            mcp_config: &config.mcp,
            api: &config.api,
            events: &tokio::sync::broadcast::channel(16).0,
            sandbox: &Default::default(),
            protected_paths: protected,
            uploads_dir: root.to_str().unwrap(),
            injected_integrations: &[],
            resolved_tiers: &config.resolve_tiers().unwrap(),
            workspace_dir: None,
            shared_dir: None,
            github: None,
            github_config: &config.github,
            credential_key: &crate::credentials::CredentialKey::from_secret(
                "synthetic upload test key",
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
        exec(&ctx, &json!({"filename": filename})).await
    }

    #[tokio::test]
    async fn contained_text_and_image_keep_explicit_read_payloads() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("notes.txt"), b"ordinary text").unwrap();
        match read(root.path(), "notes.txt").await {
            ToolResult::Success(value) => {
                assert_eq!(value["type"], "text");
                assert_eq!(value["filename"], "notes.txt");
                assert_eq!(
                    value["content"],
                    "\n--- File: notes.txt ---\nordinary text\n--- End file ---"
                );
            }
            _ => panic!("contained text upload was not returned as text"),
        }
        let image = include_bytes!("../../tests/fixtures/deepseek_image/one_pixel.png");
        std::fs::write(root.path().join("pixel.png"), image).unwrap();
        match read(root.path(), "pixel.png").await {
            ToolResult::SuccessWithBinary(value, parts) => {
                assert_eq!(value["type"], "binary");
                assert_eq!(value["filename"], "pixel.png");
                assert_eq!(parts.len(), 1);
                let binary = parts[0].as_binary().unwrap();
                assert_eq!(binary.content_type, "image/png");
                assert_eq!(binary.name.as_deref(), Some("pixel.png"));
                let BinarySource::Base64(encoded) = &binary.source else {
                    panic!("upload bytes were not captured inline");
                };
                assert_eq!(
                    base64::engine::general_purpose::STANDARD
                        .decode(encoded.as_bytes())
                        .unwrap(),
                    image
                );
            }
            _ => panic!("contained image upload was not returned as binary"),
        }
        assert!(matches!(
            read(root.path(), "missing.txt").await,
            ToolResult::Error(error) if error == "Upload not found: missing.txt"
        ));
        for filename in [
            "../notes.txt",
            "nested/notes.txt",
            "nested\\notes.txt",
            ".",
            "..",
        ] {
            assert!(matches!(
                read(root.path(), filename).await,
                ToolResult::Error(_)
            ));
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn delayed_upload_read_rejects_outside_symlink_swap() {
        let temporary = tempfile::tempdir().unwrap();
        let root = temporary.path().join("uploads");
        std::fs::create_dir(&root).unwrap();
        let path = root.join("pending.txt");
        std::fs::write(&path, b"safe upload").unwrap();
        let outside = temporary.path().join("outside.txt");
        std::fs::write(&outside, b"worker-readable outside bytes").unwrap();
        let pending = read(&root, "pending.txt");
        std::fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink(&outside, &path).unwrap();
        assert!(matches!(pending.await, ToolResult::Error(_)));
        std::os::unix::fs::symlink(temporary.path(), root.join("outside-directory")).unwrap();
        assert!(matches!(
            read(&root, "outside-directory").await,
            ToolResult::Error(_)
        ));
        assert_eq!(
            std::fs::read(outside).unwrap(),
            b"worker-readable outside bytes"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn upload_hard_links_to_protected_files_are_refused() {
        let temporary = tempfile::tempdir().unwrap();
        let root = temporary.path().join("uploads");
        let state = temporary.path().join("state");
        std::fs::create_dir(&root).unwrap();
        std::fs::create_dir(&state).unwrap();
        std::fs::write(state.join("saturn.db"), b"PROTECTED STATE").unwrap();
        std::fs::hard_link(state.join("saturn.db"), root.join("peek.txt")).unwrap();
        let protected =
            crate::tools::protected::ProtectedPaths::from_config(&[state.display().to_string()]);
        match read_with(&root, "peek.txt", &protected).await {
            ToolResult::Error(error) => assert!(error.contains("protected"), "{error}"),
            _ => panic!("a hard link in uploads exposed a protected inode"),
        }
        std::fs::write(root.join("plain.txt"), b"ordinary").unwrap();
        assert!(matches!(
            read_with(&root, "plain.txt", &protected).await,
            ToolResult::Success(_)
        ));
    }

    #[cfg(unix)]
    #[test]
    fn explicit_upload_conversion_never_reopens_replaced_name() {
        let temporary = tempfile::tempdir().unwrap();
        let root = temporary.path().join("uploads");
        std::fs::create_dir(&root).unwrap();
        let path = root.join("pinned.txt");
        std::fs::write(&path, b"captured upload").unwrap();
        let bytes = super::super::agent_fs::read_upload(&root, &path).unwrap();
        let outside = temporary.path().join("outside.txt");
        std::fs::write(&outside, b"must not reopen").unwrap();
        std::fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink(&outside, &path).unwrap();
        let parts = super::super::read_file::explicit_parts_from_bytes(&path, bytes);
        assert_eq!(parts.len(), 1);
        assert_eq!(
            parts[0].as_text().unwrap(),
            "\n--- File: pinned.txt ---\ncaptured upload\n--- End file ---"
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn racing_upload_names_never_return_an_outside_inode() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;

        let temporary = tempfile::tempdir().unwrap();
        let root = temporary.path().join("uploads");
        std::fs::create_dir(&root).unwrap();
        let path = root.join("racing.txt");
        std::fs::write(&path, b"safe upload").unwrap();
        let outside = temporary.path().join("outside.txt");
        std::fs::write(&outside, b"worker-readable outside bytes").unwrap();
        let running = Arc::new(AtomicBool::new(true));
        let worker_running = running.clone();
        let worker_root = root.clone();
        let swapping = std::thread::spawn(move || {
            let next = worker_root.join("next");
            while worker_running.load(Ordering::Relaxed) {
                std::os::unix::fs::symlink(&outside, &next).unwrap();
                std::fs::rename(&next, &path).unwrap();
                std::fs::write(&next, b"safe upload").unwrap();
                std::fs::rename(&next, &path).unwrap();
            }
        });
        let mut observed = Vec::new();
        for _ in 0..100 {
            observed.push(read(&root, "racing.txt").await);
        }
        running.store(false, Ordering::Relaxed);
        swapping.join().unwrap();
        for result in observed {
            match result {
                ToolResult::Success(value) => assert_eq!(
                    value["content"],
                    "\n--- File: racing.txt ---\nsafe upload\n--- End file ---"
                ),
                ToolResult::Error(_) => {}
                ToolResult::SuccessWithBinary(..) => panic!("text upload returned binary"),
            }
        }
    }
}
