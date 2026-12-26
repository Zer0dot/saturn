//! Read an uploaded file by filename.

use super::read_file::explicit_parts_from_bytes;
use super::{Args, ToolContext, ToolResult};
use crate::context::ingress::archived_text;
use genai::chat::{ContentPart, Tool};
use serde_json::{json, Value};
use std::path::PathBuf;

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
    let Some(filename) = args.opt_str("filename") else {
        return ToolResult::Error("Missing 'filename'".into());
    };
    if filename.contains('/') || filename.contains('\\') {
        return ToolResult::Error("Filename must not contain path separators".into());
    }
    let root = PathBuf::from(ctx.uploads_dir);
    let path = root.join(filename);
    let protected = ctx.protected_paths.clone();
    let upload = path.clone();
    let read = super::agent_fs::with_agent_fs(ctx.config.bash.user.as_deref(), move || {
        let bytes = super::agent_fs::read_upload_protected(&root, &upload, &protected);
        bytes.map(|bytes| explicit_parts_from_bytes(&upload, bytes))
    });
    let parts = match read.await {
        Ok(Ok(parts)) => parts,
        Ok(Err(e)) if e.kind() == std::io::ErrorKind::NotFound => {
            match archived_text(ctx.pool, ctx.agent_id, &path).await {
                Some(text) => explicit_parts_from_bytes(&path, text.into_bytes()),
                None => return ToolResult::Error(format!("Upload not found: {filename}")),
            }
        }
        Ok(Err(e)) => return ToolResult::Error(format!("Failed to read upload: {e}")),
        Err(e) => return ToolResult::Error(format!("Failed to read upload: {e}")),
    };
    match parts.as_slice() {
        [ContentPart::Text(text)] => ToolResult::Success(json!({
            "type": "text",
            "filename": filename,
            "content": text,
        })),
        _ => ToolResult::SuccessWithBinary(
            json!({
                "type": "binary",
                "filename": filename,
            }),
            parts,
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::test_rig::{err, ok, Rig};
    use base64::Engine as _;
    use genai::chat::BinarySource;
    use std::path::Path;

    async fn read(root: &Path, filename: &str) -> ToolResult {
        read_with(root, filename, &[]).await
    }

    async fn read_with(root: &Path, filename: &str, protected: &[&Path]) -> ToolResult {
        let pool = crate::test_support::pool().await;
        let rig = Rig::new(&pool).protecting(protected);
        let ctx = ToolContext {
            uploads_dir: root.to_str().unwrap(),
            ..rig.ctx("upload-reader")
        };
        exec(&ctx, &json!({"filename": filename})).await
    }

    #[tokio::test]
    async fn contained_text_and_image_keep_explicit_read_payloads() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("notes.txt"), b"ordinary text").unwrap();
        let value = ok(read(root.path(), "notes.txt").await);
        assert_eq!(value["type"], "text");
        assert_eq!(value["filename"], "notes.txt");
        assert_eq!(
            value["content"],
            "\n--- File: notes.txt ---\nordinary text\n--- End file ---"
        );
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
        assert_eq!(
            err(read(root.path(), "missing.txt").await),
            "Upload not found: missing.txt"
        );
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
        let protected: &[&Path] = &[&state];
        let error = err(read_with(&root, "peek.txt", protected).await);
        assert!(error.contains("protected"), "{error}");
        std::fs::write(root.join("plain.txt"), b"ordinary").unwrap();
        ok(read_with(&root, "plain.txt", protected).await);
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
