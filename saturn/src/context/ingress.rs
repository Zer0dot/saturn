use genai::chat::{ChatMessage, ContentPart, Tool};
use sha2::{Digest, Sha256};
use std::path::Path;

#[derive(Clone, Copy)]
pub(crate) enum Archive<'a> {
    Uploads(&'a str),
    Workspace(&'a Path),
}

impl<'a> Archive<'a> {
    fn root(self) -> &'a Path {
        match self {
            Self::Uploads(root) => Path::new(root),
            Self::Workspace(root) => root,
        }
    }

    fn reference(self, filename: &str) -> String {
        match self {
            Self::Uploads(_) => format!("[File: {filename} (text/plain)]. Use read_upload or read_file"),
            Self::Workspace(root) => format!("{}. Use read_file with current file authorization; if inaccessible, ask the owner to share", root.join(filename).display()),
        }
    }
}

const MAX_INSERT_BYTES: usize = 64 * 1024;
const MAX_REQUEST_TEXT_BYTES: usize = 1024 * 1024;

pub(crate) fn bound_text(
    text: &str,
    input_budget: usize,
    archive: Option<Archive<'_>>,
) -> std::io::Result<String> {
    let limit = MAX_INSERT_BYTES.min(input_budget / 4);
    if serde_json::to_string(text)?.len() <= limit {
        return Ok(text.to_owned());
    }
    let digest = hex::encode(Sha256::digest(text.as_bytes()));
    let filename = archive_text(text, archive)?;
    (|| {
        let reference = archive.unwrap().reference(&filename);
        let header = format!("[Bounded context excerpt; original {} bytes, sha256={digest}. Full original: {reference} for a bounded read.]\n", text.len());
        let overhead = serde_json::to_string(&header)?.len();
        if overhead >= limit {
            return Err(std::io::Error::other(
                "context budget cannot fit an artifact reference",
            ));
        }
        let mut end = ((limit - overhead) / 6).min(text.len());
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        Ok(format!("{header}{}", &text[..end]))
    })()
}

fn archive_text(text: &str, archive: Option<Archive<'_>>) -> std::io::Result<String> {
    static ARCHIVES: std::sync::LazyLock<
        std::sync::Mutex<std::collections::HashMap<(String, String), String>>,
    > = std::sync::LazyLock::new(Default::default);
    let digest = hex::encode(Sha256::digest(text.as_bytes()));
    let archive = archive
        .ok_or_else(|| std::io::Error::other("oversized context requires an authorized archive"))?;
    let root = archive.root();
    crate::tools::agent_fs::with_agent_fs_blocking(None, || {
        let key = (root.to_string_lossy().into_owned(), digest.clone());
        let mut cache = ARCHIVES.lock().unwrap_or_else(|error| error.into_inner());
        if let Some(filename) = cache.get(&key) {
            let path = root.join(filename);
            let original = match archive {
                Archive::Uploads(_) => crate::tools::agent_fs::read_upload(root, &path),
                Archive::Workspace(_) => crate::tools::agent_fs::read_regular(&path),
            };
            if original.ok().as_deref() == Some(text.as_bytes()) {
                return Ok(filename.clone());
            }
        }
        let filename = format!("context-{}-{digest}.txt", uuid::Uuid::new_v4());
        match archive {
            Archive::Uploads(_) => {
                crate::tools::agent_fs::write_upload(root, Path::new(&filename), text.as_bytes())?
            }
            Archive::Workspace(_) => {
                use std::io::Write;
                let mut options = std::fs::OpenOptions::new();
                options.write(true).create_new(true);
                #[cfg(unix)]
                {
                    use std::os::unix::fs::OpenOptionsExt;
                    options.mode(0o600);
                }
                options
                    .open(root.join(&filename))?
                    .write_all(text.as_bytes())?;
            }
        }
        if cache.len() >= 1024 {
            cache.clear();
        }
        cache.insert(key, filename.clone());
        Ok(filename)
    })
    .map_err(std::io::Error::other)?
}

pub(crate) fn archive_receipt(
    text: &str,
    archive: Archive<'_>,
    label: &str,
) -> std::io::Result<String> {
    let filename = archive_text(text, Some(archive))?;
    Ok(format!(
        "[{label}; {} bytes; sha256={}; full source: {} explicitly.]",
        text.len(),
        hex::encode(Sha256::digest(text.as_bytes())),
        archive.reference(&filename)
    ))
}

pub(crate) fn compaction_source(messages: &[ChatMessage]) -> std::io::Result<String> {
    let mut source = messages.to_vec();
    for message in &mut source {
        let parts = std::mem::take(&mut message.content)
            .into_parts()
            .into_iter()
            .map(|part| match part {
                ContentPart::Binary(binary) => ContentPart::Text(format!(
                    "[Media body omitted from text archive: {} ({})]",
                    binary.name.as_deref().unwrap_or("unnamed"),
                    binary.content_type
                )),
                other => other,
            })
            .collect::<Vec<_>>();
        message.content = genai::chat::MessageContent::from_parts(parts);
    }
    serde_json::to_string(&source).map_err(std::io::Error::other)
}

fn reference_legacy_attachment(
    text: &str,
    paths: &[String],
    payload: &str,
    archive: Option<Archive<'_>>,
) -> std::io::Result<Option<String>> {
    let Some(attachment) = text.strip_prefix("\n--- File: ") else {
        return Ok(None);
    };
    let Some((name, body)) = attachment.split_once(" ---\n") else {
        return Ok(None);
    };
    let Some(body) = body.strip_suffix("\n--- End file ---") else {
        return Ok(None);
    };
    if payload.contains(text)
        || !paths
            .iter()
            .any(|path| Path::new(path).file_name().and_then(|name| name.to_str()) == Some(name))
    {
        return Ok(None);
    }
    let filename = archive_text(body, archive)?;
    let digest = hex::encode(Sha256::digest(body.as_bytes()));
    let reference = archive.unwrap().reference(&filename);
    Ok(Some(format!(
        "[Historical text attachment: {name}; {} bytes; sha256={digest}; {reference} explicitly.]",
        body.len()
    )))
}

pub(crate) async fn reference_automatic_history(
    pool: &sqlx::SqlitePool,
    agent_id: &str,
    messages: &mut [ChatMessage],
    archive: Option<Archive<'_>>,
) -> Result<(), super::CompactionError> {
    let rows: Vec<(String, String, String)> = sqlx::query_as(
        "WITH RECURSIVE lineage(id) AS (SELECT ? UNION SELECT COALESCE(a.ephemeral_parent_id, a.parent_id) FROM agents a JOIN lineage l ON a.id = l.id WHERE COALESCE(a.ephemeral_parent_id, a.parent_id) IS NOT NULL) SELECT h.message_json, m.attachments, m.payload FROM agent_history h JOIN messages m ON m.id = h.message_id JOIN lineage l ON l.id = h.agent_id WHERE m.attachments IS NOT NULL"
    ).bind(agent_id).fetch_all(pool).await?;
    // Canonical typed serialization tolerates JSON key order/omitted None
    // fields while requiring the complete authoritative message shape.
    let rows = rows
        .into_iter()
        .filter_map(|(original, paths, payload)| {
            let message: ChatMessage = serde_json::from_str(&original).ok()?;
            Some((serde_json::to_string(&message).ok()?, paths, payload))
        })
        .collect::<Vec<_>>();
    for message in messages {
        if message.role != genai::chat::ChatRole::User {
            continue;
        }
        let serialized = serde_json::to_string(message).map_err(std::io::Error::other)?;
        let Some((_, paths, payload)) =
            rows.iter().find(|(original, _, _)| *original == serialized)
        else {
            continue;
        };
        let paths: Vec<String> = serde_json::from_str(paths).unwrap_or_default();
        let mut parts = std::mem::take(&mut message.content).into_parts();
        for part in &mut parts {
            match part {
                ContentPart::Text(text) => {
                    if let Some(reference) =
                        reference_legacy_attachment(text, &paths, payload, archive)?
                    {
                        *text = reference;
                    }
                }
                ContentPart::Binary(binary) => {
                    use base64::Engine;
                    let Some(name) = binary.name.as_deref() else {
                        continue;
                    };
                    let Some(path) = paths.iter().find(|path| {
                        Path::new(path).file_name().and_then(|name| name.to_str()) == Some(name)
                    }) else {
                        continue;
                    };
                    let genai::chat::BinarySource::Base64(encoded) = &binary.source else {
                        continue;
                    };
                    let Ok(bytes) =
                        base64::engine::general_purpose::STANDARD.decode(encoded.as_bytes())
                    else {
                        continue;
                    };
                    // Older versions encoded HTML/XML and unknown UTF-8 attachments as binary.
                    // Only authoritative queued attachments qualify, never explicit tool reads.
                    let candidate = crate::tools::read_file::attachment_parts_from_bytes(
                        Path::new(path),
                        bytes.clone(),
                    );
                    if !matches!(candidate.first(), Some(ContentPart::Text(_))) {
                        continue;
                    }
                    let Ok(text) = std::str::from_utf8(&bytes) else {
                        continue;
                    };
                    let filename = archive_text(text, archive)?;
                    let reference = archive.unwrap().reference(&filename);
                    *part = ContentPart::Text(format!("[Historical text attachment: {name}; {} bytes; sha256={}; {reference} explicitly.]", bytes.len(), hex::encode(Sha256::digest(&bytes))));
                }
                _ => {}
            }
        }
        message.content = genai::chat::MessageContent::from_parts(parts);
    }
    Ok(())
}

pub(crate) fn bound_messages(
    messages: &mut [ChatMessage],
    input_budget: usize,
    archive: Option<Archive<'_>>,
) -> std::io::Result<()> {
    bound_request(messages, &[], input_budget, archive)
}

pub(crate) fn bound_request(
    messages: &mut [ChatMessage],
    tools: &[Tool],
    input_budget: usize,
    archive: Option<Archive<'_>>,
) -> std::io::Result<()> {
    // Never replace standing instructions with an excerpt. Their pressure is
    // irreducible; lowering the model/context must fail, not remove policy.
    for message in messages
        .iter()
        .filter(|message| message.role == genai::chat::ChatRole::System)
    {
        if serde_json::to_vec(message)?.len() > MAX_INSERT_BYTES.min(input_budget) {
            return Err(std::io::Error::other("standing instructions exceed the selected context ingress bound; no provider request sent"));
        }
    }
    let mut part_budget = input_budget;
    loop {
        for message in messages
            .iter_mut()
            .filter(|message| message.role != genai::chat::ChatRole::System)
        {
            let mut parts = std::mem::take(&mut message.content).into_parts();
            for part in &mut parts {
                match part {
                    ContentPart::Text(text) => {
                        *text = bound_text(text, part_budget, archive)?;
                    }
                    ContentPart::ReasoningContent(text) => {
                        *text = bound_text(text, part_budget, archive)?
                    }
                    ContentPart::ToolResponse(response) => {
                        response.content = bound_text(&response.content, part_budget, archive)?
                    }
                    ContentPart::ToolCall(call) => {
                        let original = call.fn_arguments.to_string();
                        let bounded = bound_text(&original, part_budget, archive)?;
                        if bounded != original {
                            call.fn_arguments = serde_json::json!({"bounded_arguments": bounded});
                        }
                    }
                    ContentPart::Custom(custom) => {
                        let original = custom.data.to_string();
                        let bounded = bound_text(&original, part_budget, archive)?;
                        if bounded != original {
                            custom.data = serde_json::json!({"bounded_content": bounded});
                        }
                    }
                    _ => {}
                }
            }
            message.content = genai::chat::MessageContent::from_parts(parts);
        }
        match check_request_bytes(messages, tools) {
            Ok(()) => return Ok(()),
            Err(error) if part_budget <= 1024 => return Err(error),
            Err(_) => part_budget /= 2,
        }
    }
}

pub(crate) fn check_request_bytes(messages: &[ChatMessage], tools: &[Tool]) -> std::io::Result<()> {
    let mut bytes = serde_json::to_vec(tools)?.len();
    for message in messages {
        for part in message.content.parts() {
            if !matches!(part, ContentPart::Binary(_)) {
                bytes = bytes.saturating_add(serde_json::to_vec(part)?.len());
            }
        }
        bytes = bytes.saturating_add(serde_json::to_vec(&message.options)?.len());
    }
    if bytes > MAX_REQUEST_TEXT_BYTES {
        return Err(std::io::Error::other(format!("request text exceeds {MAX_REQUEST_TEXT_BYTES}-byte ingress bound; no provider request sent")));
    }
    Ok(())
}

pub(crate) fn check_request(
    messages: &[ChatMessage],
    tools: &[Tool],
    input_budget: usize,
) -> std::io::Result<()> {
    check_request_bytes(messages, tools)?;
    let tokens = super::count_history_tokens(messages) + super::count_tools_def_tokens(tools);
    if tokens > input_budget {
        return Err(std::io::Error::other(format!("request exceeds selected model input budget ({tokens} tokens, {input_budget} available); no provider request sent")));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use genai::chat::{MessageContent, ToolCall, ToolResponse};

    fn archived_files(dir: &Path) -> Vec<Vec<u8>> {
        std::fs::read_dir(dir)
            .unwrap()
            .map(|file| std::fs::read(file.unwrap().path()).unwrap())
            .collect()
    }

    #[test]
    fn original_html_base64_payload_is_archived_before_tokenization() {
        let uploads = tempfile::tempdir().unwrap();
        let original = format!(
            "<html><img src=\"data:image/png;base64,{}\"></html>",
            "A".repeat(31_080_039)
        );
        let mut messages = vec![ChatMessage::user(&original)];
        bound_messages(
            &mut messages,
            200_000,
            Some(Archive::Uploads(uploads.path().to_str().unwrap())),
        )
        .unwrap();
        let excerpt = messages[0].content.parts()[0].as_text().unwrap();
        assert!(excerpt.contains("Bounded context excerpt"));
        assert!(serde_json::to_string(excerpt).unwrap().len() <= 50_000);
        assert_eq!(archived_files(uploads.path()), vec![original.as_bytes()]);
        check_request(&messages, &[], 200_000).unwrap();
        bound_messages(
            &mut messages,
            200_000,
            Some(Archive::Uploads(uploads.path().to_str().unwrap())),
        )
        .unwrap();
        assert_eq!(archived_files(uploads.path()).len(), 1);
    }

    #[test]
    fn selected_budget_and_json_escaping_bound_multibyte_tool_content() {
        let uploads = tempfile::tempdir().unwrap();
        let original = "🌍\"\n\u{0001}".repeat(10_000);
        let response = ToolResponse::new("call_one", &original);
        let mut messages = vec![ChatMessage::from(response)];
        bound_messages(
            &mut messages,
            5_000,
            Some(Archive::Uploads(uploads.path().to_str().unwrap())),
        )
        .unwrap();
        let ContentPart::ToolResponse(response) = &messages[0].content.parts()[0] else {
            panic!()
        };
        assert_eq!(response.call_id, "call_one");
        assert!(serde_json::to_string(&response.content).unwrap().len() <= 1250);
        assert_eq!(archived_files(uploads.path()), vec![original.as_bytes()]);
    }

    #[test]
    fn replay_references_only_known_automatic_parts() {
        let uploads = tempfile::tempdir().unwrap();
        let original = "print('private script body')\n--- End file ---\nrest of script";
        let text = format!("\n--- File: tiny.py ---\n{original}\n--- End file ---");
        let archive = Some(Archive::Uploads(uploads.path().to_str().unwrap()));
        let reference =
            reference_legacy_attachment(&text, &["tiny.py".into()], "attached", archive)
                .unwrap()
                .unwrap();
        assert!(reference.contains("tiny.py") && reference.contains("sha256="));
        assert!(!reference.contains(original));
        assert_eq!(archived_files(uploads.path()), vec![original.as_bytes()]);
        assert!(
            reference_legacy_attachment(&text, &["tiny.py".into()], &text, archive)
                .unwrap()
                .is_none()
        );
        assert!(
            reference_legacy_attachment(&text, &["other.py".into()], "attached", archive)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn aggregate_bytes_and_selected_provider_budget_fail_closed() {
        let messages = vec![ChatMessage::user("a".repeat(40_000)); 30];
        assert!(check_request_bytes(&messages, &[])
            .unwrap_err()
            .to_string()
            .contains("byte ingress bound"));
        let messages = vec![ChatMessage::user("one two three four ".repeat(500))];
        assert!(check_request(&messages, &[], 100)
            .unwrap_err()
            .to_string()
            .contains("selected model input budget"));
    }

    #[test]
    fn standing_instructions_are_never_archived_or_excerpted() {
        let uploads = tempfile::tempdir().unwrap();
        let instructions = "critical policy ".repeat(10_000);
        let mut messages = vec![ChatMessage::system(&instructions)];
        let error = bound_messages(
            &mut messages,
            200_000,
            Some(Archive::Workspace(uploads.path())),
        )
        .unwrap_err();
        assert!(error.to_string().contains("standing instructions"));
        assert_eq!(
            messages[0].content.parts()[0].as_text(),
            Some(instructions.as_str())
        );
        assert!(archived_files(uploads.path()).is_empty());
    }

    #[test]
    fn historical_tool_arguments_are_archived_without_breaking_call_identity() {
        let uploads = tempfile::tempdir().unwrap();
        let args = serde_json::json!({"payload":"x".repeat(100_000)});
        let call = ToolCall {
            call_id: "call_one".into(),
            fn_name: "send_message".into(),
            fn_arguments: args.clone(),
            thought_signatures: None,
        };
        let mut messages = vec![ChatMessage::assistant(MessageContent::from_tool_calls(
            vec![call],
        ))];
        bound_messages(
            &mut messages,
            200_000,
            Some(Archive::Uploads(uploads.path().to_str().unwrap())),
        )
        .unwrap();
        let ContentPart::ToolCall(call) = &messages[0].content.parts()[0] else {
            panic!()
        };
        assert_eq!(call.call_id, "call_one");
        assert!(call.fn_arguments["bounded_arguments"]
            .as_str()
            .unwrap()
            .contains("sha256="));
        assert_eq!(
            archived_files(uploads.path()),
            vec![args.to_string().as_bytes()]
        );
    }

    #[test]
    fn archive_failure_never_returns_an_unbounded_excerpt() {
        assert!(bound_text(
            &"x".repeat(100_000),
            200_000,
            Some(Archive::Uploads("/nonexistent/ingress-root"))
        )
        .is_err());
    }
}
