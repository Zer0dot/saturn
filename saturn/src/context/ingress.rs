use super::{transcript::json_len, Cost, RequestAccounting};
use crate::reasoning::is_signed;
use genai::chat::{Binary, BinarySource, ChatMessage, ChatRole, ContentPart, Tool};
use sha2::{Digest, Sha256};
use std::borrow::{Borrow, Cow};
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

    /// Makes the file `filename` hold `bytes`. An intact file is left alone; any
    /// other is replaced whole, so no reader finds a part and no link is followed.
    fn keep(self, filename: &str, bytes: &[u8]) -> std::io::Result<()> {
        use crate::tools::agent_fs::{read_regular, read_upload};
        let root = self.root();
        let path = root.join(filename);
        let kept = match self {
            Self::Uploads(_) => read_upload(root, &path),
            Self::Workspace(_) => read_regular(&path),
        };
        if kept.is_ok_and(|kept| kept == bytes) {
            return Ok(());
        }
        // Created for its owner alone.
        let mut file = tempfile::Builder::new()
            .prefix(".context-")
            .tempfile_in(root)?;
        std::io::Write::write_all(&mut file, bytes)?;
        file.persist(path)?;
        Ok(())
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

/// Archives `bytes` under a name made from their sha256; returns both.
fn archive_bytes(
    bytes: &[u8],
    extension: &str,
    archive: Archive<'_>,
) -> std::io::Result<(String, String)> {
    let digest = hex::encode(Sha256::digest(bytes));
    let filename = format!("context-{digest}.{extension}");
    crate::tools::agent_fs::with_agent_fs_blocking(None, || archive.keep(&filename, bytes))
        .map_err(std::io::Error::other)??;
    Ok((digest, filename))
}

/// Archives `text`; returns its sha256 and the reference that locates the file.
fn archive_text(text: &str, archive: Option<Archive<'_>>) -> std::io::Result<(String, String)> {
    let archive = archive
        .ok_or_else(|| std::io::Error::other("oversized context requires an authorized archive"))?;
    let (digest, filename) = archive_bytes(text.as_bytes(), "txt", archive)?;
    Ok((digest, archive.reference(&filename)))
}

/// Archives what `binary` embeds, `None` if nothing, and returns its path.
pub(crate) fn archive_media(
    binary: &Binary,
    archive: Archive<'_>,
) -> std::io::Result<Option<String>> {
    use base64::Engine;
    let BinarySource::Base64(encoded) = &binary.source else {
        return Ok(None);
    };
    // The payload itself where it is damaged: no other copy exists.
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(encoded.as_bytes())
        .unwrap_or_else(|_| encoded.as_bytes().to_vec());
    let name = Path::new(binary.name.as_deref().unwrap_or_default());
    // Uploads are served by extension: a name must not make one a web page.
    let extension = name
        .extension()
        .and_then(|extension| extension.to_str())
        .filter(|_| crate::tools::read_file::is_binary_extension(name))
        .unwrap_or("bin");
    let (_, filename) = archive_bytes(&bytes, extension, archive)?;
    let path = archive.root().join(filename);
    Ok(Some(path.to_string_lossy().into_owned()))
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

fn attachment_receipt(name: &str, text: &str, archive: Archive<'_>) -> std::io::Result<String> {
    let (digest, reference) = archive_text(text, Some(archive))?;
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
        .filter(|message| message.role == ChatRole::User)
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
    let name = |message| {
        let text = |file: &str| format!("[Media body omitted from text archive: {file}]");
        super::name_media(message, text).into_owned()
    };
    let mut source: Vec<_> = messages.iter().map(name).collect();
    // Opaque protocol state must never become readable archive or summary text.
    for message in &mut source {
        let parts = std::mem::take(&mut message.content)
            .into_parts()
            .into_iter()
            .filter(|part| !(part.is_custom() || part.is_thought_signature()))
            .map(|part| match part {
                ContentPart::ToolCall(mut call) => {
                    call.thought_signatures = None;
                    ContentPart::ToolCall(call)
                }
                other => other,
            })
            .collect::<Vec<_>>();
        message.content = genai::chat::MessageContent::from_parts(parts);
    }
    serde_json::to_string(&source).map_err(std::io::Error::other)
}

/// Begins a file that old versions put into the message it came with.
const INLINE_FILE: &str = "\n--- File: ";

/// Whether `message` holds a file the way old versions stored them.
pub(crate) fn embeds_files(message: &ChatMessage) -> bool {
    message.content.parts().iter().any(|part| match part {
        ContentPart::Binary(binary) => matches!(binary.source, BinarySource::Base64(_)),
        ContentPart::Text(text) => message.role == ChatRole::User && text.starts_with(INLINE_FILE),
        _ => false,
    })
}

pub(crate) fn json(message: &ChatMessage) -> String {
    serde_json::to_string(message).unwrap_or_default()
}

/// Where the last reply starts, with the partial ones before it.
pub(crate) fn last_reply<M: Borrow<ChatMessage>>(messages: &[M]) -> usize {
    let is_reply = |message: &M| message.borrow().role == ChatRole::Assistant;
    let end = messages.iter().rposition(is_reply).map_or(0, |at| at + 1);
    let before = messages[..end].iter().rposition(|it| !is_reply(it));
    before.map_or(0, |at| at + 1)
}

/// Begins what stands for compacted history.
const SUMMARY: &str = "[COMPACTED HISTORY - ";
/// Begins it where a compaction still did not fit.
const CUT: &str = "[COMPACTED HISTORY - cut to a bounded record]\n";

pub(crate) fn is_summary(message: &ChatMessage) -> bool {
    let text = message.content.first_text();
    text.is_some_and(|text| text.starts_with(SUMMARY))
}

pub(crate) fn is_cut(message: &ChatMessage) -> bool {
    let text = message.content.first_text();
    text.is_some_and(|text| text.starts_with(CUT))
}

/// A history row, and the queued message that it delivered.
#[derive(sqlx::FromRow)]
pub(crate) struct StoredRow {
    pub(crate) seq: i64,
    pub(crate) agent_id: String,
    message_json: String,
    from_label: Option<String>,
    /// Its agent has no stored prompt yet: no request holds it as it is here.
    pub(crate) unsent: bool,
    /// Its own agent is a fork.
    forked: bool,
    attachments: Option<String>,
    payload: Option<String>,
}

impl StoredRow {
    /// The rows that `agent_id` can see, inherited ones first.
    pub(crate) async fn all(
        pool: &sqlx::SqlitePool,
        agent_id: &str,
    ) -> Result<Vec<(Self, ChatMessage)>, sqlx::Error> {
        let rows: Vec<Self> = sqlx::query_as(
            "SELECT h.seq, h.agent_id, h.message_json, h.from_label, m.attachments, m.payload,
                    (SELECT ephemeral_parent_id FROM agents WHERE id = h.agent_id)
                      IS NOT NULL AS forked,
                    NOT EXISTS (SELECT 1 FROM agent_prefix p WHERE p.agent_id = h.agent_id)
                      AS unsent
             FROM agents a JOIN agent_history h ON h.agent_id IN (a.id, a.ephemeral_parent_id)
             LEFT JOIN messages m ON m.id = h.message_id
             WHERE a.id = ? AND (h.agent_id = a.id OR h.seq <= a.ephemeral_history_snapshot_rowid)
             ORDER BY h.agent_id = a.id, h.seq",
        )
        .bind(agent_id)
        .fetch_all(pool)
        .await?;
        // Corrupt rows are never sent.
        let parsed = |row: Self| Some((serde_json::from_str(&row.message_json).ok()?, row));
        let parsed = rows.into_iter().filter_map(parsed);
        let mut rows: Vec<_> = parsed.map(|(message, row)| (row, message)).collect();
        // A fork is not sent what its parent was asked last.
        let own = rows.partition_point(|(row, _)| row.agent_id != agent_id);
        let settled = |(row, message): &(Self, ChatMessage)| {
            crate::history_projection::is_settled(row.from_label.as_deref())
                && !crate::executor::is_truncation_notice(message)
        };
        let seen = rows[..own].iter().rposition(settled);
        rows.drain(seen.map_or(0, |at| at + 1)..own);
        Ok(rows)
    }

    /// Cuts `message`, but not a fork's replies: its asker reads those rows.
    pub(crate) fn bound(
        &self,
        message: &mut ChatMessage,
        archive: Archive<'_>,
    ) -> std::io::Result<bool> {
        let answers = self.forked && message.role == ChatRole::Assistant;
        bound_parts(message, usize::MAX, Some(archive), answers)
    }

    /// The stored form and the label of `message` in the place of this row. Its
    /// readers see what they saw: files that it embeds, if not larger than
    /// `file_limit`, become uploads.
    pub(crate) fn rewritten(
        &self,
        message: &ChatMessage,
        uploads_dir: &str,
        file_limit: usize,
    ) -> std::io::Result<(String, Option<String>)> {
        let mut was: serde_json::Value = serde_json::from_str(&self.message_json)?;
        was["from"] = serde_json::json!(self.from_label);
        let stored = crate::tools::agent_fs::with_agent_fs_blocking(None, || {
            crate::history_projection::deliver_files(&mut was, uploads_dir, file_limit)
        });
        // GET /history retries the upload.
        if let Err(error) = stored.map_err(std::io::Error::other).flatten() {
            tracing::warn!(seq = self.seq, %error, "Embedded file not stored as an upload");
        }
        let mut now = serde_json::json!(message);
        crate::history_projection::carry(&was, &mut now);
        let label = was["from"].as_str().map(str::to_owned);
        Ok((now.to_string(), label))
    }

    /// Stores `json`, the `blobs` that it names and `label` in the place of this
    /// row, unless the row has changed since or, with `idle`, a turn of its
    /// agent has begun: that has read it.
    pub(crate) async fn replace(
        &self,
        pool: &sqlx::SqlitePool,
        json: &str,
        label: Option<&str>,
        blobs: &[crate::prefix::media::MediaBlob],
        idle: bool,
    ) -> Result<bool, sqlx::Error> {
        let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
        for blob in blobs {
            crate::db::put_media_blob(&mut *tx, blob).await?;
        }
        let updated = sqlx::query(
            "UPDATE agent_history SET message_json = ?, from_label = ?
             WHERE seq = ? AND message_json = ?
               AND (NOT ? OR agent_id IN (SELECT id FROM agents WHERE status = 'idle'))",
        )
        .bind(json)
        .bind(label)
        .bind(self.seq)
        .bind(&self.message_json)
        .bind(idle)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(updated.rows_affected() == 1)
    }

    /// Archives the text files that an old version embedded in `message`, the
    /// one of this row, and leaves a receipt for each. Only attachments that
    /// the queued message lists qualify, never what it quotes.
    pub(crate) fn reference_files(
        &self,
        message: &mut ChatMessage,
        archive: Archive<'_>,
    ) -> std::io::Result<()> {
        let (Some(attachments), Some(payload)) = (&self.attachments, &self.payload) else {
            return Ok(());
        };
        if message.role != ChatRole::User {
            return Ok(());
        }
        let paths: Vec<String> = serde_json::from_str(attachments).unwrap_or_default();
        for part in message.content.iter_mut() {
            let receipt = match part {
                ContentPart::Text(text) => {
                    reference_text_attachment(text, &paths, payload, archive)?
                }
                ContentPart::Binary(binary) => reference_binary_text(binary, &paths, archive)?,
                _ => None,
            };
            if let Some(receipt) = receipt {
                *part = ContentPart::Text(receipt);
            }
        }
        Ok(())
    }
}

/// The text that the archive file at `path` held, from what readers see of the
/// rows of `agent_id`: the file goes with the workspace, the rows stay.
pub(crate) async fn archived_text(
    pool: &sqlx::SqlitePool,
    agent_id: &str,
    path: &Path,
) -> Option<String> {
    let name = path.file_name()?.to_str()?;
    let digest = name.strip_prefix("context-")?.strip_suffix(".txt")?;
    let is_it = |text: &&str| hex::encode(Sha256::digest(text)) == digest;
    let rows = StoredRow::all(pool, agent_id).await.ok()?;
    let mut rows = rows
        .iter()
        .filter(|(row, _)| row.message_json.contains(digest));
    rows.find_map(|(row, _)| {
        let mut entry = serde_json::from_str(&row.message_json).ok()?;
        let shown = crate::history_projection::take_shown(&mut entry)?;
        let shown: genai::chat::MessageContent = serde_json::from_value(shown).ok()?;
        shown.parts().iter().filter_map(text_of).find_map(|text| {
            let file = inline_file(&text).map(|(_, body)| body);
            let mut held = [Some(&*text), file].into_iter().flatten();
            held.find(is_it).map(str::to_owned)
        })
    })
}

/// The path among `paths` of the file called `name`.
fn path_of<'a>(name: &str, paths: &'a [String]) -> Option<&'a Path> {
    let mut paths = paths.iter().map(Path::new);
    paths.find(|path| path.file_name().and_then(|it| it.to_str()) == Some(name))
}

/// The name and the text of a file that `text` is, as old versions put it.
fn inline_file(text: &str) -> Option<(&str, &str)> {
    let (name, body) = text.strip_prefix(INLINE_FILE)?.split_once(" ---\n")?;
    Some((name, body.strip_suffix("\n--- End file ---")?))
}

fn reference_text_attachment(
    text: &str,
    paths: &[String],
    payload: &str,
    archive: Archive<'_>,
) -> std::io::Result<Option<String>> {
    match inline_file(text) {
        Some((name, body)) if !payload.contains(text) && path_of(name, paths).is_some() => {
            attachment_receipt(name, body, archive).map(Some)
        }
        _ => Ok(None),
    }
}

/// Older versions embedded HTML, XML and other text attachments as binary.
fn reference_binary_text(
    binary: &Binary,
    paths: &[String],
    archive: Archive<'_>,
) -> std::io::Result<Option<String>> {
    use base64::Engine;
    let name = binary.name.as_deref().unwrap_or_default();
    let (Some(path), BinarySource::Base64(encoded)) = (path_of(name, paths), &binary.source) else {
        return Ok(None);
    };
    let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(encoded.as_bytes()) else {
        return Ok(None);
    };
    let parts = crate::tools::read_file::attachment_parts_from_bytes(path, bytes.clone());
    match std::str::from_utf8(&bytes) {
        Ok(text) if matches!(parts.first(), Some(ContentPart::Text(_))) => {
            attachment_receipt(name, text, archive).map(Some)
        }
        _ => Ok(None),
    }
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
    match bound_request(messages, input_budget, archive) {
        Ok(()) => return Ok(false),
        Err(error) if original.iter().any(is_signed) => {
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
        .filter(|message| message.role != ChatRole::System)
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
        .filter(|message| message.role == ChatRole::System)
        .cloned()
        .collect::<Vec<_>>();
    projected.push(ChatMessage::user(genai::chat::MessageContent::from_parts(
        parts,
    )));
    check_request_bytes(&projected, &RequestTools::NONE, input_budget)?;
    *messages = projected;
    Ok(true)
}

fn bound_request(
    messages: &mut [ChatMessage],
    input_budget: usize,
    archive: Option<Archive<'_>>,
) -> std::io::Result<()> {
    let standing = messages
        .iter()
        .filter(|message| message.role == ChatRole::System);
    let tools = &RequestTools::NONE;
    let bytes = tally(standing.clone().map(Cost::sized), tools).bytes;
    check_bytes(bytes, input_budget).map_err(|_| std::io::Error::other("standing instructions exceed the selected context application byte bound; reduce mandatory instructions, then retry"))?;
    let tokens = standing.map(super::message_tokens).sum::<usize>();
    if tokens > input_budget {
        return Err(std::io::Error::other(format!("standing instructions require {tokens} tokens, but the selected model input budget is {input_budget}; select a larger context or reduce instructions, then retry")));
    }
    let mut part_budget = input_budget;
    loop {
        for message in messages.iter_mut() {
            bound_parts(message, part_budget, archive, false)?;
        }
        match check_request_bytes(messages, tools, input_budget) {
            Ok(()) => return Ok(()),
            Err(error) if part_budget <= 1024 => return Err(error),
            Err(_) => part_budget /= 2,
        }
    }
}

/// The text of a part that may be cut.
fn text_of(part: &ContentPart) -> Option<Cow<'_, str>> {
    match part {
        ContentPart::Text(text) | ContentPart::ReasoningContent(text) => Some(text.into()),
        ContentPart::ToolResponse(response) => Some(response.content.as_str().into()),
        ContentPart::ToolCall(call) => Some(call.fn_arguments.to_string().into()),
        _ => None,
    }
}

/// Whether [`bound_parts`] has anything to cut.
pub(crate) fn is_oversized(message: &ChatMessage, budget: usize) -> bool {
    let limit = part_limit(budget);
    let mut texts = message.content.parts().iter().filter_map(text_of);
    !is_fixed(message) && texts.any(|text| json_len(&text) > limit)
}

/// Whether `message` must stay whole: instructions, notices and signed parts.
fn is_fixed(message: &ChatMessage) -> bool {
    message.role == ChatRole::System || is_signed(message)
}

/// `bound_text` over each part of `message`, or all but its text. Returns
/// whether it cut one.
pub(crate) fn bound_parts(
    message: &mut ChatMessage,
    budget: usize,
    archive: Option<Archive<'_>>,
    keeps_text: bool,
) -> std::io::Result<bool> {
    let mut cut = false;
    if is_fixed(message) {
        return Ok(cut);
    }
    let mut header = None;
    for part in message.content.iter_mut() {
        if let ContentPart::Custom(custom) = part {
            header = custom
                .data
                .get_mut("item")
                .and_then(|item| item.as_object_mut());
            continue;
        }
        let header = header.take();
        let kept = keeps_text && part.is_text();
        let Some(text) = text_of(part).filter(|_| !kept) else {
            continue;
        };
        let bounded = bound_text(&text, budget, archive)?;
        if bounded == *text {
            continue;
        }
        cut = true;
        match part {
            ContentPart::Text(text) | ContentPart::ReasoningContent(text) => *text = bounded,
            ContentPart::ToolResponse(response) => response.content = bounded,
            ContentPart::ToolCall(call) => {
                call.fn_arguments = serde_json::json!({ "bounded_arguments": bounded });
                // It may repeat the arguments as they came.
                header.map(|item| item.shift_remove("arguments"));
            }
            _ => {}
        }
    }
    Ok(cut)
}

/// Leaves the standing prompt and one bounded record of all that follows it.
pub(crate) fn recover_request(
    messages: &mut Vec<ChatMessage>,
    tools: &RequestTools,
    input_budget: usize,
    archive: Archive<'_>,
) -> std::io::Result<()> {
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
        let mut parts = vec![ContentPart::Text(format!("{CUT}{excerpt}"))];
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
        media_tokens: 0,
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

    #[test]
    fn clipped_arguments_leave_no_copy_in_the_header_of_their_call() {
        let dir = tempfile::tempdir().unwrap();
        let args = serde_json::json!({"text": "x".repeat(400_000)});
        let header = serde_json::json!({"type":"openai_resp_item", "item":{
            "type":"function_call", "id":"fc_1", "arguments":format!(" {args}")}});
        let call = ToolCall {
            call_id: "call".into(),
            fn_name: "write_file".into(),
            fn_arguments: args,
            thought_signatures: None,
        };
        let cited = serde_json::json!({"type":"anthropic_text_block", "text_digest":"d",
            "block":{"type":"text", "text":null, "citations":[{"title":"Source"}]}});
        let mut message = ChatMessage::assistant(MessageContent::from_parts(vec![
            ContentPart::from_custom(cited.clone(), None),
            ContentPart::Text("said".into()),
            ContentPart::from_custom(header, None),
            ContentPart::ToolCall(call),
        ]));
        assert!(is_oversized(&message, 10_000));
        bound_parts(&mut message, 10_000, uploads_in(&dir), false).unwrap();
        let stored = json(&message);
        assert!(stored.len() < 100_000, "{} bytes", stored.len());
        assert!(stored.contains("fc_1") && stored.contains("bounded_arguments"));
        assert_eq!(message.content.parts()[0].as_custom().unwrap().data, cited);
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
        assert!(bound_request(&mut messages, 1024, None).is_err());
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
        bound_request(&mut messages, 1024, None).unwrap();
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
        let archive = uploads_in(&uploads).unwrap();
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
    fn parts_that_overflow_only_together_are_all_cut() {
        let uploads = tempfile::tempdir().unwrap();
        let budget = 200_000;
        let text = |index| format!("{index} {}", "word ".repeat(9_000));
        let mut messages: Vec<_> = (0..25).map(|at| ChatMessage::user(text(at))).collect();
        assert!(!messages.iter().any(|it| is_oversized(it, budget)));
        assert!(check_request_bytes(&messages, &RequestTools::NONE, budget).is_err());
        assert!(!bound_messages(&mut messages, budget, uploads_in(&uploads)).unwrap());
        check_request_bytes(&messages, &RequestTools::NONE, budget).unwrap();
        assert_eq!(messages.len(), 25);
        for message in &messages {
            assert!(message
                .content
                .first_text()
                .unwrap()
                .starts_with("[Bounded"));
        }
        assert_eq!(archived_files(uploads.path()).len(), 25);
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
        use std::os::unix::fs::MetadataExt;
        let original = "x".repeat(100_000);
        for uploads in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let archive = if uploads {
                uploads_in(&dir)
            } else {
                Some(Archive::Workspace(dir.path()))
            };
            let bound = || bound_text(&original, 200_000, archive).unwrap();
            let only_file = |excerpt: &str| {
                let mut files = std::fs::read_dir(dir.path()).unwrap();
                let path = files.next().unwrap().unwrap().path();
                assert!(files.next().is_none());
                assert!(std::fs::symlink_metadata(&path).unwrap().is_file());
                assert_eq!(std::fs::read(&path).unwrap(), original.as_bytes());
                assert!(excerpt.contains(path.file_name().unwrap().to_str().unwrap()));
                path
            };
            let first = bound();
            let kept = only_file(&first);
            let written = || std::fs::metadata(&kept).unwrap().ino();
            let inode = written();
            assert_eq!(bound(), first);
            assert_eq!(written(), inode, "an intact file is left alone");

            std::fs::write(&kept, "edited").unwrap();
            assert_eq!(bound(), first);
            only_file(&first);

            std::fs::remove_file(&kept).unwrap();
            assert_eq!(bound(), first);
            only_file(&first);

            let elsewhere = tempfile::NamedTempFile::new().unwrap();
            std::fs::remove_file(&kept).unwrap();
            std::os::unix::fs::symlink(elsewhere.path(), &kept).unwrap();
            assert_eq!(bound(), first);
            only_file(&first);
            assert_eq!(elsewhere.as_file().metadata().unwrap().len(), 0);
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
