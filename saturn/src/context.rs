//! Auto-compacts agent history once it exceeds a configured token threshold.

pub mod calibration;
pub(crate) mod ingress;
mod working_history;

use crate::config::ContextConfig;
use crate::db;
use crate::events::{self, SystemEvent};
use crate::executor::llm_retry::{retry_operation, RetryError, RetryScope};
use crate::util::truncate;
use genai::chat::{ChatMessage, ChatRequest, ChatRole};
use genai::Client;
use sqlx::SqlitePool;
use tokio::sync::{broadcast, watch};
use tracing::{debug, info, warn};

use crate::interrupt::InterruptCause;

/// Whether the summarizer must stream. The ChatGPT subscription backend —
/// the only thing Saturn points the Responses wire protocol at — rejects
/// `stream: false` outright, so a buffered summarizer breaks compaction for
/// every agent on it. Streaming any other Responses provider is harmless:
/// agent turns already stream, so one that cannot is unusable regardless.
pub fn requires_streaming(model: &str) -> bool {
    model.starts_with("openai_resp::")
}

/// Run the summarizer as a stream and return its text.
/// `chat_options` is the caller's, with capture bolted on — it carries the
/// output reservation, and dropping it would let the summary truncate at the
/// provider's own default cap. The stop reason rides back out so the refusal
/// and truncation checks apply to a streamed summary too.
async fn stream_summary(
    client: &Client,
    model: &str,
    chat_req: ChatRequest,
    chat_options: &genai::chat::ChatOptions,
) -> Result<(Option<String>, Option<genai::chat::StopReason>), genai::Error> {
    use genai::chat::ChatStreamEvent;
    use tokio_stream::StreamExt as _;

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
static TOKENIZER: std::sync::LazyLock<tiktoken_rs::CoreBPE> = std::sync::LazyLock::new(|| {
    tiktoken_rs::cl100k_base().expect("Failed to load cl100k_base tokenizer")
});

/// Count tokens in `text` using cl100k_base encoding.
pub fn count_tokens(text: &str) -> usize {
    TOKENIZER.encode_with_special_tokens(text).len()
}

/// Extract text content from a ChatMessage for token counting.
fn message_to_text(msg: &ChatMessage) -> String {
    use genai::chat::ContentPart;

    use std::borrow::Cow;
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
            ContentPart::Binary(binary) => Some(Cow::Owned(format!(
                "[File: {} ({})]",
                binary.name.as_deref().unwrap_or("unnamed"),
                binary.content_type
            ))),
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

/// Opaque protocol state counts toward context but never enters summary text.
fn opaque_tokens(msg: &ChatMessage) -> usize {
    use genai::chat::ContentPart;

    msg.content
        .parts()
        .iter()
        .filter_map(|part| match part {
            ContentPart::ThoughtSignature(sig) => Some(count_tokens(sig)),
            ContentPart::Custom(custom) => Some(count_tokens(&custom.data.to_string())),
            _ => None,
        })
        .sum()
}

/// Count total tokens across a slice of ChatMessages.
pub fn count_history_tokens(messages: &[ChatMessage]) -> usize {
    messages.iter().map(message_tokens).sum()
}

fn message_tokens(message: &ChatMessage) -> usize {
    count_tokens(&message_to_text(message)) + opaque_tokens(message)
}

/// One pass over the immutable final provider request. Native tool messages
/// are a subset of history, not an additional budget charge.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct RequestAccounting {
    pub history_tokens: usize,
    pub tool_schema_tokens: usize,
    pub native_tool_tokens: usize,
}

impl RequestAccounting {
    pub fn total_tokens(&self) -> usize {
        self.history_tokens + self.tool_schema_tokens
    }
}

pub(crate) fn request_accounting(
    messages: &[ChatMessage],
    tools: &[genai::chat::Tool],
) -> RequestAccounting {
    let mut accounting = RequestAccounting {
        history_tokens: 0,
        tool_schema_tokens: count_tools_def_tokens(tools),
        native_tool_tokens: 0,
    };
    for message in messages {
        let tokens = message_tokens(message);
        accounting.history_tokens += tokens;
        if message.content.parts().iter().any(|part| {
            matches!(
                part,
                genai::chat::ContentPart::ToolCall(_) | genai::chat::ContentPart::ToolResponse(_)
            )
        }) {
            accounting.native_tool_tokens += tokens;
        }
    }
    accounting
}

/// Tokens contributed by tool definitions (name+description+JSON schema).
/// Used by the mid-turn compaction guard — ~25 tools can add 5-15K tokens.
pub fn count_tools_def_tokens(tools: &[genai::chat::Tool]) -> usize {
    tools
        .iter()
        .map(|t| {
            let json_str = serde_json::to_string(t).unwrap_or_default();
            count_tokens(&json_str)
        })
        .sum()
}

/// Returns `Some(token_count)` if history exceeds the threshold, else `None`.
/// Use `get_history_with_token_count` instead to avoid a double load.
pub async fn needs_compaction(
    pool: &SqlitePool,
    agent_id: &str,
    config: &ContextConfig,
) -> Result<Option<usize>, sqlx::Error> {
    let history = db::get_history_messages(pool, agent_id).await?;
    let token_count = count_history_tokens(&history);
    if token_count >= config.compact_threshold {
        Ok(Some(token_count))
    } else {
        Ok(None)
    }
}

/// Loads history and token count together; avoids two separate calls.
pub async fn get_history_with_token_count(
    pool: &SqlitePool,
    agent_id: &str,
) -> Result<(Vec<ChatMessage>, usize), sqlx::Error> {
    let history = db::get_history_messages(pool, agent_id).await?;
    let token_count = count_history_tokens(&history);
    Ok((history, token_count))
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

/// Summarizer prompt; `tail_preview` (~200 chars of the verbatim tail) lets
/// the summarizer avoid restating content the agent will see verbatim.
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

/// Compact an authoritative history snapshot and commit only if its revision
/// is still current; forks with inherited rows always whole-replace.
///
/// `chat_options` must be the same provider options the turn itself uses —
/// the classifier models decline without their refusal fallback, and the
/// output reservation counts against the context window.
///
/// Emits only the terminal half of the event pair: production callers go
/// through `ExecutorContext::compact`, which owns `compaction_started`.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn compact_history_with_reconciliation(
    pool: &SqlitePool,
    agent_id: &str,
    model: &str,
    client: &Client,
    events: &broadcast::Sender<SystemEvent>,
    tail_tokens: usize,
    input_budget: Option<usize>,
    archive: Option<ingress::Archive<'_>>,
    chat_options: &genai::chat::ChatOptions,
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
    let snapshot = retry_operation(pool, events, agent_id, retry, interrupt_rx, scope, || {
        db::get_history_snapshot(pool, agent_id)
    })
    .await?
    .ok_or(CompactionError::AgentMissing)?;
    let mut bounded_history = snapshot.messages.clone();
    bounded_history = reference_history_with_retry(
        pool,
        events,
        agent_id,
        &bounded_history,
        archive,
        retry,
        interrupt_rx,
        scope,
    )
    .await?;
    let aggregate_projected = ingress::bound_messages(
        &mut bounded_history,
        input_budget.unwrap_or(200_000),
        archive,
    )?;
    let history = bounded_history.as_slice();
    let token_count = count_history_tokens(history);
    let is_fork = snapshot.revision.has_inherited_history();
    if history.is_empty() {
        emit_attempt_finished(events, agent_id);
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
    // A pre-tokenizer aggregate projection has different row indices from
    // the authoritative revision. Summarize the whole projected view and use
    // the existing revision-checked whole replacement, never a fake tail seq.
    let working = working_history::prepare(
        history,
        if aggregate_projected { 0 } else { tail_tokens },
        is_fork,
    );
    let split = working.split;
    let pretail = working.summary.as_slice();
    let pretail_texts: Vec<String> = pretail.iter().map(message_to_text).collect();
    let pretail_tokens = count_history_tokens(pretail);
    let projected_tokens = working.projected_tokens;
    let retained_tail_tokens = count_history_tokens(&working.messages[split..]);
    let retained_tool_tokens: usize = working.messages[split..]
        .iter()
        .zip(&history[split..])
        .filter(|(_, source)| {
            source.content.parts().iter().any(|p| {
                matches!(
                    p,
                    genai::chat::ContentPart::ToolCall(_)
                        | genai::chat::ContentPart::ToolResponse(_)
                )
            })
        })
        .map(|(message, _)| count_history_tokens(std::slice::from_ref(message)))
        .sum();

    info!(
        agent_id = %agent_id,
        tokens = token_count,
        messages = history.len(),
        pretail_messages = pretail.len(),
        pretail_tokens,
        tail_messages = history.len() - split,
        tail_budget_tokens = tail_tokens,
        projected_tokens,
        projected_tool_tokens = working.tool_tokens,
        retained_tail_tokens,
        retained_tool_tokens,
        boundary_tokens = working.boundary_tokens,
        is_fork,
        split,
        "Starting history compaction"
    );

    for (i, msg) in pretail.iter().enumerate() {
        debug!(
            agent_id = %agent_id,
            index = i,
            role = ?msg.role,
            content_preview = %truncate(&pretail_texts[i], 200),
            "Compaction pre-tail message"
        );
    }

    // Plain-text serialization so the LLM doesn't think it IS the assistant.
    let mut history_text = String::new();
    for (msg, content) in pretail.iter().zip(pretail_texts.iter()) {
        let role = match msg.role {
            ChatRole::System => "System",
            ChatRole::User => "User",
            ChatRole::Assistant => "Assistant",
            ChatRole::Tool => "Tool",
        };
        history_text.push_str(&format!("[{}]\n{}\n\n", role, content));
    }

    // Anchors the summarizer's "don't overlap with tail" instruction.
    let tail_preview = working
        .messages
        .get(split)
        .map(|m| truncate(&message_to_text(m), 200).to_string());

    let system_prompt = "You are a context compaction system. Your job is to summarize an earlier portion of a conversation while bounded recent history remains visible to the agent.";
    let full_prompt = format_compaction_prompt(&history_text, tail_preview.as_deref());
    let user_prompt = ingress::bound_text(&full_prompt, input_budget.unwrap_or(200_000), archive)?;

    let archive_reference =
        (user_prompt != full_prompt).then(|| user_prompt.lines().next().unwrap_or("").to_owned());
    let mut chat_req = ChatRequest::new(vec![
        ChatMessage::system(system_prompt),
        ChatMessage::user(user_prompt.clone()),
    ]);
    let mut chat_options = chat_options.clone();
    let messages = &chat_req.messages;

    debug!(
        agent_id = %agent_id,
        history_len = history.len(),
        "Sending compaction request to LLM"
    );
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
    ingress::check_request(messages, &[], input_budget.unwrap_or(200_000))?;
    let mut summary_text = retry_operation(
        pool, events, agent_id, retry, interrupt_rx, scope,
        || async {
            let (summary, stop_reason) = if pretail.is_empty() {
                (Some("Recent working history retained. tool#/result# are historical records; output bodies omitted; never replay automatically.".to_string()), None)
            } else if requires_streaming(model) {
                stream_summary(client, model, chat_req.clone(), &chat_options).await?
            } else {
                let response = client.exec_chat(model, chat_req.clone(), Some(&chat_options)).await?;
                (response.first_text().map(str::to_string), response.stop_reason)
            };
            if crate::executor::is_refusal_stop(stop_reason.as_ref()) {
                return Err(CompactionError::Refusal { model: model.to_string() });
            }
            if stop_reason.as_ref().is_some_and(genai::chat::StopReason::is_max_tokens) {
                return Err(CompactionError::Truncated { reserved: chat_options.max_tokens });
            }
            summary.filter(|text| !text.trim().is_empty()).ok_or(CompactionError::NoSummary)
        },
    ).await?;

    summary_text = ingress::bound_text(&summary_text, input_budget.unwrap_or(200_000), archive)?;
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

    let _finalization = match interrupt_map {
        Some(map) => crate::interrupt::lock_finalization(map, agent_id).await,
        None => None,
    };
    if let Some(cause) = scope.interrupt(*interrupt_rx.borrow()) {
        return Err(CompactionError::Interrupted { cause });
    }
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
    let preserved_appends = db::commit_history_compaction_with_tail(
        pool,
        &snapshot.revision,
        &summary_message,
        mode,
        &working.messages[split..],
    )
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
    drop(_finalization);
    let mut new_history =
        retry_operation(pool, events, agent_id, retry, interrupt_rx, scope, || {
            db::get_history_snapshot(pool, agent_id)
        })
        .await?
        .ok_or(CompactionError::AgentMissing)?
        .messages;
    new_history = reference_history_with_retry(
        pool,
        events,
        agent_id,
        &new_history,
        archive,
        retry,
        interrupt_rx,
        scope,
    )
    .await?;
    ingress::bound_messages(&mut new_history, input_budget.unwrap_or(200_000), archive)?;

    info!(
        agent_id = %agent_id,
        raw_history_tokens = token_count,
        summarized_input_tokens = pretail_tokens,
        summarizer_request_tokens,
        retained_tail_tokens,
        retained_tool_tokens,
        tail_budget_tokens = tail_tokens,
        summary_tokens = count_history_tokens(std::slice::from_ref(&summary_message)),
        summary_kind = if pretail.is_empty() { "projection_marker" } else { "llm_summary" },
        reloaded_history_tokens = count_history_tokens(&new_history),
        preserved_appends,
        "Compaction token accounting"
    );
    events::emit(
        events,
        SystemEvent::CompactionCompleted {
            agent_id: agent_id.to_string(),
            summary_len: summary_text.len(),
        },
    );

    Ok((new_history, preserved_appends))
}

/// Clone the working view so a failed read/projection never leaves a partial edit.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn reference_history_with_retry(
    pool: &SqlitePool,
    events: &broadcast::Sender<SystemEvent>,
    agent_id: &str,
    messages: &[ChatMessage],
    archive: Option<ingress::Archive<'_>>,
    retry: &mut crate::executor::llm_retry::RetryState,
    interrupt_rx: &mut watch::Receiver<Option<InterruptCause>>,
    scope: RetryScope,
) -> Result<Vec<ChatMessage>, RetryError<CompactionError>> {
    retry_operation(pool, events, agent_id, retry, interrupt_rx, scope, || {
        let mut projected = messages.to_vec();
        async move {
            ingress::reference_automatic_history(pool, agent_id, &mut projected, archive).await?;
            Ok::<_, CompactionError>(projected)
        }
    })
    .await
}

/// Compact history, hiding append-only reconciliation metadata from direct callers.
/// Direct callers must explicitly supply an authorized archive workspace when
/// oversized input needs preservation. Filesystem access still enters the worker domain.
#[allow(clippy::too_many_arguments)]
pub async fn compact_history_in_workspace(
    pool: &SqlitePool,
    agent_id: &str,
    model: &str,
    client: &Client,
    events: &broadcast::Sender<SystemEvent>,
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
        tail_tokens,
        None,
        Some(ingress::Archive::Workspace(archive_dir)),
        chat_options,
        interrupt_rx,
        interrupt_map,
        &mut crate::executor::llm_retry::RetryState::default(),
        false,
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
    events: &broadcast::Sender<SystemEvent>,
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
        tail_tokens,
        None,
        None,
        chat_options,
        interrupt_rx,
        interrupt_map,
        &mut crate::executor::llm_retry::RetryState::default(),
        false,
    )
    .await
    .map(|(history, _)| history)
}

/// Ceiling on the marker row this writes, so the truncation it performs can
/// pay for the row it adds.
const TRUNCATION_MARKER_TOKENS: usize = 32;

/// Last-resort recovery when summarization can't succeed: drop the oldest
/// rows until the remaining history plus its marker fits in `budget`.
/// Lossy by construction and never automatic — the summarizer is always
/// tried first, and this only runs when an operator retries an agent that
/// compaction already failed to rescue.
///
/// `budget` is what history alone may occupy, so the caller must have
/// already subtracted the system prompt and tool schemas from the threshold.
///
/// Returns how many rows were dropped (0 = already fits, nothing written).
pub async fn force_truncate_to_budget(
    pool: &SqlitePool,
    agent_id: &str,
    budget: usize,
    events: &broadcast::Sender<SystemEvent>,
) -> Result<usize, sqlx::Error> {
    let history = db::get_history_messages(pool, agent_id).await?;
    let counts: Vec<usize> = history
        .iter()
        .map(|m| count_tokens(&message_to_text(m)))
        .collect();
    let total: usize = counts.iter().sum();
    if total <= budget {
        return Ok(0);
    }
    let room = budget.saturating_sub(TRUNCATION_MARKER_TOKENS);

    // Drop oldest-first until the rest fits. A single row can exceed the
    // budget on its own (one huge tool result or attachment) — keeping it
    // would leave the prompt unservable and bounce the operator between halt
    // and retry forever, so it goes too and the marker stands alone.
    let mut dropped = 0usize;
    let mut remaining = total;
    while dropped < history.len() && remaining > room {
        remaining -= counts[dropped];
        dropped += 1;
    }

    // Writing a "0 dropped" marker would grow the history this exists to
    // shrink; every other case, up to and including dropping every row.
    if dropped == 0 {
        return Ok(0);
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

/// Terminal event for a compaction attempt that changed nothing. `Started`
/// and the failure event are emitted by `ExecutorContext::compact`, which is
/// the only caller that completes the pair.
fn emit_attempt_finished(events: &broadcast::Sender<SystemEvent>, agent_id: &str) {
    events::emit(
        events,
        SystemEvent::CompactionCompleted {
            agent_id: agent_id.to_string(),
            summary_len: 0,
        },
    );
}

#[derive(Debug, thiserror::Error)]
pub enum CompactionError {
    #[error("Context ingress: {0}")]
    Ingress(#[from] std::io::Error),
    #[error("Database error: {0}")]
    Database(#[from] sqlx::Error),
    #[error("LLM error: {}", crate::executor::llm_retry::error_detail(.0))]
    Llm(#[from] genai::Error),
    #[error("compaction input exceeds model budget ({tokens} tokens, {budget} available); no summary request sent")]
    SummaryInputTooLarge { tokens: usize, budget: usize },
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
    use genai::chat::{ContentPart, MessageContent};

    #[tokio::test]
    async fn oauth_compaction_keeps_native_summary_prompt_after_standalone_wire_prefix() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        db::run_migrations(&pool).await.unwrap();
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
                            "authorization".to_string(),
                            "Bearer fake".to_string(),
                        )),
                    };
                    Ok(target)
                },
            ))
            .build()
            .unwrap();
        let (events, _) = broadcast::channel(64);
        let archive = tempfile::tempdir().unwrap();
        for oauth in [true, false] {
            let agent = db::create_agent(
                &pool,
                if oauth {
                    "OAuth summary"
                } else {
                    "BYOK summary"
                },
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
                50,
                Some(20_000),
                Some(ingress::Archive::Workspace(archive.path())),
                &genai::chat::ChatOptions::default(),
                Some(&mut interrupt),
                None,
                &mut crate::executor::llm_retry::RetryState::default(),
                oauth,
            )
            .await
            .unwrap();
        }
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 2);
        let oauth: serde_json::Value = serde_json::from_slice(&requests[0].body).unwrap();
        let byok: serde_json::Value = serde_json::from_slice(&requests[1].body).unwrap();
        assert_eq!(
            oauth["system"][0],
            serde_json::json!({"type":"text", "text":crate::claude_oauth::SYSTEM_PREFIX})
        );
        assert_eq!(oauth["system"][1]["text"], byok["system"]);
        assert!(byok["system"]
            .as_str()
            .unwrap()
            .starts_with("You are a context compaction system."));
        assert!(!byok["system"]
            .as_str()
            .unwrap()
            .contains(crate::claude_oauth::SYSTEM_PREFIX));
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
        let accounting = request_accounting(&messages, &tools);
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

    fn msg_with_signature(sig: &str) -> ChatMessage {
        ChatMessage::assistant(MessageContent::from_parts(vec![
            ContentPart::Text("calling a tool".to_string()),
            ContentPart::ThoughtSignature(sig.to_string()),
        ]))
    }

    #[test]
    fn redacted_protocol_state_counts_but_never_reaches_summary_text() {
        let message = ChatMessage::assistant(MessageContent::from_parts(vec![
            ContentPart::Text("answer".into()),
            ContentPart::from_custom(
                serde_json::json!({"type":"redacted_thinking", "data":"opaque-sentinel ".repeat(200)}),
                None,
            ),
        ]));
        assert_eq!(message_to_text(&message), "answer");
        assert!(count_history_tokens(&[message]) > count_tokens("answer") + 100);
    }

    #[test]
    fn signature_blobs_count_toward_history_tokens() {
        let blob = "abcdefgh".repeat(200);
        let with_sig = msg_with_signature(&blob);
        let without = ChatMessage::assistant(MessageContent::from_parts(vec![ContentPart::Text(
            "calling a tool".to_string(),
        )]));
        assert!(
            count_history_tokens(&[with_sig]) > count_history_tokens(&[without]) + 100,
            "signature weight must reach the compaction trigger"
        );
    }

    #[test]
    fn signature_blobs_never_reach_the_summarizer_prompt() {
        // message_to_text also renders the compaction prompt.
        let rendered = message_to_text(&msg_with_signature("SIGNATURE-BLOB-SENTINEL"));
        assert!(rendered.contains("calling a tool"));
        assert!(
            !rendered.contains("SIGNATURE-BLOB-SENTINEL"),
            "signature leaked into the summarizer prompt: {rendered}"
        );
    }

    #[tokio::test]
    async fn priority_during_turn_history_projection_never_requires_truncation() {
        let pool = SqlitePool::connect_lazy("sqlite::memory:").unwrap();
        let (events, _) = broadcast::channel(1);
        let (_tx, mut rx) = watch::channel(Some(InterruptCause::PriorityMessage));
        let result = reference_history_with_retry(
            &pool,
            &events,
            "agent",
            &[],
            None,
            &mut Default::default(),
            &mut rx,
            RetryScope::Turn,
        )
        .await
        .map_err(crate::executor::ExecutorError::from);
        let error = result.unwrap_err();
        assert_eq!(crate::dispatcher::halt_message_for_error(&error), None);
        assert!(matches!(
            error,
            crate::executor::ExecutorError::Interrupted {
                cause: InterruptCause::PriorityMessage
            }
        ));
    }
}
