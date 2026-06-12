//! Context management for auto-compaction.
//!
//! Prevents agents from running out of context by summarizing history
//! when it exceeds a configured threshold.

use crate::config::ContextConfig;
use crate::db;
use crate::events::{self, SystemEvent};
use crate::util::truncate;
use genai::chat::{ChatMessage, ChatRequest, ChatRole};
use genai::Client;
use sqlx::SqlitePool;
use tokio::sync::broadcast;
use tracing::{debug, info, warn};

/// Below this pre-tail size, summarization is wasteful — skip compaction
/// and let the next threshold trip handle it.
const MIN_PRETAIL_TOKENS: usize = 4_000;

// cl100k_base is the encoding used by Claude 3.x and GPT-4 — token-count
// alignment is approximate but consistent enough for compaction-threshold
// decisions. Re-evaluate if we add Llama-tier model support.
static TOKENIZER: std::sync::LazyLock<tiktoken_rs::CoreBPE> = std::sync::LazyLock::new(|| {
    tiktoken_rs::cl100k_base().expect("Failed to load cl100k_base tokenizer")
});

/// Count tokens in a string using cl100k_base encoding (used by Claude/GPT-4).
pub fn count_tokens(text: &str) -> usize {
    TOKENIZER.encode_with_special_tokens(text).len()
}

/// Extract text content from a ChatMessage for token counting.
fn message_to_text(msg: &ChatMessage) -> String {
    use genai::chat::ContentPart;

    msg.content
        .parts()
        .iter()
        .filter_map(|part| match part {
            ContentPart::Text(t) => Some(t.clone()),
            ContentPart::ToolCall(tc) => {
                Some(format!("tool_call: {} {}", tc.fn_name, tc.fn_arguments))
            }
            ContentPart::ToolResponse(tr) => Some(format!("tool_response: {}", tr.content)),
            ContentPart::Binary(binary) => {
                let name = binary.name.as_deref().unwrap_or("unnamed");
                Some(format!("[File: {} ({})]", name, binary.content_type))
            }
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Count total tokens across a slice of ChatMessages.
pub fn count_history_tokens(messages: &[ChatMessage]) -> usize {
    messages
        .iter()
        .map(|m| count_tokens(&message_to_text(m)))
        .sum()
}

/// Approximate the tokens contributed by tool definitions in an LLM request.
/// Each tool sends `name + description + JSON schema` to the provider; we
/// JSON-serialize and tokenize. Used by the executor's mid-turn compaction
/// guard so the threshold check accounts for tool-schema overhead, not just
/// history — with ~25 tools attached this is easily 5–15K tokens.
pub fn count_tools_def_tokens(tools: &[genai::chat::Tool]) -> usize {
    tools
        .iter()
        .map(|t| {
            let json_str = serde_json::to_string(t).unwrap_or_default();
            count_tokens(&json_str)
        })
        .sum()
}

/// Check if compaction is needed based on current history size.
/// Returns `Some(token_count)` if threshold exceeded, `None` otherwise.
///
/// Note: This loads history for counting. To avoid double-loading,
/// use `get_history_with_token_count` if you also need the history.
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

/// Get history messages and their token count in a single load.
/// Use this instead of calling needs_compaction + get_history_messages separately.
pub async fn get_history_with_token_count(
    pool: &SqlitePool,
    agent_id: &str,
) -> Result<(Vec<ChatMessage>, usize), sqlx::Error> {
    let history = db::get_history_messages(pool, agent_id).await?;
    let token_count = count_history_tokens(&history);
    Ok((history, token_count))
}

/// Pick the index where the verbatim tail starts. Returns `None` when
/// compaction wouldn't be useful (history too short, tail covers everything,
/// or the pre-tail is below `MIN_PRETAIL_TOKENS`).
///
/// The boundary is walked back so it never lands on a `ChatRole::Tool` row,
/// which would leave a tool response in the tail without its preceding
/// assistant `ToolCall`. Without this, the tail would either be rejected by
/// the provider or get rewritten by `repair_orphaned_tool_calls` — neither
/// is what the user expects.
pub fn pick_tail_split(history: &[ChatMessage], tail_tokens: usize) -> Option<usize> {
    if history.len() < 2 || tail_tokens == 0 {
        return None;
    }

    // Tokenize each message exactly once; the boundary walk and the pre-tail
    // budget check both read from this cache.
    let counts: Vec<usize> = history
        .iter()
        .map(|m| count_tokens(&message_to_text(m)))
        .collect();

    let mut acc = 0usize;
    let mut idx = history.len();
    while idx > 0 {
        let i = idx - 1;
        let t = counts[i];
        if acc.saturating_add(t) >= tail_tokens {
            idx = i;
            break;
        }
        acc += t;
        idx = i;
    }

    while idx < history.len() && history[idx].role == ChatRole::Tool {
        if idx == 0 {
            return None;
        }
        idx -= 1;
    }

    if idx == 0 {
        return None;
    }

    let pretail_tokens: usize = counts[..idx].iter().sum();
    if pretail_tokens < MIN_PRETAIL_TOKENS {
        return None;
    }

    Some(idx)
}

/// What `compact_history` is going to do with the current history. Used so the
/// fork-vs-tail-preserve-vs-skip decision is testable in isolation, separate
/// from the LLM call that produces the summary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompactionStrategy {
    /// History too small to compact — caller should keep what's there.
    Skip,
    /// Summarize the entire history into one row. Used for ephemeral forks
    /// (whose inherited rows are read-only from this side) and as the
    /// fallback when there's no useful tail to preserve (`tail_tokens=0`
    /// disables tail-preservation, or pre-tail is below the floor).
    WholeReplace,
    /// Summarize `history[..split]` and keep `history[split..]` verbatim.
    PrefixKeepTail { split: usize },
}

/// Decide what compaction will do, given current history and config. Pure
/// function — no DB or LLM calls — so the decision logic is unit-testable.
pub fn pick_compaction_strategy(
    history: &[ChatMessage],
    tail_tokens: usize,
    is_fork: bool,
) -> CompactionStrategy {
    if history.is_empty() {
        return CompactionStrategy::Skip;
    }
    if is_fork {
        return CompactionStrategy::WholeReplace;
    }
    match pick_tail_split(history, tail_tokens) {
        Some(split) => CompactionStrategy::PrefixKeepTail { split },
        None => CompactionStrategy::WholeReplace,
    }
}

/// Build the summary message stored at the head of the agent's history after
/// compaction. The `pretail_tokens` count must reflect ONLY the portion being
/// summarized (not the verbatim tail) — otherwise the banner lies to anyone
/// inspecting the agent's history about how much was actually compressed.
pub fn format_summary_message(pretail_tokens: usize, summary_text: &str) -> ChatMessage {
    // Stored as assistant role so the LLM's continuity story stays coherent
    // ("this is prior assistant output"). The bracketed prefix disambiguates
    // if a downstream agent tries to quote it back.
    ChatMessage::assistant(format!(
        "[COMPACTED HISTORY - {} tokens compressed to summary]\n\n{}",
        pretail_tokens, summary_text
    ))
}

/// Build the user-side prompt sent to the summarizer LLM. When a verbatim
/// tail will follow the summary, `tail_preview` carries the first ~200 chars
/// of the tail so the summarizer can reason about overlap (without it, the
/// "don't restate the last few turns" instruction is unverifiable).
fn format_compaction_prompt(history_text: &str, tail_preview: Option<&str>) -> String {
    let tail_note = match tail_preview {
        Some(preview) => format!(
            "The summary you produce will be FOLLOWED by the most recent messages of the \
             conversation, which the agent will read verbatim. Do not restate content \
             that overlaps with the verbatim tail. Focus on durable context the agent \
             will need to recall but won't see in the tail.\n\n\
             The verbatim tail begins with:\n```\n{}\n```",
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

/// Compact agent history by summarizing the prefix and keeping a verbatim
/// tail of `tail_tokens` worth of the most recent messages.
///
/// For ephemeral forks the tail-preserving path is skipped — forks fall back
/// to whole-history replacement because their inherited rows live under a
/// different `agent_id` and can't be touched from here. (Forks are short-lived
/// one-turn agents and rarely hit compaction in practice.)
///
/// Pass `preloaded = Some((history, token_count))` when the caller already
/// loaded history to skip a redundant DB read. Pass `None` to load fresh.
pub async fn compact_history(
    pool: &SqlitePool,
    agent_id: &str,
    model: &str,
    client: &Client,
    events: &broadcast::Sender<SystemEvent>,
    tail_tokens: usize,
    preloaded: Option<(&[ChatMessage], usize)>,
) -> Result<Vec<ChatMessage>, CompactionError> {
    // Normalize input: load fresh from DB if caller didn't pre-load.
    // `loaded_storage` keeps the fresh-load case alive through the function
    // body so `history` can borrow uniformly from either source.
    let loaded_storage: Vec<ChatMessage>;
    let (history, token_count, history_texts): (&[ChatMessage], usize, Vec<String>) =
        match preloaded {
            Some((preloaded_history, preloaded_count)) => {
                // Derive `message_to_text` once for debug logging + prompt
                // assembly below — without this, a 300-msg history derives
                // 600 strings.
                let texts: Vec<String> = preloaded_history.iter().map(message_to_text).collect();
                (preloaded_history, preloaded_count, texts)
            }
            None => {
                // Load full history (timestamps are embedded in user messages)
                loaded_storage = db::get_history_messages(pool, agent_id).await?;
                let texts: Vec<String> = loaded_storage.iter().map(message_to_text).collect();
                let count: usize = texts.iter().map(|t| count_tokens(t)).sum();
                (loaded_storage.as_slice(), count, texts)
            }
        };

    if history.is_empty() {
        warn!(agent_id = %agent_id, "No history to compact");
        return Ok(Vec::new());
    }

    // Forks inherit their parent's rows as read-only and only own a small
    // trailing slice — they need the whole-replace path because the tail
    // index can't be mapped across the inherited/own boundary.
    let agent = db::get_agent(pool, agent_id)
        .await?
        .ok_or(CompactionError::AgentMissing)?;
    let is_fork = agent.ephemeral_parent_id.is_some();

    let strategy = pick_compaction_strategy(history, tail_tokens, is_fork);
    let split = match strategy {
        CompactionStrategy::Skip => {
            warn!(agent_id = %agent_id, "Compaction skipped: history empty");
            return Ok(Vec::new());
        }
        CompactionStrategy::WholeReplace => history.len(),
        CompactionStrategy::PrefixKeepTail { split } => split,
    };

    let pretail: &[ChatMessage] = &history[..split];
    let pretail_texts: &[String] = &history_texts[..split];
    let pretail_tokens: usize = pretail_texts.iter().map(|t| count_tokens(t)).sum();

    info!(
        agent_id = %agent_id,
        tokens = token_count,
        messages = history.len(),
        pretail_messages = pretail.len(),
        pretail_tokens,
        tail_messages = history.len() - pretail.len(),
        is_fork,
        ?strategy,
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

    // Serialize the pre-tail into plain text so the LLM doesn't think it IS
    // the assistant. Tool calls/responses are flattened by `message_to_text`.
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

    // Tail preview anchors the summarizer's "don't overlap with tail"
    // instruction in something concrete. Only meaningful for PrefixKeepTail.
    let tail_preview: Option<String> = match strategy {
        CompactionStrategy::PrefixKeepTail { .. } => history_texts
            .get(split)
            .map(|t| truncate(t, 200).to_string()),
        _ => None,
    };

    let system_prompt = "You are a context compaction system. Your job is to summarize an earlier portion of a conversation while the most recent messages remain visible to the agent verbatim.";
    let user_prompt = format_compaction_prompt(&history_text, tail_preview.as_deref());

    let messages = vec![
        ChatMessage::system(system_prompt),
        ChatMessage::user(user_prompt.clone()),
    ];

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

    let chat_req = ChatRequest::new(messages);
    let response = client.exec_chat(model, chat_req, None).await?;

    debug!(
        agent_id = %agent_id,
        response = ?response,
        "Raw compaction response"
    );
    debug!(
        agent_id = %agent_id,
        has_text = response.first_text().is_some(),
        tool_calls_count = response.tool_calls().len(),
        "Compaction LLM response received"
    );

    let summary_text = response.first_text().ok_or_else(|| {
        warn!(
            agent_id = %agent_id,
            tool_calls_count = response.tool_calls().len(),
            "Compaction failed: LLM returned no text summary"
        );
        CompactionError::NoSummary
    })?;

    info!(
        agent_id = %agent_id,
        summary_len = summary_text.len(),
        "Compaction complete"
    );

    let summary_message = format_summary_message(pretail_tokens, summary_text);

    let new_history: Vec<ChatMessage> = match strategy {
        CompactionStrategy::Skip => unreachable!("Skip returned above"),
        CompactionStrategy::WholeReplace => {
            db::replace_history_with_summary(pool, agent_id, &summary_message).await?;
            vec![summary_message.clone()]
        }
        CompactionStrategy::PrefixKeepTail { split } => {
            // Translate the in-memory split index to a DB rowid. The two views
            // must align row-for-row for persistent agents — a mismatch means
            // history changed under us (concurrent write, or fork misclassified).
            // Bail rather than silently destroy the tail with a whole-replace
            // fallback.
            let own_rowids = db::get_own_history_rowids(pool, agent_id).await?;
            if own_rowids.len() != history.len() {
                warn!(
                    agent_id = %agent_id,
                    rowid_count = own_rowids.len(),
                    history_len = history.len(),
                    "Rowid count mismatched in-memory history; refusing to compact"
                );
                return Err(CompactionError::HistoryMismatch {
                    rowid_count: own_rowids.len(),
                    history_len: history.len(),
                });
            }
            let tail_start_rowid = own_rowids[split];
            db::replace_history_prefix_with_summary(
                pool,
                agent_id,
                &summary_message,
                tail_start_rowid,
            )
            .await?;
            let mut out = Vec::with_capacity(1 + history.len() - split);
            out.push(summary_message.clone());
            out.extend_from_slice(&history[split..]);
            out
        }
    };

    events::emit(
        events,
        SystemEvent::CompactionCompleted {
            agent_id: agent_id.to_string(),
            summary_len: summary_text.len(),
        },
    );

    Ok(new_history)
}

#[derive(Debug, thiserror::Error)]
pub enum CompactionError {
    #[error("Database error: {0}")]
    Database(#[from] sqlx::Error),
    #[error("LLM error: {0}")]
    Llm(#[from] genai::Error),
    #[error("LLM returned no summary")]
    NoSummary,
    #[error("Agent not found")]
    AgentMissing,
    #[error("History changed under us: {rowid_count} rows in DB vs {history_len} in memory")]
    HistoryMismatch {
        rowid_count: usize,
        history_len: usize,
    },
}
