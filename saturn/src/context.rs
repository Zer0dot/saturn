//! Auto-compacts agent history once it exceeds a configured token threshold.

pub mod calibration;
pub(crate) mod ingress;
mod transcript;
mod working_history;

#[doc(hidden)]
pub use transcript::panic_on_unsound_requests;
pub(crate) use transcript::{Cost, Transcript};

use self::calibration::TokenRatio;
use crate::config::Destination;
use crate::db;
use crate::events::{self, EventBus, SystemEvent};
use crate::executor::codex_transport::refuses_token;
use crate::executor::llm_retry::{retry_operation, RetryScope};
use crate::interrupt::InterruptCause;
use crate::prefix::media::{replace_media, Blobs, MediaNote, Weight, NOT_SENT};
use crate::reasoning::{exclude_thinking, native_thinking_digests, omit_foreign};
use crate::util::truncate;
use genai::chat::{Binary, ChatMessage, ChatRequest, ChatRole, ContentPart};
use genai::Client;
use sha2::{Digest, Sha256};
use sqlx::SqlitePool;
use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};
use std::time::Duration;
use tokio::sync::{watch, Semaphore};
use tracing::{debug, info, warn};

/// Whether `model` may be served by Codex, which rejects `stream: false`.
pub fn requires_streaming(model: &str) -> bool {
    model.starts_with("openai_resp::")
}

/// Run the summarizer as a stream and return its text and stop reason.
/// `chat_options` must be the caller's: it carries the output reservation,
/// without which the summary truncates at the provider's default cap.
pub(crate) async fn stream_summary(
    client: &Client,
    model: &str,
    chat_req: ChatRequest,
    chat_options: &genai::chat::ChatOptions,
) -> Result<(Option<String>, Option<genai::chat::StopReason>), genai::Error> {
    use futures::StreamExt as _;
    use genai::chat::ChatStreamEvent;

    let options = chat_options.clone().with_capture_content(true);
    let mut response = client
        .exec_chat_stream(model, chat_req, Some(&options))
        .await?;
    let (mut text, mut stop) = (None, None);
    while let Some(event) = response.stream.next().await {
        if let ChatStreamEvent::End(end) = event? {
            text = end.captured_first_text().map(str::to_string);
            stop = end.captured_stop_reason;
        }
    }
    Ok((text, stop))
}

// cl100k_base encoding; counts are approximate but consistent for thresholds.
static TOKENIZER: LazyLock<tiktoken_rs::CoreBPE> =
    LazyLock::new(|| tiktoken_rs::cl100k_base().expect("Failed to load cl100k_base tokenizer"));

pub fn count_tokens(text: &str) -> usize {
    TOKENIZER.encode_with_special_tokens(text).len()
}

/// [`count_tokens`] by text digest, for texts that turns keep repeating.
struct TokenMemo {
    counted: Mutex<HashMap<[u8; 32], usize>>,
    capacity: usize,
}

static MESSAGES: LazyLock<TokenMemo> = LazyLock::new(|| TokenMemo::new(1 << 17));
/// Kept apart from history, which would evict it: async workers count tools.
static TOOLS: LazyLock<TokenMemo> = LazyLock::new(|| TokenMemo::new(1 << 10));

impl TokenMemo {
    fn new(capacity: usize) -> Self {
        Self {
            counted: Default::default(),
            capacity,
        }
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<[u8; 32], usize>> {
        self.counted.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn knows(&self, text: &str) -> bool {
        let digest: [u8; 32] = Sha256::digest(text).into();
        self.lock().contains_key(&digest)
    }

    fn count(&self, text: &str) -> usize {
        let digest = Sha256::digest(text).into();
        if let Some(tokens) = self.lock().get(&digest) {
            return *tokens;
        }
        // Encoded outside the lock: other turns are counting too.
        let tokens = count_tokens(text);
        let mut counted = self.lock();
        if counted.len() >= self.capacity {
            counted.clear();
        }
        counted.insert(digest, tokens);
        tokens
    }
}

/// Name, type and, where it is known, path of the file that `binary` came from.
fn file_of(binary: &Binary) -> String {
    let name = binary.name.as_deref().unwrap_or("unnamed");
    let file = format!("{name} ({})", binary.content_type);
    match MediaNote::of(binary).and_then(|note| note.path) {
        Some(path) => format!("{file} at {path}"),
        None => file,
    }
}

/// `message` with what `text` makes of its file in the place of each media part
/// and its label.
fn name_media(message: &ChatMessage, text: impl Fn(&str) -> String) -> Cow<'_, ChatMessage> {
    if message.content.binaries().is_empty() {
        return Cow::Borrowed(message);
    }
    let mut message = message.clone();
    replace_media(&mut message, |binary| {
        ContentPart::Text(text(&file_of(&binary)))
    });
    Cow::Owned(message)
}

/// Stands for media that a compaction dropped. Row views need its ` at `.
fn dropped(binary: &Binary) -> String {
    let file = file_of(binary);
    let name = binary.name.as_deref().unwrap_or("unnamed");
    let path = MediaNote::of(binary).and_then(|note| note.path);
    let (at, hint) = match path {
        Some(_) => (String::new(), "; open it if you need it"),
        None => (format!(" at {name}"), ""),
    };
    format!("[File: {file}{at}{NOT_SENT}file again after a compaction{hint}]")
}

/// Names answered media, but for the newest within `room` provider tokens and
/// half of the limits. Returns the tokens of what stays.
fn drop_old_media(messages: &mut [ChatMessage], blobs: &Blobs, room: usize) -> usize {
    let answered = ingress::last_reply(messages);
    let new = blobs.weigh(&messages[answered..]).tokens;
    let mut kept = 0;
    for at in (0..answered).rev() {
        if messages[at].content.binaries().is_empty() {
            continue;
        }
        let media = blobs.weigh(&messages[at..]);
        let fits = media.parts <= Weight::MAX_PARTS / 2
            && media.bytes <= Weight::MAX_BYTES / 2
            && media.tokens <= new + room;
        if fits {
            kept = media.tokens - new;
        } else {
            let text = |binary| ContentPart::Text(dropped(&binary));
            replace_media(&mut messages[at], text);
        }
    }
    kept
}

/// Text of a message for token counting.
fn message_to_text(msg: &ChatMessage) -> String {
    let msg = name_media(msg, |file| format!("[File: {file}]"));
    let mut text = String::new();
    for (index, part) in msg
        .content
        .parts()
        .iter()
        .filter_map(|part| match part {
            ContentPart::Text(t) | ContentPart::ReasoningContent(t) => {
                Some(Cow::Borrowed(t.as_str()))
            }
            ContentPart::ToolCall(tc) => Some(Cow::Owned(format!(
                "tool_call: {} {}",
                tc.fn_name, tc.fn_arguments
            ))),
            ContentPart::ToolResponse(tr) => {
                Some(Cow::Owned(format!("tool_response: {}", tr.content)))
            }
            _ => None,
        })
        .enumerate()
    {
        if index > 0 {
            text.push('\n');
        }
        text.push_str(&part);
    }
    text
}

/// The texts a message is counted by: its own, then any opaque protocol state,
/// which weighs on the context but never enters summary text.
fn counted_texts(msg: &ChatMessage) -> impl Iterator<Item = Cow<'_, str>> {
    let opaque = msg.content.parts().iter().filter_map(|part| match part {
        ContentPart::ThoughtSignature(sig) => Some(Cow::Borrowed(sig.as_str())),
        ContentPart::Custom(custom) => Some(Cow::Owned(custom.data.to_string())),
        _ => None,
    });
    std::iter::once(Cow::Owned(message_to_text(msg))).chain(opaque)
}

fn message_tokens(message: &ChatMessage) -> usize {
    counted_texts(message)
        .map(|text| MESSAGES.count(&text))
        .sum()
}

pub fn count_history_tokens(messages: &[ChatMessage]) -> usize {
    messages.iter().map(message_tokens).sum()
}

/// [`count_history_tokens`] off the async workers, or `None` below `floor`.
pub(crate) async fn count_history_tokens_reaching(
    messages: Vec<ChatMessage>,
    floor: usize,
) -> (Vec<ChatMessage>, Option<usize>) {
    let messages = Arc::new(messages);
    let tokens = measured(&messages, count_history_tokens).await;
    let reached = (tokens >= floor).then_some(tokens);
    (Arc::unwrap_or_clone(messages), reached)
}

static SLOTS: LazyLock<Semaphore> = LazyLock::new(|| {
    let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
    Semaphore::new(cores.div_ceil(2))
});

/// Uncounted text, in bytes, that never waits: about 1 ms of tokenizing.
const BRIEF: usize = 16 * 1024;
/// How long one slow text may hold up the counts queued behind it.
const LEASE: Duration = Duration::from_millis(500);

/// Runs `measure`, which tokenizes `messages`, off the async workers. Past
/// [`BRIEF`] it needs a slot, one per two cores: a burst of turns must leave
/// the rest free.
async fn measured<T: Send + 'static>(
    messages: &Arc<Vec<ChatMessage>>,
    measure: impl FnOnce(&[ChatMessage]) -> T + Send + 'static,
) -> T {
    let uncounted = |messages: &[ChatMessage]| -> usize {
        let texts = messages.iter().flat_map(counted_texts);
        let uncounted = texts.filter(|text| !MESSAGES.knows(text));
        uncounted.map(|text| text.len()).sum()
    };
    let mut measuring = std::pin::pin!(off_workers(messages, measure));
    if off_workers(messages, uncounted).await > BRIEF {
        let _slot = SLOTS.acquire().await.expect("never closed");
        if let Ok(done) = tokio::time::timeout(LEASE, measuring.as_mut()).await {
            return done;
        }
    }
    measuring.await
}

async fn off_workers<T: Send + 'static>(
    messages: &Arc<Vec<ChatMessage>>,
    work: impl FnOnce(&[ChatMessage]) -> T + Send + 'static,
) -> T {
    let messages = messages.clone();
    tokio::task::spawn_blocking(move || work(&messages))
        .await
        .expect("message measurement panicked")
}

/// One pass over the immutable final provider request. Native tool messages
/// are a subset of history, not an additional budget charge.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct RequestAccounting {
    pub history_tokens: usize,
    pub media_tokens: usize,
    pub tool_schema_tokens: usize,
    pub native_tool_tokens: usize,
    /// Serialized request size, tool schemas included.
    pub bytes: usize,
}

impl RequestAccounting {
    pub fn total_tokens(&self) -> usize {
        self.history_tokens + self.media_tokens + self.tool_schema_tokens
    }
}

/// Tokens contributed by tool definitions (name+description+JSON schema).
pub fn count_tools_def_tokens(tools: &[genai::chat::Tool]) -> usize {
    tools
        .iter()
        .map(|t| TOOLS.count(&serde_json::to_string(t).unwrap_or_default()))
        .sum()
}

/// Summary message stored at the head of history after compaction.
/// `pretail_tokens` must count ONLY the summarized portion, not the tail.
pub fn format_summary_message(pretail_tokens: usize, summary_text: &str) -> ChatMessage {
    // Assistant role keeps the LLM's continuity story coherent.
    ChatMessage::assistant(format!(
        "[COMPACTED HISTORY - {} tokens compressed to summary]\n\n{}\n\n[tool#/result# are historical records; output bodies omitted; never replay automatically.]",
        pretail_tokens, summary_text
    ))
}

/// Summarizer prompt; `tail_preview` anchors the "don't restate the tail" rule.
fn format_compaction_prompt(history_text: &str, tail_preview: Option<&str>) -> String {
    let tail_note = match tail_preview {
        Some(preview) => format!(
            "The summary you produce will be FOLLOWED by the most recent messages of the \
             conversation, with historical tools reduced to identity/inputs and oversized boundary entries excerpted. Do not restate content \
             that overlaps with the retained tail excerpt. Preserve essential content outside that excerpt. Focus on durable context the agent \
             will need to recall but won't see in the tail.\n\n\
             The retained tail begins with:\n```\n{}\n```",
            preview
        ),
        None => "The summary will replace the full history, so nothing essential should be lost."
            .to_string(),
    };

    format!(
        r#"Summarize the following conversation history, preserving:
- Key decisions and their reasoning
- Important state (pending tasks, active workstreams, callback obligations)
- Critical information needed for continuity
- Any promises or commitments made
- Temporal context (when key events occurred)

{tail_note}

Respond with a summary in this format:
## Context Summary
[Your summary here]

## Pending Items
- [Any incomplete tasks or obligations]

## Key State
- [Important state variables or context]

## Timeline
- [Key events with approximate timestamps]

---
CONVERSATION HISTORY TO SUMMARIZE:

{history_text}"#
    )
}

fn project_signed_rows(history: &mut [ChatMessage]) -> Vec<usize> {
    // Size the possible tail as it will replay after the prefix rewrite.
    let mut signed_rows = Vec::new();
    for (index, row) in history.iter_mut().enumerate() {
        let planned = native_thinking_digests(row);
        if !planned.is_empty() {
            signed_rows.push(index);
            exclude_thinking(std::slice::from_mut(row), &planned);
        }
    }
    signed_rows
}

async fn read_history(
    pool: &SqlitePool,
    agent_id: &str,
) -> Result<(db::HistorySnapshot, Blobs), CompactionError> {
    let snapshot = db::get_history_snapshot(pool, agent_id).await?;
    let snapshot = snapshot.ok_or(CompactionError::AgentMissing)?;
    let media = Blobs::default().unread(&snapshot.messages);
    let blobs = Blobs::read(pool, &media).await?;
    Ok((snapshot, blobs))
}

/// Where a summary request goes. Its prompt and options fit only that
/// destination, so each attempt checks that `now` still names it.
pub(crate) struct SummaryRoute<'a> {
    pub destination: Destination,
    pub now: &'a (dyn Fn() -> Destination + Sync),
}

/// Compact an authoritative history snapshot and commit only if its revision
/// is still current; forks with inherited rows always whole-replace.
/// `chat_options` must be the turn's own (refusal fallback, output
/// reservation). Without a `route` the client alone decides where it goes.
/// Emits only the terminal event; `ExecutorContext::compact` owns
/// `compaction_started`.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn compact_history_with_reconciliation(
    pool: &SqlitePool,
    agent_id: &str,
    model: &str,
    client: &Client,
    events: &EventBus,
    ratio: &TokenRatio,
    tail_tokens: usize,
    input_budget: Option<usize>,
    archive: Option<ingress::Archive<'_>>,
    chat_options: &genai::chat::ChatOptions,
    route: Option<&SummaryRoute<'_>>,
    interrupt_rx: Option<&mut watch::Receiver<Option<InterruptCause>>>,
    interrupt_map: Option<&crate::InterruptMap>,
    retry: &mut crate::executor::llm_retry::RetryState,
) -> Result<(Vec<ChatMessage>, usize), CompactionError> {
    let (_sender, mut fallback_rx) = watch::channel(None);
    let interrupt_rx = interrupt_rx.unwrap_or(&mut fallback_rx);
    let scope = RetryScope::Compaction;
    if let Some(cause) = scope.interrupt(*interrupt_rx.borrow()) {
        return Err(CompactionError::Interrupted { cause });
    }
    let read = || read_history(pool, agent_id);
    let read = retry_operation(pool, events, agent_id, retry, interrupt_rx, scope, read);
    let (snapshot, blobs) = read.await?;
    let ingress_budget = input_budget.unwrap_or(200_000);
    let mut bounded_history = snapshot.messages.clone();
    let room = ratio.real(tail_tokens / 2);
    let kept = ratio.counted(drop_old_media(&mut bounded_history, &blobs, room));
    let tail_tokens = tail_tokens.saturating_sub(kept);
    let signed_rows = project_signed_rows(&mut bounded_history);
    let aggregate_projected =
        ingress::bound_messages(&mut bounded_history, ingress_budget, archive)?;
    let history = bounded_history.as_slice();
    let is_fork = snapshot.revision.has_inherited_history();
    if history.is_empty() {
        events::emit(
            events,
            SystemEvent::CompactionCompleted {
                agent_id: agent_id.to_string(),
                summary_len: 0,
            },
        );
        return Ok((Vec::new(), 0));
    }
    // Preserve bounded source + exact overflow receipts BEFORE tool projection
    // removes tool bodies. Never depend on the summarizer repeating pointers.
    let source_receipt = archive
        .map(|archive| {
            ingress::archive_receipt(
                &ingress::compaction_source(history)?,
                archive,
                "Compaction source archive",
            )
        })
        .transpose()?;
    // Projected row indices do not map onto DB seqs, so an aggregate
    // projection keeps no tail and replaces the whole history.
    let mut working = working_history::prepare(
        history,
        if aggregate_projected { 0 } else { tail_tokens },
        is_fork,
    );
    let split = working.split;
    let omit_foreign = |rows: &mut [ChatMessage]| {
        if let Some(route) = route {
            omit_foreign(rows, &route.destination, model);
        }
    };
    let tail_preview = working.messages.get(split).cloned().map(|mut row| {
        omit_foreign(std::slice::from_mut(&mut row));
        truncate(&message_to_text(&row), 200)
    });

    if !aggregate_projected && !signed_rows.is_empty() {
        let exclusions =
            retry_operation(pool, events, agent_id, retry, interrupt_rx, scope, || {
                db::thinking_exclusions(pool, agent_id)
            })
            .await?;
        working.restore_signed_rows(&snapshot.messages, signed_rows, &exclusions);
        ingress::check_request_bytes(
            &working.summary,
            &ingress::RequestTools::NONE,
            ingress_budget,
        )?;
    }
    omit_foreign(&mut working.summary);
    let pretail = working.summary.as_slice();
    let pretail_tokens = count_history_tokens(pretail);
    info!(
        agent_id = %agent_id,
        messages = history.len(),
        pretail_messages = pretail.len(),
        pretail_tokens,
        tail_messages = history.len() - split,
        tail_budget_tokens = tail_tokens,
        boundary_tokens = working.boundary_tokens,
        is_fork,
        split,
        "Starting history compaction"
    );

    // Plain-text serialization so the LLM doesn't think it IS the assistant.
    let mut history_text = String::new();
    for msg in pretail {
        let role = match msg.role {
            _ if crate::executor::is_truncation_notice(msg) => "System",
            ChatRole::System => "System",
            ChatRole::User => "User",
            ChatRole::Assistant => "Assistant",
            ChatRole::Tool => "Tool",
        };
        history_text.push_str(&format!("[{}]\n{}\n\n", role, message_to_text(msg)));
    }

    let system_prompt = "You are a context compaction system. Your job is to summarize an earlier portion of a conversation while bounded recent history remains visible to the agent.";
    let full_prompt = format_compaction_prompt(&history_text, tail_preview.as_deref());
    let user_prompt = ingress::bound_text(&full_prompt, ingress_budget, archive)?;

    let archive_reference =
        (user_prompt != full_prompt).then(|| user_prompt.lines().next().unwrap_or("").to_owned());
    let chat_req = ChatRequest::new(crate::executor::prompt_cache::with_cache_breakpoints(vec![
        ChatMessage::system(system_prompt),
        ChatMessage::user(user_prompt.clone()),
    ]));
    let messages = &chat_req.messages;
    debug!(
        agent_id = %agent_id,
        "Compaction user prompt:\n{}",
        truncate(&user_prompt, 2000)
    );

    let summarizer_request_tokens = if pretail.is_empty() {
        0
    } else {
        count_history_tokens(messages)
    };
    if let Some(cause) = scope.interrupt(*interrupt_rx.borrow()) {
        return Err(CompactionError::Interrupted { cause });
    }
    if let Some(budget) = input_budget {
        if summarizer_request_tokens > budget {
            return Err(CompactionError::SummaryInputTooLarge {
                tokens: summarizer_request_tokens,
                budget,
            });
        }
    }
    ingress::check_request(messages, &ingress::RequestTools::NONE, ingress_budget)?;
    let mut summary_text = retry_operation(
        pool, events, agent_id, retry, interrupt_rx, scope,
        || async {
            let now = route.map(|route| (route.now)());
            if now.as_ref().map(|now| &now.binding) != route.map(|route| &route.destination.binding) {
                return Ok(Err(CompactionError::DestinationChanged));
            }
            let call = async {
                Ok::<_, CompactionError>(if pretail.is_empty() {
                    (Some("Recent working history retained. tool#/result# are historical records; output bodies omitted; never replay automatically.".to_string()), None)
                } else if requires_streaming(model) {
                    stream_summary(client, model, chat_req.clone(), chat_options).await?
                } else {
                    let response = client.exec_chat(model, chat_req.clone(), Some(chat_options)).await?;
                    (response.first_text().map(str::to_string), response.stop_reason)
                })
            };
            let (summary, stop_reason) = match now {
                Some(now) => match now.send(call).await {
                    // The caller has a new token to get before a retry.
                    Err(CompactionError::Llm(error)) if refuses_token(&error, &now) => {
                        return Ok(Err(error.into()))
                    }
                    answer => answer?,
                },
                None => call.await?,
            };
            if crate::executor::is_refusal_stop(stop_reason.as_ref()) {
                return Err(CompactionError::Refusal { model: model.to_string() });
            }
            if stop_reason.as_ref().is_some_and(genai::chat::StopReason::is_max_tokens) {
                return Err(CompactionError::Truncated { reserved: chat_options.max_tokens });
            }
            let summary = summary.filter(|text| !text.trim().is_empty());
            summary.map(Ok).ok_or(CompactionError::NoSummary)
        },
    ).await??;

    summary_text = ingress::bound_text(&summary_text, ingress_budget, archive)?;
    if let Some(reference) = source_receipt {
        summary_text.push('\n');
        summary_text.push_str(&reference);
    }
    if let Some(reference) = archive_reference {
        summary_text.push('\n');
        summary_text.push_str(&reference);
    }
    info!(
        agent_id = %agent_id,
        summary_len = summary_text.len(),
        "Compaction complete"
    );

    let summary_message = if pretail.is_empty() {
        ChatMessage::user(format!(
            "[COMPACTED HISTORY - recent working history retained]\n{summary_text}"
        ))
    } else {
        format_summary_message(pretail_tokens, &summary_text)
    };

    let mode = if aggregate_projected || split == history.len() {
        db::HistoryCompactionMode::WholeReplace
    } else {
        let tail_start_seq =
            snapshot
                .revision
                .own_seq_at(split)
                .ok_or(CompactionError::HistoryChanged {
                    expected_rows: snapshot.revision.row_count(),
                    actual_rows: snapshot.revision.row_count(),
                })?;
        db::HistoryCompactionMode::PrefixKeepTail { tail_start_seq }
    };
    let committed = commit_compaction(
        pool,
        agent_id,
        events,
        &snapshot.revision,
        &summary_message,
        mode,
        &working.messages[split..],
        interrupt_rx,
        interrupt_map,
        retry,
    )
    .await?;
    info!(
        agent_id = %agent_id,
        summarized_input_tokens = pretail_tokens,
        summarizer_request_tokens,
        summary_tokens = message_tokens(&summary_message),
        summary_kind = if pretail.is_empty() { "projection_marker" } else { "llm_summary" },
        preserved_appends = committed.1,
        "Compaction token accounting"
    );
    events::emit(
        events,
        SystemEvent::CompactionCompleted {
            agent_id: agent_id.to_string(),
            summary_len: summary_text.len(),
        },
    );
    Ok(committed)
}

/// What the record of a cut history has to fit beside, within `budget`.
#[derive(Clone, Copy)]
pub(crate) struct Cut<'a> {
    pub(crate) standing: &'a ChatMessage,
    pub(crate) tools: &'a ingress::RequestTools,
    pub(crate) budget: usize,
}

/// Stores one bounded record in the place of a history that a compaction could
/// not make fit.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn cut_history(
    pool: &SqlitePool,
    agent_id: &str,
    events: &EventBus,
    cut: Cut<'_>,
    archive: ingress::Archive<'_>,
    interrupt_rx: &mut watch::Receiver<Option<InterruptCause>>,
    interrupt_map: &crate::InterruptMap,
    retry: &mut crate::executor::llm_retry::RetryState,
) -> Result<(Vec<ChatMessage>, usize), CompactionError> {
    let scope = RetryScope::Compaction;
    let read = || read_history(pool, agent_id);
    let read = retry_operation(pool, events, agent_id, retry, interrupt_rx, scope, read);
    let (snapshot, blobs) = read.await?;
    let mut messages = vec![cut.standing.clone()];
    messages.extend(snapshot.messages);
    drop_old_media(&mut messages, &blobs, 0);
    ingress::recover_request(&mut messages, cut.tools, cut.budget, archive)?;
    let record = messages.remove(1);
    let committed = commit_compaction(
        pool,
        agent_id,
        events,
        &snapshot.revision,
        &record,
        db::HistoryCompactionMode::WholeReplace,
        &[],
        interrupt_rx,
        Some(interrupt_map),
        retry,
    )
    .await?;
    let summary_len = message_to_text(&record).len();
    info!(agent_id = %agent_id, summary_len, "Cut history to a bounded record");
    events::emit(
        events,
        SystemEvent::CompactionCompleted {
            agent_id: agent_id.to_string(),
            summary_len,
        },
    );
    Ok(committed)
}

/// Commits `summary` and the `tail` that `mode` keeps, unless the history was
/// rewritten since `revision`. Returns the new history and how many rows came
/// after that revision.
#[allow(clippy::too_many_arguments)]
async fn commit_compaction(
    pool: &SqlitePool,
    agent_id: &str,
    events: &EventBus,
    revision: &db::HistoryRevision,
    summary: &ChatMessage,
    mode: db::HistoryCompactionMode,
    tail: &[ChatMessage],
    interrupt_rx: &mut watch::Receiver<Option<InterruptCause>>,
    interrupt_map: Option<&crate::InterruptMap>,
    retry: &mut crate::executor::llm_retry::RetryState,
) -> Result<(Vec<ChatMessage>, usize), CompactionError> {
    let scope = RetryScope::Compaction;
    let finalization = match interrupt_map {
        Some(map) => crate::interrupt::lock_finalization(map, agent_id).await,
        None => None,
    };
    if let Some(cause) = scope.interrupt(*interrupt_rx.borrow()) {
        return Err(CompactionError::Interrupted { cause });
    }
    let preserved_appends =
        db::commit_history_compaction_with_tail(pool, revision, summary, mode, tail)
            .await
            .map_err(|error| match error {
                db::HistoryCommitError::Database(error) => CompactionError::Database(error),
                db::HistoryCommitError::AgentMissing => CompactionError::AgentMissing,
                db::HistoryCommitError::Conflict {
                    expected_rows,
                    actual_rows,
                } => CompactionError::HistoryChanged {
                    expected_rows,
                    actual_rows,
                },
            })?;
    drop(finalization);
    let mut history = retry_operation(pool, events, agent_id, retry, interrupt_rx, scope, || {
        db::get_history_snapshot(pool, agent_id)
    })
    .await?
    .ok_or(CompactionError::AgentMissing)?
    .messages;
    let exclusions = retry_operation(pool, events, agent_id, retry, interrupt_rx, scope, || {
        db::thinking_exclusions(pool, agent_id)
    })
    .await?;
    exclude_thinking(&mut history, &exclusions);
    Ok((history, preserved_appends))
}

/// [`compact_history`] that archives oversized input under `archive_dir`.
#[allow(clippy::too_many_arguments)]
pub async fn compact_history_in_workspace(
    pool: &SqlitePool,
    agent_id: &str,
    model: &str,
    client: &Client,
    events: &EventBus,
    tail_tokens: usize,
    chat_options: &genai::chat::ChatOptions,
    interrupt_rx: Option<&mut watch::Receiver<Option<InterruptCause>>>,
    interrupt_map: Option<&crate::InterruptMap>,
    archive_dir: &std::path::Path,
) -> Result<Vec<ChatMessage>, CompactionError> {
    compact_history_with_reconciliation(
        pool,
        agent_id,
        model,
        client,
        events,
        &TokenRatio::default(),
        tail_tokens,
        None,
        Some(ingress::Archive::Workspace(archive_dir)),
        chat_options,
        None,
        interrupt_rx,
        interrupt_map,
        &mut crate::executor::llm_retry::RetryState::default(),
    )
    .await
    .map(|(history, _)| history)
}

#[allow(clippy::too_many_arguments)]
pub async fn compact_history(
    pool: &SqlitePool,
    agent_id: &str,
    model: &str,
    client: &Client,
    events: &EventBus,
    tail_tokens: usize,
    chat_options: &genai::chat::ChatOptions,
    interrupt_rx: Option<&mut watch::Receiver<Option<InterruptCause>>>,
    interrupt_map: Option<&crate::InterruptMap>,
) -> Result<Vec<ChatMessage>, CompactionError> {
    compact_history_with_reconciliation(
        pool,
        agent_id,
        model,
        client,
        events,
        &TokenRatio::default(),
        tail_tokens,
        None,
        None,
        chat_options,
        None,
        interrupt_rx,
        interrupt_map,
        &mut crate::executor::llm_retry::RetryState::default(),
    )
    .await
    .map(|(history, _)| history)
}

/// Ceiling on the marker row this writes, so the truncation it performs can
/// pay for the row it adds.
const TRUNCATION_MARKER_TOKENS: usize = 32;

/// Operator-retry recovery when summarization can't succeed: drops the oldest
/// rows until history plus its marker fits `budget` (history's share alone,
/// net of system prompt and tool schemas). Returns the rows dropped.
pub async fn force_truncate_to_budget(
    pool: &SqlitePool,
    agent_id: &str,
    budget: usize,
    events: &EventBus,
) -> Result<usize, sqlx::Error> {
    let mut history = db::get_history_messages(pool, agent_id).await?;
    let exclusions = db::thinking_exclusions(pool, agent_id).await?;
    exclude_thinking(&mut history, &exclusions);
    let total = history
        .iter()
        .map(|message| {
            if native_thinking_digests(message).is_empty() {
                count_tokens(&message_to_text(message))
            } else {
                message_tokens(message)
            }
        })
        .sum();
    if total <= budget {
        return Ok(0);
    }

    // Only a real cut invalidates the surviving tail's signed blocks.
    let mut room = budget.saturating_sub(TRUNCATION_MARKER_TOKENS);
    let mut dropped = history.len();
    for message in history.iter_mut().skip(1).rev() {
        let planned = native_thinking_digests(message);
        exclude_thinking(std::slice::from_mut(message), &planned);
        let cost = count_tokens(&message_to_text(message));
        if cost > room {
            break;
        }
        room -= cost;
        dropped -= 1;
    }

    let own_rowids = db::get_own_history_rowids(pool, agent_id).await?;
    // A fork's inherited rows aren't ours to delete; its snapshot bound is
    // dropped on compaction, so by here every row is the agent's own.
    if own_rowids.len() != history.len() {
        warn!(
            agent_id = %agent_id,
            rowid_count = own_rowids.len(),
            history_len = history.len(),
            "Rowid count mismatched history; refusing to truncate"
        );
        return Ok(0);
    }
    let marker = ChatMessage::assistant(format!(
        "[TRUNCATED HISTORY - {dropped} oldest messages dropped to fit the context window]"
    ));
    // Dropping every row leaves no tail to anchor on; one past the last rowid
    // clears them all and leaves the marker as the whole history.
    let tail_start = own_rowids
        .get(dropped)
        .copied()
        .unwrap_or_else(|| own_rowids[own_rowids.len() - 1] + 1);
    db::replace_history_prefix_with_summary(pool, agent_id, &marker, tail_start).await?;
    warn!(agent_id = %agent_id, dropped, "Force-truncated history to fit the window");
    // Every rowid and seq below the marker is gone; without the pair a client
    // keeps serving its cached history for rows that no longer exist.
    crate::events::emit(
        events,
        SystemEvent::CompactionStarted {
            agent_id: agent_id.to_string(),
            token_count: total,
        },
    );
    crate::events::emit(
        events,
        SystemEvent::CompactionCompleted {
            agent_id: agent_id.to_string(),
            summary_len: message_to_text(&marker).len(),
        },
    );
    Ok(dropped)
}

#[derive(Debug, thiserror::Error)]
pub enum CompactionError {
    #[error("Context ingress: {0}")]
    Ingress(#[from] std::io::Error),
    #[error("Database error: {0}")]
    Database(#[from] sqlx::Error),
    #[error("LLM error: {}", crate::executor::llm_retry::error_detail(.0))]
    Llm(#[from] genai::Error),
    #[error("{}", crate::executor::ExecutorError::CodexSignedOut)]
    CodexSignedOut,
    #[error("compaction input exceeds model budget ({tokens} tokens, {budget} available); no summary request sent")]
    SummaryInputTooLarge { tokens: usize, budget: usize },
    #[error("the model's destination changed during compaction")]
    DestinationChanged,
    #[error("LLM returned no summary")]
    NoSummary,
    #[error("model '{model}' declined to summarize (safety refusal)")]
    Refusal { model: String },
    #[error("summary outgrew its output budget ({}) and was discarded unread",
        match reserved { Some(n) => format!("{n} tokens reserved"),
                         None => "provider default".to_string() })]
    Truncated { reserved: Option<u32> },
    #[error("Agent not found")]
    AgentMissing,
    #[error("history changed during compaction ({expected_rows} rows in snapshot, {actual_rows} rows now)")]
    HistoryChanged {
        expected_rows: usize,
        actual_rows: usize,
    },
    #[error("history kept changing during compaction; exhausted {attempts} same-turn attempts ({expected_rows} rows in last snapshot, {actual_rows} rows at commit)")]
    HistoryRaceExhausted {
        attempts: usize,
        expected_rows: usize,
        actual_rows: usize,
    },
    #[error("compaction interrupted by {cause:?}")]
    Interrupted { cause: InterruptCause },
}

impl<E: Into<CompactionError>> From<crate::executor::llm_retry::RetryError<E>> for CompactionError {
    fn from(error: crate::executor::llm_retry::RetryError<E>) -> Self {
        match error {
            crate::executor::llm_retry::RetryError::Failed(error) => error.into(),
            crate::executor::llm_retry::RetryError::Interrupted(cause) => {
                Self::Interrupted { cause }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use genai::chat::MessageContent;

    fn signed_answer(signature: &str) -> ChatMessage {
        crate::reasoning::captured_message(
            genai::chat::StreamEnd {
                captured_content: Some(MessageContent::from_parts(vec![
                    ContentPart::ReasoningContent("thinking ".repeat(500)),
                    ContentPart::ThoughtSignature(signature.into()),
                    ContentPart::Text("answer".into()),
                ])),
                ..Default::default()
            },
            Some(crate::provider_keys::ProviderName::Anthropic),
            genai::adapter::AdapterKind::Anthropic,
        )
    }

    #[test]
    fn summarized_prefix_keeps_only_still_valid_reasoning() {
        let source = [signed_answer("confirmed"), signed_answer("fresh")];
        let exclusions = native_thinking_digests(&source[0]);
        let mut projected = source.clone();
        let signed_rows = project_signed_rows(&mut projected);
        let mut working = working_history::prepare(&projected, 0, false);
        working.restore_signed_rows(&source, signed_rows, &exclusions);
        assert_eq!(message_to_text(&working.summary[0]), "answer");
        assert_eq!(
            message_to_text(&working.summary[1]),
            message_to_text(&source[1])
        );
    }

    #[tokio::test]
    async fn compaction_keeps_signed_answer_but_budgets_and_returns_only_its_text() {
        let pool = crate::test_support::pool().await;
        let agent = crate::test_support::agent(&pool, "recent").await;
        let (events, _) = EventBus::channel(8);
        let row = signed_answer("signature");
        db::append_history_message(&pool, &agent.id, &row, None, None)
            .await
            .unwrap();
        let client = Client::builder()
            .with_service_target_resolver(genai::resolver::ServiceTargetResolver::from_resolver_fn(
                |_| panic!("a fitting projection needs no summarizer"),
            ))
            .build()
            .unwrap();
        let history = compact_history(
            &pool,
            &agent.id,
            "anthropic::claude-opus-4-8",
            &client,
            &events,
            count_tokens("answer"),
            &Default::default(),
            None,
            None,
        )
        .await
        .unwrap();
        assert_eq!(history.len(), 2);
        assert_eq!(history[1].content.first_text(), Some("answer"));
        assert_eq!(count_history_tokens(&history[1..]), count_tokens("answer"));
        let stored = db::get_history_messages(&pool, &agent.id).await.unwrap();
        assert_eq!(
            serde_json::to_value(&stored[1]).unwrap(),
            serde_json::to_value(row).unwrap()
        );
    }

    #[tokio::test]
    async fn truncation_does_not_drop_a_tail_for_thinking_invalidated_by_the_cut() {
        let pool = crate::test_support::pool().await;
        let agent = crate::test_support::agent(&pool, "truncate").await;
        let (events, _) = EventBus::channel(8);
        for row in [
            ChatMessage::user("earlier ".repeat(100)),
            signed_answer("signature"),
        ] {
            db::append_history_message(&pool, &agent.id, &row, None, None)
                .await
                .unwrap();
        }
        assert_eq!(
            force_truncate_to_budget(&pool, &agent.id, 50, &events)
                .await
                .unwrap(),
            1
        );
        assert_eq!(
            force_truncate_to_budget(&pool, &agent.id, 50, &events)
                .await
                .unwrap(),
            0
        );
        let stored = db::get_history_messages(&pool, &agent.id).await.unwrap();
        assert_eq!(stored[1].content.first_text(), Some("answer"));
        assert!(stored[1].content.contains_reasoning_content());
    }

    #[tokio::test]
    async fn anthropic_summary_caches_system_and_history() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let pool = crate::test_support::pool().await;
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/messages"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id":"summary", "type":"message", "role":"assistant", "model":"claude-opus-4-8",
                "content":[{"type":"text", "text":"Earlier work retained: complete summary."}],
                "stop_reason":"end_turn", "usage":{"input_tokens":1,"output_tokens":1}
            })))
            .mount(&server)
            .await;
        let url = format!("{}/messages", server.uri());
        let client = Client::builder()
            .with_service_target_resolver(genai::resolver::ServiceTargetResolver::from_resolver_fn(
                move |mut target: genai::ServiceTarget| {
                    target.auth = genai::resolver::AuthData::RequestOverride {
                        url: url.clone(),
                        headers: genai::Headers::from((
                            "x-api-key".to_string(),
                            "fake".to_string(),
                        )),
                    };
                    Ok(target)
                },
            ))
            .build()
            .unwrap();
        let (events, _) = EventBus::channel(64);
        let archive = tempfile::tempdir().unwrap();
        let agent = crate::test_support::agent(&pool, "BYOK summary").await;
        for _ in 0..8 {
            db::append_history_message(
                &pool,
                &agent.id,
                &ChatMessage::user("Earlier durable work and pending tasks. ".repeat(30)),
                None,
                None,
            )
            .await
            .unwrap();
        }
        let (_sender, mut interrupt) = watch::channel(None);
        compact_history_with_reconciliation(
            &pool,
            &agent.id,
            "anthropic::claude-opus-4-8",
            &client,
            &events,
            &TokenRatio::default(),
            50,
            Some(20_000),
            Some(ingress::Archive::Workspace(archive.path())),
            &genai::chat::ChatOptions::default(),
            None,
            Some(&mut interrupt),
            None,
            &mut crate::executor::llm_retry::RetryState::default(),
        )
        .await
        .unwrap();
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1);
        let request: serde_json::Value = serde_json::from_slice(&requests[0].body).unwrap();
        let system = request["system"].as_array().unwrap().last().unwrap();
        assert_eq!(system["cache_control"]["type"], "ephemeral");
        let content = request["messages"][0]["content"].as_array().unwrap();
        assert_eq!(
            content.last().unwrap()["cache_control"]["type"],
            "ephemeral"
        );
    }

    #[test]
    fn borrowed_render_and_single_pass_accounting_preserve_all_part_weights() {
        use genai::chat::{ToolCall, ToolResponse};
        let native = ChatMessage::assistant(MessageContent::from_parts(vec![
            ContentPart::Text("".into()),
            ContentPart::ReasoningContent("世界\nreasoning".into()),
            ContentPart::ThoughtSignature("opaque-signature".into()),
            ContentPart::from_custom(serde_json::json!({"type":"opaque", "data":"secret"}), None),
            ContentPart::ToolCall(ToolCall {
                call_id: "call".into(),
                fn_name: "lookup".into(),
                fn_arguments: serde_json::json!({"q":"é"}),
                thought_signatures: None,
            }),
            ContentPart::Binary(genai::chat::Binary::from_base64(
                "image/png",
                "iVBORw0KGgo=",
                Some("é.png".into()),
            )),
        ]));
        let response = ChatMessage::tool(vec![ToolResponse::new("call", "done")]);
        assert_eq!(
            message_to_text(&native),
            "\n世界\nreasoning\ntool_call: lookup {\"q\":\"é\"}\n[File: é.png (image/png)]"
        );
        let messages = vec![
            ChatMessage::system("policy"),
            native.clone(),
            response.clone(),
            ChatMessage::user("next"),
        ];
        let tools = vec![genai::chat::Tool::new("lookup")
            .with_description("a schema")
            .with_schema(serde_json::json!({"type":"object"}))];
        let accounting = ingress::tally(
            messages.iter().map(Cost::of),
            &ingress::RequestTools::new(tools.clone()).unwrap(),
        );
        assert_eq!(accounting.history_tokens, count_history_tokens(&messages));
        assert_eq!(
            accounting.tool_schema_tokens,
            count_tools_def_tokens(&tools)
        );
        assert_eq!(
            accounting.native_tool_tokens,
            count_history_tokens(&[native, response])
        );
        assert_eq!(
            accounting.total_tokens(),
            count_history_tokens(&messages) + count_tools_def_tokens(&tools)
        );
    }

    #[test]
    fn memoized_token_counts_equal_recounts_past_capacity() {
        let texts = [
            "",
            " ",
            "world",
            "hello world",
            "hello  world\n",
            "世界 é",
            "<|endoftext|> <|fim_prefix|>",
        ];
        let memo = TokenMemo::new(3);
        // Each stride revisits texts while others evict them.
        for stride in 1..texts.len() {
            for step in 0..3 * texts.len() {
                let text = texts[step * stride % texts.len()];
                for lookup in ["miss or hit", "hit"] {
                    assert_eq!(memo.count(text), count_tokens(text), "{text:?} {lookup}");
                }
                assert!(memo.lock().len() <= 3);
            }
        }
        memo.count("world");
        memo.lock().values_mut().for_each(|tokens| *tokens = 1_000);
        assert_eq!(memo.count("world"), 1_000, "a kept count is reused");
    }

    #[test]
    fn message_token_counts_equal_raw_recounts_of_their_texts() {
        use genai::chat::ToolCall;
        let long = "words of \"雪\"\n".repeat(5_000);
        let custom = serde_json::json!({"type":"opaque", "data":"secret"});
        let call = ToolCall {
            call_id: "call".into(),
            fn_name: "recount".into(),
            fn_arguments: serde_json::json!({"q":"é"}),
            thought_signatures: None,
        };
        let parts = vec![
            ContentPart::ReasoningContent("because".into()),
            ContentPart::Text("answer".into()),
            ContentPart::ThoughtSignature("opaque-signature".into()),
            ContentPart::from_custom(custom.clone(), None),
        ];
        for (message, texts) in [
            (ChatMessage::user(long.as_str()), vec![long]),
            (
                ChatMessage::from(vec![call]),
                vec!["tool_call: recount {\"q\":\"é\"}".into()],
            ),
            (
                ChatMessage::assistant(MessageContent::from_parts(parts)),
                vec![
                    "because\nanswer".into(),
                    "opaque-signature".into(),
                    custom.to_string(),
                ],
            ),
        ] {
            let recount: usize = texts.iter().map(|text| count_tokens(text)).sum();
            for lookup in ["miss", "hit"] {
                let tokens = count_history_tokens(std::slice::from_ref(&message));
                assert_eq!(tokens, recount, "{lookup}: {:.40}", texts[0]);
            }
        }
    }

    /// The clock stands still, so no lease ends before the test says so.
    #[tokio::test(start_paused = true)]
    async fn only_long_uncounted_histories_wait_for_a_slot() {
        type Turn = [tokio::task::JoinHandle<()>; 2];
        let turn = |history: Vec<ChatMessage>| -> Turn {
            let again = history.clone();
            [
                tokio::spawn(async { drop(count_history_tokens_reaching(history, 0).await) }),
                tokio::spawn(async { drop(Transcript::new(again).await) }),
            ]
        };
        /// How many measurements of `turn` finish within some real time.
        async fn finished(turn: &Turn, within: Duration) -> usize {
            let done = || turn.iter().filter(|task| task.is_finished()).count();
            let started = std::time::Instant::now();
            while started.elapsed() < within && done() < turn.len() {
                std::thread::sleep(Duration::from_millis(1));
                tokio::task::yield_now().await;
            }
            done()
        }
        let long = |name: &str| vec![ChatMessage::user(format!("{name} ").repeat(BRIEF / 4))];
        let ages = Duration::from_secs(30);

        let gate = Arc::new(tokio::sync::RwLock::new(()));
        let shut = gate.write().await;
        let (holding, mut held) = tokio::sync::mpsc::unbounded_channel();
        let cores = std::thread::available_parallelism().unwrap().get();
        for n in 0..cores.div_ceil(2) {
            let history = Arc::new(long(&format!("holder-{n}")));
            let (gate, holding) = (gate.clone(), holding.clone());
            tokio::spawn(async move {
                let hold = move |_: &[ChatMessage]| {
                    holding.send(()).unwrap();
                    drop(gate.blocking_read());
                };
                measured(&history, hold).await
            });
            held.recv().await.unwrap();
        }

        let counted = long("counted");
        count_history_tokens(&counted);
        assert_eq!(finished(&turn(counted), ages).await, 2);
        let brief = vec![ChatMessage::user("brief")];
        assert_eq!(finished(&turn(brief), ages).await, 2);
        let late = turn(long("late"));
        assert_eq!(finished(&late, Duration::from_millis(200)).await, 0);
        tokio::time::advance(LEASE).await;
        assert_eq!(finished(&late, ages).await, 2);
        drop(shut);
    }

    #[test]
    fn a_compaction_names_each_file_once_with_its_path() {
        let note = |path: Option<&str>| MediaNote {
            sent_to: Some("model".into()),
            path: path.map(Into::into),
            ..Default::default()
        };
        let file = |name: &str, path| {
            let binary = Binary::from_base64("image/png", "aGk=", Some(name.into()));
            let label = crate::prefix::media::label(Some(name), "image/png");
            crate::prefix::media::row_parts(binary, label, &note(path))
        };
        let parts = [file("a.png", Some("/up/a.png")), file("b.png", None)].concat();
        let row = ChatMessage::user(MessageContent::from_parts(parts));
        let at = "a.png (image/png) at /up/a.png";
        assert_eq!(
            message_to_text(&row),
            format!("[File: {at}]\n[File: b.png (image/png)]")
        );
        let source = ingress::compaction_source(std::slice::from_ref(&row)).unwrap();
        assert!(source.contains(&format!("text archive: {at}]")), "{source}");
        assert_eq!(source.matches("image/png").count(), 2, "{source}");

        let call = genai::chat::ToolCall {
            call_id: "call".into(),
            fn_name: "look".into(),
            fn_arguments: serde_json::json!({}),
            thought_signatures: None,
        };
        let [_, image] = file("a.png", Some("/up/a.png"));
        let parts = vec![ContentPart::ToolCall(call), image];
        let rows = [ChatMessage::assistant(MessageContent::from_parts(parts))];
        let text = message_to_text(&working_history::prepare(&rows, 1_000, false).messages[0]);
        assert!(text.contains(&format!("tool file: {at}; body")), "{text}");

        let mut rows = [row, ChatMessage::assistant("seen")];
        drop_old_media(&mut rows, &Blobs::default(), 0);
        let mut stored = serde_json::json!(rows[0]);
        let text = "Saturn did not send this file again after a compaction";
        assert_eq!(
            stored["content"],
            serde_json::json!([
                {"Text": format!("[File: {at} — {text}; open it if you need it]")},
                {"Text": format!("[File: b.png (image/png) at b.png — {text}]")},
            ])
        );
        crate::prefix::media::show_by_name(&mut stored);
        assert_eq!(
            stored["content"],
            serde_json::json!([
                {"Text": "[File: a.png (image/png)]"},
                {"Text": "[File: b.png (image/png)]"},
            ])
        );
    }

    #[test]
    fn only_answered_media_is_dropped_and_the_oldest_first() {
        // Weighs `size` thousand tokens and a half.
        let sound = |size: usize| {
            use base64::Engine as _;
            let bytes = vec![7; (size * 1_000 + 500) * 500];
            let bytes = base64::prelude::BASE64_STANDARD.encode(bytes);
            let sound = ContentPart::from_binary_base64("audio/wav", bytes, None);
            ChatMessage::user(sound)
        };
        let rows = [
            sound(1),
            sound(2),
            ChatMessage::assistant("heard"),
            sound(3),
            ChatMessage::assistant("heard"),
            sound(4),
            ChatMessage::user("and this?"),
        ];
        for (room, kept, left) in [
            (0, 0, [5].as_slice()),
            (3_499, 2_500, &[1, 5]),
            (3_500, 3_500, &[3, 5]),
            (6_000, 6_000, &[1, 3, 5]),
            (100_000, 7_500, &[0, 1, 3, 5]),
        ] {
            let mut rows = rows.to_vec();
            assert_eq!(drop_old_media(&mut rows, &Blobs::default(), room), kept);
            let holds = |at: &usize| !rows[*at].content.binaries().is_empty();
            let held: Vec<usize> = (0..rows.len()).filter(holds).collect();
            assert_eq!(held, left, "{room}");
        }
        // Together they are over 12 MB.
        let mut large = [sound(10), sound(10), ChatMessage::assistant("heard")];
        let kept = drop_old_media(&mut large, &Blobs::default(), usize::MAX / 2);
        assert_eq!(kept, 10_500);
        let mut many: Vec<_> = (0..30).map(|_| sound(0)).collect();
        many.push(ChatMessage::assistant("heard"));
        drop_old_media(&mut many, &Blobs::default(), usize::MAX / 2);
        assert_eq!(Blobs::default().weigh(&many).parts, Weight::MAX_PARTS / 2);
    }

    /// `message_to_text` also renders the summarizer prompt.
    #[test]
    fn opaque_protocol_state_counts_but_never_reaches_summary_text() {
        let blob = "opaque-sentinel ".repeat(200);
        for (opaque, why) in [
            (ContentPart::ThoughtSignature(blob.clone()), "signature"),
            (
                ContentPart::from_custom(
                    serde_json::json!({"type":"redacted_thinking", "data": blob}),
                    None,
                ),
                "redacted thinking",
            ),
        ] {
            let message = ChatMessage::assistant(MessageContent::from_parts(vec![
                ContentPart::Text("answer".into()),
                opaque,
            ]));
            assert_eq!(message_to_text(&message), "answer", "{why}");
            assert!(
                count_history_tokens(&[message]) > count_tokens("answer") + 100,
                "{why} weight must reach the compaction trigger"
            );
        }
    }
}
