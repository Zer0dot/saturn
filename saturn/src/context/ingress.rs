use super::{Cost, RequestAccounting};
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

/// Tool schemas with their request cost, measured once per definition set.
pub(crate) struct RequestTools {
    pub(crate) defs: Vec<Tool>,
    tokens: usize,
    bytes: usize,
}

impl RequestTools {
    /// No tools; `bytes` is the serialized empty array `[]`.
    pub(crate) const NONE: Self = Self {
        defs: Vec::new(),
        tokens: 0,
        bytes: 2,
    };

    pub(crate) fn new(defs: Vec<Tool>) -> std::io::Result<Self> {
        let bytes = serde_json::to_vec(&defs)?.len();
        let tokens = super::count_tools_def_tokens(&defs);
        Ok(Self {
            defs,
            tokens,
            bytes,
        })
    }
}

const MAX_INSERT_BYTES: usize = 64 * 1024;

/// Application byte bound on a whole request, not a provider window; each
/// untrusted part still keeps the `MAX_INSERT_BYTES` ceiling.
pub(crate) fn request_text_limit(input_budget: usize) -> usize {
    input_budget
        .saturating_mul(4)
        .clamp(1024 * 1024, 8 * 1024 * 1024)
}

/// JSON-escaped size above which `bound_text` archives a part.
pub(crate) fn part_limit(input_budget: usize) -> usize {
    MAX_INSERT_BYTES.min(input_budget / 4)
}

pub(crate) fn bound_text(
    text: &str,
    input_budget: usize,
    archive: Option<Archive<'_>>,
) -> std::io::Result<String> {
    let limit = part_limit(input_budget);
    // JSON escaping grows a byte to at most six, plus the two quotes.
    if text.len().saturating_mul(6) + 2 <= limit || serde_json::to_string(text)?.len() <= limit {
        return Ok(text.to_owned());
    }
    let (digest, reference) = archive_text(text, archive)?;
    let header = format!("[Bounded context excerpt; original {} bytes, sha256={digest}. Full original: {reference} for a bounded read.]\n", text.len());
    let overhead = serde_json::to_string(&header)?.len();
    if overhead >= limit {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "context budget cannot fit an artifact reference",
        ));
    }
    let mut end = ((limit - overhead) / 6).min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    Ok(format!("{header}{}", &text[..end]))
}

/// Archives `text`; returns its sha256 and the reference that locates it.
fn archive_text(text: &str, archive: Option<Archive<'_>>) -> std::io::Result<(String, String)> {
    static ARCHIVES: std::sync::LazyLock<
        std::sync::Mutex<std::collections::HashMap<(String, String), String>>,
    > = std::sync::LazyLock::new(Default::default);
    let digest = hex::encode(Sha256::digest(text.as_bytes()));
    let archive = archive
        .ok_or_else(|| std::io::Error::other("oversized context requires an authorized archive"))?;
    let root = archive.root();
    let cache = || ARCHIVES.lock().unwrap_or_else(|error| error.into_inner());
    // File IO stays outside the lock; racing callers adopt the first insert.
    let filename = crate::tools::agent_fs::with_agent_fs_blocking(None, || {
        let key = (root.to_string_lossy().into_owned(), digest.clone());
        let cached = cache().get(&key).cloned();
        if let Some(filename) = &cached {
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
        let mut cache = cache();
        if let Some(winner) = cache.get(&key).filter(|now| Some(*now) != cached.as_ref()) {
            return Ok(winner.clone());
        }
        if cache.len() >= 1024 {
            cache.clear();
        }
        cache.insert(key, filename.clone());
        Ok::<_, std::io::Error>(filename)
    })
    .map_err(std::io::Error::other)??;
    Ok((digest, archive.reference(&filename)))
}

pub(crate) fn archive_receipt(
    text: &str,
    archive: Archive<'_>,
    label: &str,
) -> std::io::Result<String> {
    let (digest, reference) = archive_text(text, Some(archive))?;
    Ok(format!(
        "[{label}; {} bytes; sha256={digest}; full source: {reference} explicitly.]",
        text.len()
    ))
}

fn attachment_receipt(
    name: &str,
    text: &str,
    archive: Option<Archive<'_>>,
) -> std::io::Result<String> {
    let (digest, reference) = archive_text(text, archive)?;
    Ok(format!(
        "[Historical text attachment: {name}; {} bytes; sha256={digest}; {reference} explicitly.]",
        text.len()
    ))
}

/// The archived source of `history` with its latest user turn, and its media.
fn history_record(
    history: &[ChatMessage],
    archive: Archive<'_>,
    label: &str,
    header: &str,
) -> std::io::Result<(String, Vec<ContentPart>)> {
    let receipt = archive_receipt(&compaction_source(history)?, archive, label)?;
    let latest = latest_user_turn(history)
        .map(|message| compaction_source(std::slice::from_ref(&message)))
        .transpose()?
        .unwrap_or_default();
    let media = history
        .iter()
        .flat_map(|message| message.content.parts())
        .filter(|part| matches!(part, ContentPart::Binary(_)))
        .cloned()
        .collect();
    let text = format!("[{header}; prior tool records are not live calls.]\n{receipt}\nLatest user context:\n{latest}");
    Ok((text, media))
}

/// The newest user turn without runtime process or truncation notices, which
/// are not the user's request.
fn latest_user_turn(messages: &[ChatMessage]) -> Option<ChatMessage> {
    messages
        .iter()
        .rev()
        .filter(|message| message.role == genai::chat::ChatRole::User)
        .find_map(|message| {
            let parts: Vec<ContentPart> = message
                .content
                .parts()
                .iter()
                .filter(|part| !matches!(part, ContentPart::Text(text) if is_runtime_notice(text)))
                .cloned()
                .collect();
            (!parts.is_empty())
                .then(|| ChatMessage::user(genai::chat::MessageContent::from_parts(parts)))
        })
}

fn is_runtime_notice(text: &str) -> bool {
    crate::agent_processes::is_note_text(text)
        || crate::executor::is_truncation_notice(&ChatMessage::user(text))
}

pub(crate) fn compaction_source(messages: &[ChatMessage]) -> std::io::Result<String> {
    // Opaque protocol state must never become readable archive or summary text.
    let mut source = messages.to_vec();
    for message in &mut source {
        let parts = std::mem::take(&mut message.content)
            .into_parts()
            .into_iter()
            .filter(|part| !crate::reasoning::is_private_part(part))
            .map(|part| match part {
                ContentPart::ToolCall(mut call) => {
                    call.thought_signatures = None;
                    ContentPart::ToolCall(call)
                }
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

fn reference_text_attachment(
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
    attachment_receipt(name, body, archive).map(Some)
}

fn automatic_provenance(
    rows: Vec<(String, String, String)>,
) -> std::collections::HashMap<String, (String, String)> {
    let mut provenance = std::collections::HashMap::with_capacity(rows.len());
    for (original, paths, payload) in rows {
        let Ok(message) = serde_json::from_str::<ChatMessage>(&original) else {
            continue;
        };
        let Ok(key) = serde_json::to_string(&message) else {
            continue;
        };
        // First match wins: a duplicate later row never replaces the
        // authoritative paths or payload.
        provenance.entry(key).or_insert((paths, payload));
    }
    provenance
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
    let provenance = automatic_provenance(rows);
    for message in messages {
        if message.role != genai::chat::ChatRole::User {
            continue;
        }
        let serialized = serde_json::to_string(message).map_err(std::io::Error::other)?;
        let Some((paths, payload)) = provenance.get(&serialized) else {
            continue;
        };
        let paths: Vec<String> = serde_json::from_str(paths).unwrap_or_default();
        let mut parts = std::mem::take(&mut message.content).into_parts();
        for part in &mut parts {
            match part {
                ContentPart::Text(text) => {
                    if let Some(reference) =
                        reference_text_attachment(text, &paths, payload, archive)?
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
                    *part = ContentPart::Text(attachment_receipt(name, text, archive)?);
                }
                _ => {}
            }
        }
        message.content = genai::chat::MessageContent::from_parts(parts);
    }
    Ok(())
}

/// Bound external parts first, then collapse a reducible aggregate into an
/// authorized source receipt + latest user excerpt before ANY tokenization.
/// Returns whether row shape changed (never map these indices onto DB seqs).
pub(crate) fn bound_messages(
    messages: &mut Vec<ChatMessage>,
    input_budget: usize,
    archive: Option<Archive<'_>>,
) -> std::io::Result<bool> {
    // A failed per-part reduction leaves `messages` partly rewritten, and
    // aggregate recovery must archive the complete original.
    let original = messages.clone();
    match bound_request(messages, &RequestTools::NONE, input_budget, archive) {
        Ok(()) => return Ok(false),
        Err(error) if original.iter().any(crate::reasoning::has_private_state) => {
            *messages = original;
            return Err(error);
        }
        Err(error) if error.kind() == std::io::ErrorKind::InvalidInput => {}
        Err(error) => return Err(error),
    }
    let archive = archive
        .ok_or_else(|| std::io::Error::other("aggregate context requires an authorized archive"))?;
    let history = original
        .iter()
        .filter(|message| message.role != genai::chat::ChatRole::System)
        .cloned()
        .collect::<Vec<_>>();
    let (text, media) = history_record(
        &history,
        archive,
        "Aggregate history archive",
        "Bounded aggregate historical context",
    )?;
    let mut parts = vec![ContentPart::Text(bound_text(
        &text,
        input_budget,
        Some(archive),
    )?)];
    parts.extend(media);
    let mut projected = messages
        .iter()
        .filter(|message| message.role == genai::chat::ChatRole::System)
        .cloned()
        .collect::<Vec<_>>();
    projected.push(ChatMessage::user(genai::chat::MessageContent::from_parts(
        parts,
    )));
    check_request_bytes(&projected, &RequestTools::NONE, input_budget)?;
    *messages = projected;
    Ok(true)
}

pub(crate) fn bound_request(
    messages: &mut [ChatMessage],
    tools: &RequestTools,
    input_budget: usize,
    archive: Option<Archive<'_>>,
) -> std::io::Result<()> {
    let standing = messages
        .iter()
        .filter(|message| message.role == genai::chat::ChatRole::System);
    let bytes = tally(standing.clone().map(Cost::sized), tools).bytes;
    check_bytes(bytes, input_budget).map_err(|_| std::io::Error::other("standing instructions and tool schemas exceed the selected context application byte bound; reduce mandatory instructions or tool schemas, then retry"))?;
    let tokens = standing.map(super::message_tokens).sum::<usize>() + tools.tokens;
    if tokens > input_budget {
        return Err(std::io::Error::other(format!("standing instructions and tool schemas require {tokens} tokens, but the selected model input budget is {input_budget}; select a larger context or reduce instructions/tools, then retry")));
    }
    let mut part_budget = input_budget;
    loop {
        for message in messages
            .iter_mut()
            .filter(|message| message.role != genai::chat::ChatRole::System)
        {
            bound_parts(message, part_budget, archive)?;
        }
        match check_request_bytes(messages, tools, input_budget) {
            Ok(()) => return Ok(()),
            Err(error) if part_budget <= 1024 => return Err(error),
            Err(_) => part_budget /= 2,
        }
    }
}

/// `bound_text` over each shrinkable part of one non-system message.
pub(crate) fn bound_parts(
    message: &mut ChatMessage,
    part_budget: usize,
    archive: Option<Archive<'_>>,
) -> std::io::Result<()> {
    // Protocol-signed blocks must remain byte-exact, or fail the request bound.
    if crate::reasoning::has_private_state(message) {
        return Ok(());
    }
    let mut parts = std::mem::take(&mut message.content).into_parts();
    for part in &mut parts {
        match part {
            ContentPart::Text(text) | ContentPart::ReasoningContent(text) => {
                *text = bound_text(text, part_budget, archive)?;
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
            _ => {}
        }
    }
    message.content = genai::chat::MessageContent::from_parts(parts);
    Ok(())
}

pub(crate) fn recover_request(
    messages: &mut Vec<ChatMessage>,
    tools: &RequestTools,
    input_budget: usize,
    archive: Archive<'_>,
) -> std::io::Result<()> {
    if check_request(messages, tools, input_budget).is_ok() {
        return Ok(());
    }
    // Opaque reasoning is dropped by `compaction_source`, and the projection
    // has no assistant turn a provider would require it for.
    let (text, media) = history_record(
        &messages[1..],
        archive,
        "Recovered history archive",
        "Bounded historical context after compaction",
    )?;
    let mut budget = input_budget;
    loop {
        let excerpt = bound_text(&text, budget, Some(archive))?;
        let mut parts = vec![ContentPart::Text(excerpt)];
        parts.extend(media.iter().cloned());
        let candidate = vec![
            messages[0].clone(),
            ChatMessage::user(genai::chat::MessageContent::from_parts(parts)),
        ];
        if check_request(&candidate, tools, input_budget).is_ok() {
            *messages = candidate;
            return Ok(());
        }
        if budget <= 256 {
            return Err(std::io::Error::other("mandatory instructions, tool schemas and the recovery receipt cannot fit the selected input budget; select a larger context or reduce tools, then retry"));
        }
        budget /= 2;
    }
}

pub(crate) fn check_request_bytes(
    messages: &[ChatMessage],
    tools: &RequestTools,
    input_budget: usize,
) -> std::io::Result<()> {
    let bytes = tally(messages.iter().map(Cost::sized), tools).bytes;
    check_bytes(bytes, input_budget)
}

/// The application byte bound over request bytes, tool schemas included.
pub(crate) fn check_bytes(bytes: usize, input_budget: usize) -> std::io::Result<()> {
    let limit = request_text_limit(input_budget);
    if bytes > limit {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!(
                "request text exceeds {limit}-byte application ingress bound; no provider request sent"
            ),
        ));
    }
    Ok(())
}

/// Request totals of `costs` plus `tools`.
pub(crate) fn tally(
    costs: impl IntoIterator<Item = Cost>,
    tools: &RequestTools,
) -> RequestAccounting {
    let mut request = RequestAccounting {
        history_tokens: 0,
        tool_schema_tokens: tools.tokens,
        native_tool_tokens: 0,
        bytes: tools.bytes,
    };
    for cost in costs {
        request.history_tokens += cost.tokens;
        if cost.native {
            request.native_tool_tokens += cost.tokens;
        }
        request.bytes = request
            .bytes
            .saturating_add(cost.bytes)
            .saturating_add(cost.options);
    }
    request
}

/// `tally` within the byte bound, then within the selected input budget.
pub(crate) fn check_costs(
    costs: impl IntoIterator<Item = Cost>,
    tools: &RequestTools,
    input_budget: usize,
) -> std::io::Result<RequestAccounting> {
    let request = tally(costs, tools);
    check_bytes(request.bytes, input_budget)?;
    let tokens = request.total_tokens();
    if tokens > input_budget {
        return Err(std::io::Error::other(format!("request exceeds selected model input budget ({tokens} tokens, {input_budget} available); no provider request sent")));
    }
    Ok(request)
}

pub(crate) fn check_request(
    messages: &[ChatMessage],
    tools: &RequestTools,
    input_budget: usize,
) -> std::io::Result<()> {
    check_request_accounting(messages, tools, input_budget).map(|_| ())
}

/// Checks bytes first, so text past the byte bound is never tokenized.
pub(crate) fn check_request_accounting(
    messages: &[ChatMessage],
    tools: &RequestTools,
    input_budget: usize,
) -> std::io::Result<RequestAccounting> {
    check_request_bytes(messages, tools, input_budget)?;
    check_costs(messages.iter().map(Cost::of), tools, input_budget)
}

#[cfg(test)]
mod tests {
    use super::*;
    use genai::chat::{MessageContent, ToolCall, ToolResponse};

    #[test]
    fn latest_user_context_is_never_a_process_or_truncation_notice() {
        let note = "[runtime] Your background processes still running (1): 7 `sleep`.";
        let merged = ChatMessage::user(MessageContent::from_parts(vec![
            ContentPart::from_text("deploy it"),
            ContentPart::from_text(note),
        ]));
        let messages = [
            merged,
            ChatMessage::assistant("done"),
            ChatMessage::user(note),
            crate::executor::truncation_notice(),
        ];
        let latest = latest_user_turn(&messages).unwrap();
        assert_eq!(latest.content.joined_texts().as_deref(), Some("deploy it"));
    }

    #[test]
    fn provenance_index_preserves_exact_typed_shape_and_first_match() {
        let original = ChatMessage::user("same authoritative shape");
        let canonical = serde_json::to_string(&original).unwrap();
        let index = automatic_provenance(vec![
            ("malformed".into(), "ignored".into(), "ignored".into()),
            (
                serde_json::to_string_pretty(&original).unwrap(),
                "first-paths".into(),
                "first-payload".into(),
            ),
            (
                canonical.clone(),
                "later-paths".into(),
                "later-payload".into(),
            ),
            (
                serde_json::to_string(&ChatMessage::assistant("same authoritative shape")).unwrap(),
                "assistant-paths".into(),
                "assistant-payload".into(),
            ),
        ]);
        assert_eq!(index.len(), 2);
        assert_eq!(
            index[&canonical],
            ("first-paths".into(), "first-payload".into())
        );
        assert!(!index
            .contains_key(&serde_json::to_string(&ChatMessage::user("edited shape")).unwrap()));
    }

    #[test]
    fn final_accounting_keeps_exact_budget_and_byte_checks() {
        let messages = vec![
            ChatMessage::system("policy"),
            ChatMessage::user("hello 世界"),
        ];
        let tokens = super::super::count_history_tokens(&messages);
        let accounting = check_request_accounting(&messages, &RequestTools::NONE, tokens).unwrap();
        assert_eq!(accounting.history_tokens, tokens);
        assert_eq!(accounting.total_tokens(), tokens);
        assert_eq!(accounting.native_tool_tokens, 0);
        assert!(check_request(&messages, &RequestTools::NONE, tokens - 1).is_err());
        let oversized = vec![ChatMessage::user("x".repeat(1024 * 1024 + 1))];
        assert!(check_request(&oversized, &RequestTools::NONE, 1)
            .unwrap_err()
            .to_string()
            .contains("byte"));
    }

    fn uploads_in(dir: &tempfile::TempDir) -> Option<Archive<'_>> {
        Some(Archive::Uploads(dir.path().to_str().unwrap()))
    }

    fn archived_files(dir: &Path) -> Vec<Vec<u8>> {
        std::fs::read_dir(dir)
            .unwrap()
            .map(|file| std::fs::read(file.unwrap().path()).unwrap())
            .collect()
    }

    #[test]
    fn byte_bound_never_rewrites_opaque_thinking() {
        let block = ContentPart::from_custom(
            serde_json::json!({"type":"redacted_thinking", "data":"opaque ".repeat(300_000)}),
            None,
        );
        let mut messages = vec![ChatMessage::assistant(
            genai::chat::MessageContent::from_parts(vec![block]),
        )];
        let original = serde_json::to_value(&messages).unwrap();
        assert!(bound_request(&mut messages, &RequestTools::NONE, 1024, None).is_err());
        assert_eq!(serde_json::to_value(&messages).unwrap(), original);
    }

    #[test]
    fn signed_reasoning_is_not_archived_or_rewritten_at_the_part_limit() {
        let mut messages = vec![ChatMessage::assistant(
            genai::chat::MessageContent::from_parts(vec![
                ContentPart::ThoughtSignature("signature".into()),
                ContentPart::ReasoningContent("thinking ".repeat(20_000)),
            ]),
        )];
        let original = serde_json::to_value(&messages).unwrap();
        bound_request(&mut messages, &RequestTools::NONE, 1024, None).unwrap();
        assert_eq!(serde_json::to_value(&messages).unwrap(), original);
    }

    #[test]
    fn aggregate_projection_fails_closed_but_recovery_omits_signed_continuations() {
        let archive = tempfile::tempdir().unwrap();
        let mut messages = vec![
            ChatMessage::system("policy"),
            ChatMessage::assistant(MessageContent::from_parts(vec![
                ContentPart::ThoughtSignature("signature-sentinel".into()),
                ContentPart::ReasoningContent("public thinking ".repeat(100_000)),
                ContentPart::from_custom(
                    serde_json::json!({"type":"redacted_thinking", "data":"opaque-sentinel"}),
                    None,
                ),
            ])),
            ChatMessage::user("latest"),
        ];
        let original = serde_json::to_value(&messages).unwrap();
        assert!(bound_messages(
            &mut messages,
            1024,
            Some(Archive::Workspace(archive.path()))
        )
        .is_err());
        assert_eq!(serde_json::to_value(&messages).unwrap(), original);
        assert!(archived_files(archive.path()).is_empty());
        // The last resort must not halt the agent: it projects a bounded
        // record that never carries the opaque state, readable or replayed.
        recover_request(
            &mut messages,
            &RequestTools::NONE,
            4096,
            Archive::Workspace(archive.path()),
        )
        .unwrap();
        assert_eq!(messages.len(), 2);
        assert!(!messages.iter().any(crate::reasoning::has_private_state));
        let request = serde_json::to_string(&messages).unwrap();
        assert!(request.contains("latest"), "{request}");
        assert!(check_request(&messages, &RequestTools::NONE, 4096).is_ok());
        let archived = archived_files(archive.path());
        assert!(!archived.is_empty());
        for text in archived
            .iter()
            .map(|bytes| String::from_utf8_lossy(bytes))
            .chain([request.into()])
        {
            for hidden in ["signature-sentinel", "opaque-sentinel"] {
                assert!(!text.contains(hidden));
            }
        }
    }

    #[test]
    fn compaction_text_source_omits_opaque_parts_and_tool_mirrors() {
        let messages = vec![ChatMessage::assistant(MessageContent::from_parts(vec![
            ContentPart::Text("visible answer".into()),
            ContentPart::ReasoningContent("visible reasoning".into()),
            ContentPart::ThoughtSignature("signature-sentinel".into()),
            ContentPart::from_custom(
                serde_json::json!({"type":"redacted_thinking", "data":"redacted-sentinel"}),
                None,
            ),
            ContentPart::from_custom(
                serde_json::json!({"type":"saturn_reasoning_provenance", "protocol":"marker-sentinel"}),
                None,
            ),
            ContentPart::ToolCall(ToolCall {
                call_id: "call".into(),
                fn_name: "lookup".into(),
                fn_arguments: serde_json::json!({}),
                thought_signatures: Some(vec!["mirror-sentinel".into()]),
            }),
        ]))];
        let original = serde_json::to_value(&messages).unwrap();
        let source = compaction_source(&messages).unwrap();
        for hidden in [
            "signature-sentinel",
            "redacted-sentinel",
            "marker-sentinel",
            "mirror-sentinel",
        ] {
            assert!(!source.contains(hidden));
        }
        assert!(source.contains("visible answer"));
        assert!(source.contains("visible reasoning"));
        assert!(source.contains("lookup"));
        assert_eq!(serde_json::to_value(&messages).unwrap(), original);
    }

    #[test]
    fn recovery_keeps_the_request_not_the_truncation_notice() {
        let latest_context = |messages: &[ChatMessage]| {
            let text = messages.last().unwrap().content.parts()[0]
                .as_text()
                .unwrap()
                .to_string();
            text.split("Latest user context:")
                .nth(1)
                .unwrap_or_else(|| panic!("{text}"))
                .to_string()
        };
        let history = || {
            let mut rows = vec![ChatMessage::system("policy")];
            rows.extend(
                (0..6_000).map(|i| ChatMessage::assistant(format!("step {i} {}", "x".repeat(200)))),
            );
            rows.extend([
                ChatMessage::user("THE_REAL_REQUEST"),
                ChatMessage::assistant("half an ans"),
                crate::executor::truncation_notice(),
            ]);
            rows
        };
        let archive = tempfile::tempdir().unwrap();
        let mut recovered = history();
        recover_request(
            &mut recovered,
            &RequestTools::NONE,
            5_000,
            Archive::Workspace(archive.path()),
        )
        .unwrap();
        let mut aggregated = history();
        assert!(bound_messages(
            &mut aggregated,
            5_000,
            Some(Archive::Workspace(archive.path())),
        )
        .unwrap());
        for messages in [recovered, aggregated] {
            let latest = latest_context(&messages);
            assert!(latest.contains("THE_REAL_REQUEST"), "{latest}");
            assert!(!latest.contains("cut off"), "{latest}");
        }
    }
    #[test]
    fn last_resort_history_projection_preserves_policy_media_and_exact_source() {
        let archive = tempfile::tempdir().unwrap();
        let policy = "mandatory policy stays byte exact";
        let media = ContentPart::Binary(genai::chat::Binary::from_base64(
            "image/png",
            "iVBORw0KGgo=",
            Some("image.png".into()),
        ));
        let mut messages = vec![
            ChatMessage::system(policy),
            ChatMessage::user(MessageContent::from_parts(vec![
                ContentPart::Text("earlier context ".repeat(20_000)),
                media.clone(),
            ])),
            ChatMessage::assistant("historical reasoning ".repeat(20_000)),
            ChatMessage::user("LATEST_WORK_MUST_SURVIVE"),
        ];
        let original = compaction_source(&messages[1..]).unwrap();
        recover_request(
            &mut messages,
            &RequestTools::NONE,
            5_000,
            Archive::Workspace(archive.path()),
        )
        .unwrap();
        check_request(&messages, &RequestTools::NONE, 5_000).unwrap();
        assert_eq!(messages[0].content.parts()[0].as_text(), Some(policy));
        assert!(messages[1].content.parts().iter().any(
            |part| serde_json::to_value(part).unwrap() == serde_json::to_value(&media).unwrap()
        ));
        let text = messages[1].content.parts()[0].as_text().unwrap();
        assert!(text.contains("LATEST_WORK_MUST_SURVIVE"));
        assert!(text.contains("Recovered history archive"));
        assert!(archived_files(archive.path())
            .iter()
            .any(|bytes| bytes == original.as_bytes()));
        assert_eq!(messages.len(), 2);
    }

    #[test]
    fn original_html_base64_payload_is_archived_before_tokenization() {
        let uploads = tempfile::tempdir().unwrap();
        let original = format!(
            "<html><img src=\"data:image/png;base64,{}\"></html>",
            "A".repeat(31_080_039)
        );
        let mut messages = vec![ChatMessage::user(&original)];
        bound_messages(&mut messages, 200_000, uploads_in(&uploads)).unwrap();
        let excerpt = messages[0].content.parts()[0].as_text().unwrap();
        assert!(excerpt.contains("Bounded context excerpt"));
        assert!(serde_json::to_string(excerpt).unwrap().len() <= 50_000);
        assert_eq!(archived_files(uploads.path()), vec![original.as_bytes()]);
        check_request(&messages, &RequestTools::NONE, 200_000).unwrap();
        bound_messages(&mut messages, 200_000, uploads_in(&uploads)).unwrap();
        assert_eq!(archived_files(uploads.path()).len(), 1);
    }

    #[test]
    fn selected_budget_and_json_escaping_bound_multibyte_tool_content() {
        let uploads = tempfile::tempdir().unwrap();
        let original = "🌍\"\n\u{0001}".repeat(10_000);
        let response = ToolResponse::new("call_one", &original);
        let mut messages = vec![ChatMessage::from(response)];
        bound_messages(&mut messages, 5_000, uploads_in(&uploads)).unwrap();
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
        let archive = uploads_in(&uploads);
        let reference = reference_text_attachment(&text, &["tiny.py".into()], "attached", archive)
            .unwrap()
            .unwrap();
        let receipt = format!(
            "[Historical text attachment: tiny.py; {} bytes; sha256={}; [File: context-",
            original.len(),
            hex::encode(Sha256::digest(original))
        );
        assert!(reference.starts_with(&receipt), "{reference}");
        assert!(
            reference.ends_with(".txt (text/plain)]. Use read_upload or read_file explicitly.]")
        );
        assert!(!reference.contains(original));
        assert_eq!(archived_files(uploads.path()), vec![original.as_bytes()]);
        assert!(
            reference_text_attachment(&text, &["tiny.py".into()], &text, archive)
                .unwrap()
                .is_none()
        );
        assert!(
            reference_text_attachment(&text, &["other.py".into()], "attached", archive)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn aggregate_bytes_and_selected_provider_budget_fail_closed() {
        let messages = vec![ChatMessage::user("a".repeat(40_000)); 30];
        assert!(check_request_bytes(&messages, &RequestTools::NONE, 200_000)
            .unwrap_err()
            .to_string()
            .contains("byte application ingress bound"));
        let messages = vec![ChatMessage::user("one two three four ".repeat(500))];
        assert!(check_request(&messages, &RequestTools::NONE, 100)
            .unwrap_err()
            .to_string()
            .contains("selected model input budget"));
    }

    #[test]
    fn standing_instructions_are_never_archived_or_excerpted() {
        let uploads = tempfile::tempdir().unwrap();
        let instructions = "critical policy ".repeat(10_000);
        let mut messages = vec![ChatMessage::system(&instructions)];
        let error = bound_messages(&mut messages, 100, Some(Archive::Workspace(uploads.path())))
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
        bound_messages(&mut messages, 200_000, uploads_in(&uploads)).unwrap();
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
    fn intact_archives_are_reused_and_changed_or_missing_ones_rewritten() {
        let original = "x".repeat(100_000);
        for uploads in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let archive = if uploads {
                uploads_in(&dir)
            } else {
                Some(Archive::Workspace(dir.path()))
            };
            let bound = || bound_text(&original, 200_000, archive).unwrap();
            let only_file = || {
                let mut files = std::fs::read_dir(dir.path()).unwrap();
                let path = files.next().unwrap().unwrap().path();
                assert!(files.next().is_none());
                assert_eq!(std::fs::read(&path).unwrap(), original.as_bytes());
                path
            };
            let first = bound();
            assert_eq!(bound(), first);
            let edited = only_file();
            std::fs::write(&edited, "edited").unwrap();
            let second = bound();
            std::fs::remove_file(&edited).unwrap();
            let missing = only_file();
            assert!(second.contains(missing.file_name().unwrap().to_str().unwrap()));
            std::fs::remove_file(&missing).unwrap();
            let third = bound();
            assert!(third.contains(only_file().file_name().unwrap().to_str().unwrap()));
        }
    }

    #[test]
    fn racing_archives_of_one_text_agree_on_the_reference() {
        let dir = tempfile::tempdir().unwrap();
        let start = std::sync::Barrier::new(8);
        for round in 0..32 {
            let original = format!("{round} ").repeat(2_000);
            let bound = || {
                start.wait();
                bound_text(&original, 8_192, uploads_in(&dir)).unwrap()
            };
            let excerpts: std::collections::HashSet<String> = std::thread::scope(|scope| {
                let threads: Vec<_> = (0..8).map(|_| scope.spawn(bound)).collect();
                threads.into_iter().map(|t| t.join().unwrap()).collect()
            });
            assert_eq!(excerpts.len(), 1);
        }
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
