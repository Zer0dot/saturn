use crate::db;
use crate::events::{self, SystemEvent};
use genai::chat::{
    CacheControl, ChatMessage, ChatOptions, ChatRole, ContentPart, ToolCall, ToolResponse,
};
use std::collections::HashMap;
use tokio::sync::broadcast;

use super::message_builder::{
    build_assistant_message_with_tools_and_reasoning, build_tool_results_message,
};
use super::ExecutorContext;
use crate::interrupt::InterruptCause;

/// ChatOptions for streaming: capture content, tool calls, and reasoning at
/// StreamEnd, plus the resolved reasoning effort. `effort` is the stored/global
/// value (`off`/`low`/`medium`/`high`).
///
/// `off` is provider-dialect-dependent: Moonshot's thinking-by-default models
/// (kimi) need an explicit `thinking: {"type": "disabled"}` body field — an
/// absent parameter means thinking ON. For other providers `off` leaves the
/// option unset (provider default): genai 0.6.5 sends `reasoning_effort` for
/// ANY model when the option is set, and OpenAI rejects it on non-reasoning
/// models, so a blanket `"none"` would 400 gpt-4o-class dispatches.
///
/// `supports_disable` gates the Moonshot branch on the model's capability:
/// `kimi-k2.7-code` forces thinking on and 400s on `disabled`, so `off`
/// becomes a no-op for it (best-effort — the model cannot honor it) rather
/// than an error.
pub(super) fn stream_chat_options(
    effort: &str,
    provider: Option<crate::provider_keys::ProviderName>,
    supports_disable: bool,
) -> ChatOptions {
    let opts = ChatOptions::default()
        .with_capture_content(true)
        .with_capture_tool_calls(true)
        .with_capture_reasoning_content(true);
    match crate::config::parse_reasoning_effort(effort) {
        Some(e) => opts.with_reasoning_effort(e),
        None if crate::config::reasoning_effort_is_off(effort)
            && provider == Some(crate::provider_keys::ProviderName::Moonshot)
            && supports_disable =>
        {
            opts.with_extra_body(serde_json::json!({"thinking": {"type": "disabled"}}))
        }
        None => opts,
    }
}

/// Mark a single rolling prompt-cache breakpoint on the last message so the
/// whole prefix before it (tools + system + prior history) is cached; the next
/// call reads the matching prefix and writes only the delta. One marker per
/// request keeps us well under Anthropic's 4-breakpoint limit. Empty input is
/// returned unchanged (nothing to cache). Generic: genai maps `CacheControl`
/// per provider, so no provider-specific code lives here.
pub(super) fn with_tail_cache_breakpoint(mut messages: Vec<ChatMessage>) -> Vec<ChatMessage> {
    if let Some(last) = messages.last_mut() {
        last.options = Some(CacheControl::Ephemeral.into());
    }
    messages
}

/// Per-tool-response character cap. Exists so a single chatty tool
/// (web_search returning a 200K-char Tavily blob, an MCP server dumping
/// 50 emails, etc.) can't single-handedly blow past the model max in one
/// round. Tools that already cap (bash at 50K, http_integration at 10K bytes,
/// read_file by line count) stay well below this and are unaffected.
///
/// **Sizing rationale:** at ~4 chars/token, 30K chars ≈ 7.5K tokens. With
/// `max_tokens=200K, compact_threshold=160K` (40K margin), one round of
/// up to 5 tool calls × 7.5K ≈ 37.5K tokens fits inside the margin so the
/// mid-turn guard catches it on the next iteration. Promoting this to a
/// config knob is fine if an agent legitimately needs more — keep the
/// invariant `MAX × N_typical_calls < (max_tokens - compact_threshold)`
/// intact.
const MAX_TOOL_RESPONSE_CHARS: usize = 30_000;

/// Truncate a tool-response payload that's grown larger than the per-tool
/// cap. Replaces the raw content with a small JSON envelope that preserves
/// the head of the response and tells the agent how to recover (narrow
/// query, paginate, etc.). The envelope itself is <500 bytes so the head
/// drives the resulting size.
/// Synthetic tool_result payload used when an operator-stop / priority
/// interrupt fires mid-tool-execution. The assistant message at the round
/// boundary already has tool_use blocks for every entry in `tool_calls`; the
/// LLM API requires a balanced tool_use ↔ tool_result pair on the next
/// prompt. This payload acts like a structured tool failure so the LLM (if
/// the agent re-dispatches after retry) can read "the tool was interrupted"
/// as a normal failure mode instead of seeing an unbalanced prompt.
///
/// Returns `None` for `Terminated`: the agent is being torn down, so there's
/// no next prompt that needs balanced tool_use ↔ tool_result, and a
/// `{"interrupted":true,"cause":"terminated"}` entry would surface as a
/// misleading tool error in the agent's final history. Parallel to
/// `InterruptCause::history_framing` returning `None` for the same cause.
pub(super) fn interrupted_tool_result_payload(
    tool_name: &str,
    cause: crate::interrupt::InterruptCause,
) -> Option<String> {
    if matches!(cause, crate::interrupt::InterruptCause::Terminated) {
        return None;
    }
    Some(
        serde_json::json!({
            "error": format!("Tool '{}' was interrupted by {}", tool_name, cause.as_str()),
            "interrupted": true,
            "cause": cause.as_str(),
        })
        .to_string(),
    )
}

pub(super) fn cap_tool_response(content: String, tool_name: &str) -> String {
    if content.len() <= MAX_TOOL_RESPONSE_CHARS {
        return content;
    }
    let original_len = content.len();
    let boundary = content
        .char_indices()
        .nth(MAX_TOOL_RESPONSE_CHARS)
        .map(|(i, _)| i)
        .unwrap_or(content.len());
    let head = &content[..boundary];
    serde_json::json!({
        "truncated": true,
        "original_len": original_len,
        "tool_name": tool_name,
        "head": head,
        "note": format!(
            "Tool response exceeded {}-char cap and was truncated to protect compaction headroom. \
             Narrow your query, request a smaller page, or filter server-side to retrieve the rest.",
            MAX_TOOL_RESPONSE_CHARS
        ),
    })
    .to_string()
}

/// Per-turn dedup gate for `send_message`. Returns `Some(error_msg)` if
/// the call would exceed `cap` same-target sends in one turn; otherwise
/// bumps the counter and returns `None`. Pure function — the dispatch
/// site swaps in a synthetic `ToolResult::Error` when this returns
/// `Some`, skipping `execute_tool` entirely.
pub(super) fn check_send_message_dup_cap(
    counter: &mut HashMap<String, u32>,
    tool_name: &str,
    args: &serde_json::Value,
    cap: u32,
) -> Option<String> {
    if tool_name != "send_message" {
        return None;
    }
    let to_agent = args.get("to_agent").and_then(|v| v.as_str())?;
    let key = format!("send_message:{}", to_agent);
    let count = counter.entry(key).or_insert(0);
    if *count >= cap {
        return Some(format!(
            "You have already sent {count} send_message calls to '{to_agent}' in this turn (cap: {cap}). \
             Stop sending duplicates to this target. End your turn — your messages are queued and the target \
             will process them. Further parallel sends to the same target are blocked until your next turn.",
            count = *count,
            to_agent = to_agent,
            cap = cap,
        ));
    }
    *count += 1;
    None
}

fn emit_history_entry(
    events: &broadcast::Sender<SystemEvent>,
    agent_id: &str,
    message: &ChatMessage,
    from_label: &str,
) {
    let mut entry = serde_json::to_value(message).unwrap_or_default();
    if let Some(obj) = entry.as_object_mut() {
        obj.insert(
            "created_at".to_string(),
            serde_json::json!(chrono::Utc::now().timestamp()),
        );
        obj.insert("from".to_string(), serde_json::json!(from_label));
    }
    events::emit(
        events,
        SystemEvent::AgentHistoryUpdated {
            agent_id: agent_id.to_string(),
            entry,
        },
    );
}

impl ExecutorContext {
    /// Persist a history entry and emit the matching `AgentHistoryUpdated`
    /// SSE event. The pair must travel together — a DB row without the SSE
    /// emit leaves the visualizer stale until the next reload.
    pub(super) async fn history_append_and_emit(
        &self,
        agent_id: &str,
        message: &ChatMessage,
        message_id: Option<&str>,
        from_label: &str,
    ) -> Result<(), sqlx::Error> {
        db::append_history_message(&self.pool, agent_id, message, message_id, Some(from_label))
            .await?;
        emit_history_entry(&self.events, agent_id, message, from_label);
        Ok(())
    }
}

/// Returns `Some(new_id)` iff `id` contains a character outside Anthropic's
/// strict `tool_use.id` regex (`^[a-zA-Z0-9_-]+$`). The rewrite is a SHA-256
/// prefix so a matching `ToolCall.call_id` and `ToolResponse.call_id` collide
/// onto the same new id and stay paired.
fn sanitize_call_id(id: &str) -> Option<String> {
    use sha2::Digest;
    if !id.is_empty()
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return None;
    }
    let digest = sha2::Sha256::digest(id.as_bytes());
    Some(format!("id_{}", hex::encode(&digest[..16])))
}

/// Walk the history and rewrite cross-provider-incompatible tool_call ids in
/// place. Anthropic's API rejects ids outside `^[a-zA-Z0-9_-]+$`; other
/// providers (notably Moonshot/Kimi with `functions.<name>:<index>`) emit
/// shapes that fail this check. Pairs of `ContentPart::ToolCall` +
/// `ContentPart::ToolResponse` carrying the same raw id rewrite to the
/// same new id because `sanitize_call_id` is deterministic.
///
/// Returns the number of part-level rewrites (counted once per `ToolCall`
/// and once per `ToolResponse`).
pub(super) fn sanitize_tool_call_ids_for_provider(
    messages: &mut [ChatMessage],
    target_is_anthropic: bool,
) -> usize {
    // No-op for non-Anthropic targets: only Anthropic rejects these shapes,
    // so rewriting (and logging) for any other provider is wasted work. The
    // rewrite exists solely for the swap-to-Anthropic case.
    if !target_is_anthropic {
        return 0;
    }
    let mut rewrites = 0usize;
    for msg in messages.iter_mut() {
        for part in msg.content.iter_mut() {
            match part {
                ContentPart::ToolCall(tc) => {
                    if let Some(new_id) = sanitize_call_id(&tc.call_id) {
                        tc.call_id = new_id;
                        rewrites += 1;
                    }
                }
                ContentPart::ToolResponse(tr) => {
                    if let Some(new_id) = sanitize_call_id(&tr.call_id) {
                        tr.call_id = new_id;
                        rewrites += 1;
                    }
                }
                _ => {}
            }
        }
    }
    rewrites
}

/// Scan message history for assistant messages with tool_calls not immediately
/// followed by a tool message with responses. For each orphan found, inject
/// synthetic error tool responses at the correct position.
///
/// Returns the number of repairs made.
pub(super) fn repair_orphaned_tool_calls(messages: &mut Vec<ChatMessage>) -> usize {
    let mut repairs = 0;
    let mut i = 0;
    while i < messages.len() {
        if messages[i].role != ChatRole::Assistant {
            i += 1;
            continue;
        }

        let tool_calls: Vec<ToolCall> = messages[i]
            .content
            .parts()
            .iter()
            .filter_map(|p| match p {
                ContentPart::ToolCall(tc) => Some(tc.clone()),
                _ => None,
            })
            .collect();

        if tool_calls.is_empty() {
            i += 1;
            continue;
        }

        let next_is_tool_response = messages
            .get(i + 1)
            .map(|m| {
                m.role == ChatRole::Tool
                    && m.content
                        .parts()
                        .iter()
                        .any(|p| matches!(p, ContentPart::ToolResponse(_)))
            })
            .unwrap_or(false);

        if !next_is_tool_response {
            let responses: Vec<ToolResponse> = tool_calls
                .iter()
                .map(|tc| {
                    ToolResponse::new(
                        tc.call_id.clone(),
                        serde_json::json!({
                            "error": format!(
                                "Tool '{}' did not complete — previous execution attempt failed. You may retry.",
                                tc.fn_name
                            )
                        })
                        .to_string(),
                    )
                })
                .collect();

            messages.insert(i + 1, build_tool_results_message(responses));
            repairs += 1;
            // Skip past the just-inserted message so forward iteration doesn't re-inspect it
            i += 1;
        }
        i += 1;
    }
    repairs
}

/// The assistant turn to persist when a silent-merge interrupt (a priority
/// message) caught partial output mid-stream. Keeps the work as a real
/// assistant turn instead of overwriting it with a framing notice — and that
/// assistant turn preserves user/assistant alternation for the next, merged
/// turn. Returns `None` when there's nothing to save (no text and no
/// reasoning) or the cause isn't a silent merge (the caller writes the
/// framing notice instead). Reasoning-only partials still save: the message
/// carries the captured thinking with empty text. Pure, so the save decision
/// is unit-testable without a live LLM stream.
pub(super) fn partial_turn_to_save(
    cause: InterruptCause,
    full_text: &str,
    full_reasoning: &str,
) -> Option<ChatMessage> {
    if !cause.is_silent_merge() || (full_text.is_empty() && full_reasoning.is_empty()) {
        return None;
    }
    let reasoning = (!full_reasoning.is_empty()).then(|| full_reasoning.to_string());
    Some(build_assistant_message_with_tools_and_reasoning(
        full_text,
        Vec::new(),
        reasoning,
    ))
}

/// Merge adjacent user-role messages into one, concatenating their content
/// parts. A priority message that interrupts a turn before the agent produced
/// any output (silent merge — see `InterruptCause::is_silent_merge`) lands as a
/// user turn directly after the previous user turn; left as two consecutive
/// user roles, some providers 400 and others silently merge. Coalescing here
/// makes the behavior explicit and provider-agnostic: the new message reads as
/// appended to the one the agent was mid-answering. Tool-result turns are
/// `ChatRole::Tool`, so an `assistant(tool_use) → tool(results) → user` chain
/// is never touched. Returns the number of merges performed.
pub(super) fn coalesce_consecutive_user_messages(messages: &mut Vec<ChatMessage>) -> usize {
    use genai::chat::MessageContent;
    let mut merges = 0;
    let mut i = 0;
    while i + 1 < messages.len() {
        if messages[i].role == ChatRole::User && messages[i + 1].role == ChatRole::User {
            let next = messages.remove(i + 1);
            let mut parts: Vec<ContentPart> = messages[i].content.parts().to_vec();
            parts.extend(next.content.parts().iter().cloned());
            messages[i].content = MessageContent::from_parts(parts);
            merges += 1;
            // Don't advance `i`: a third consecutive user turn folds in too.
        } else {
            i += 1;
        }
    }
    merges
}

/// Substring-match list against the key name (case-insensitive). Any tool-arg
/// object key containing one of these has its value replaced with `[REDACTED]`
/// when formatted for `tracing::debug!`. Long but not-sensitive values still
/// fall through to the 80-char truncation path.
///
/// Covers the realistic credential-bearing key names across the agent tool
/// surface (HTTP integrations, MCP env_credentials, bash env injection, ask_user
/// credential collection, etc.). Substring match catches case variants like
/// `apiKey`, `BearerToken`, `OAuthSecret`.
const SENSITIVE_KEY_SUBSTRINGS: &[&str] = &[
    "token",
    "password",
    "passwd",
    "secret",
    "bearer",
    "api_key",
    "apikey",
    "authorization",
    "credential",
];

fn key_is_sensitive(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    SENSITIVE_KEY_SUBSTRINGS
        .iter()
        .any(|needle| lower.contains(needle))
}

/// Redact tool argument values for safe logging.
///
/// Two-tier protection:
/// 1. **Key-name redaction**: any object key whose name contains a sensitive
///    substring (`token`, `password`, `secret`, `bearer`, `api_key`,
///    `authorization`, `credential`, etc., case-insensitive) has its value
///    fully replaced with `[REDACTED]` — even a short literal token leaks
///    enough to identify the credential if it hits a log aggregator.
/// 2. **Length truncation**: non-sensitive values longer than 80 chars are
///    head-truncated with a `(N chars)` suffix so very-long inputs (huge
///    `bash.command`, big JSON payloads) don't bloat the debug log line.
///
/// Non-object args fall back to length truncation only — they're rare on
/// tool calls (most genai schemas declare object args) but the fallback
/// preserves the old behavior so log lines for stringly-typed tool args
/// keep their truncation.
pub(super) fn redact_tool_args(args: &serde_json::Value) -> String {
    const MAX_VALUE_LEN: usize = 80;

    match args {
        serde_json::Value::Object(map) => {
            let entries: Vec<String> = map
                .iter()
                .map(|(k, v)| {
                    if key_is_sensitive(k) {
                        return format!("{}: [REDACTED]", k);
                    }
                    let s = match v {
                        serde_json::Value::String(s) => s.clone(),
                        other => other.to_string(),
                    };
                    if s.len() > MAX_VALUE_LEN {
                        let boundary = s.floor_char_boundary(MAX_VALUE_LEN);
                        format!("{}: \"{}...\"({} chars)", k, &s[..boundary], s.len())
                    } else {
                        format!("{}: {}", k, v)
                    }
                })
                .collect();
            format!("{{{}}}", entries.join(", "))
        }
        other => {
            let s = other.to_string();
            if s.len() > MAX_VALUE_LEN {
                let boundary = s.floor_char_boundary(MAX_VALUE_LEN);
                format!("{}...({} chars)", &s[..boundary], s.len())
            } else {
                s
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context;
    use crate::provider_keys::ProviderName;
    use genai::chat::MessageContent;

    #[test]
    fn off_plus_moonshot_sends_thinking_disabled_body() {
        let opts = stream_chat_options("off", Some(ProviderName::Moonshot), true);
        assert_eq!(
            opts.extra_body,
            Some(serde_json::json!({"thinking": {"type": "disabled"}})),
            "Moonshot models think by default; explicit off must send the disable dialect"
        );
        assert!(opts.reasoning_effort.is_none());
    }

    #[test]
    fn off_plus_moonshot_without_disable_support_sends_nothing() {
        // kimi-k2.7-code forces thinking on (400s on `disabled`). `off` must
        // become a best-effort no-op for it, not an error-triggering body.
        let opts = stream_chat_options("off", Some(ProviderName::Moonshot), false);
        assert!(opts.extra_body.is_none());
        assert!(opts.reasoning_effort.is_none());
    }

    #[test]
    fn off_on_other_providers_leaves_options_unset() {
        // genai 0.6.5 sends reasoning_effort for ANY model when set, and
        // OpenAI rejects it on non-reasoning models - so off stays "unset"
        // outside Moonshot rather than sending an explicit "none".
        for provider in [
            Some(ProviderName::OpenAI),
            Some(ProviderName::Anthropic),
            None,
        ] {
            let opts = stream_chat_options("off", provider, true);
            assert!(opts.extra_body.is_none());
            assert!(opts.reasoning_effort.is_none());
        }
    }

    #[test]
    fn effort_keyword_is_provider_agnostic() {
        let opts = stream_chat_options("high", Some(ProviderName::Moonshot), true);
        assert!(matches!(
            opts.reasoning_effort,
            Some(genai::chat::ReasoningEffort::High)
        ));
        assert!(opts.extra_body.is_none());
    }

    #[test]
    fn unset_effort_is_not_off() {
        // "" means never-configured, not "disable" - no dialect fires.
        let opts = stream_chat_options("", Some(ProviderName::Moonshot), true);
        assert!(opts.extra_body.is_none());
        assert!(opts.reasoning_effort.is_none());
    }

    fn user_text(msg: &ChatMessage) -> String {
        msg.content
            .parts()
            .iter()
            .filter_map(|p| match p {
                ContentPart::Text(t) => Some(t.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("|")
    }

    #[test]
    fn coalesce_merges_adjacent_user_turns() {
        // A priority message lands as a user turn right after the previous user
        // turn (agent produced no output before the interrupt). Merge them.
        let mut msgs = vec![
            ChatMessage::system("sys"),
            ChatMessage::user("first"),
            ChatMessage::user("priority"),
            ChatMessage::assistant("answer"),
        ];
        assert_eq!(coalesce_consecutive_user_messages(&mut msgs), 1);
        assert_eq!(msgs.len(), 3);
        assert_eq!(msgs[1].role, ChatRole::User);
        assert_eq!(user_text(&msgs[1]), "first|priority");
        assert_eq!(msgs[2].role, ChatRole::Assistant);
    }

    #[test]
    fn coalesce_folds_three_then_is_noop_when_alternating() {
        let mut three = vec![
            ChatMessage::user("a"),
            ChatMessage::user("b"),
            ChatMessage::user("c"),
        ];
        assert_eq!(coalesce_consecutive_user_messages(&mut three), 2);
        assert_eq!(three.len(), 1);
        assert_eq!(user_text(&three[0]), "a|b|c");

        // An assistant turn between users (the common case: partial answer was
        // saved) leaves the history untouched.
        let mut alt = vec![
            ChatMessage::user("u1"),
            ChatMessage::assistant("a1"),
            ChatMessage::user("u2"),
        ];
        assert_eq!(coalesce_consecutive_user_messages(&mut alt), 0);
        assert_eq!(alt.len(), 3);
    }

    #[test]
    fn coalesce_leaves_tool_result_turns_alone() {
        // assistant(tool_use) → tool(results) → user must not collapse: the
        // tool turn is role=Tool, so the trailing user turn stands on its own.
        let mut msgs = vec![
            ChatMessage::assistant("calling"),
            ChatMessage::from(ToolResponse::new("call_1", "result")),
            ChatMessage::user("next"),
        ];
        assert_eq!(coalesce_consecutive_user_messages(&mut msgs), 0);
        assert_eq!(msgs.len(), 3);
        assert_eq!(msgs[1].role, ChatRole::Tool);
    }

    #[test]
    fn coalesce_matches_db_roundtripped_user_messages() {
        // History persists each ChatMessage as serialized `message_json` and
        // reloads it via serde (db::get_history_messages). Coalesce only fires
        // on ChatRole::User, so a role that didn't survive the round-trip would
        // make it silently no-op and ship the consecutive-user bug. Lock the
        // precondition: a user message round-trips as User and still coalesces.
        let roundtrip = |s: &str| -> ChatMessage {
            let json = serde_json::to_string(&ChatMessage::user(s)).unwrap();
            serde_json::from_str(&json).unwrap()
        };
        let m = roundtrip("From alice:\nmsg M");
        let p = roundtrip("From alice:\nmsg P");
        assert_eq!(m.role, ChatRole::User);
        assert_eq!(p.role, ChatRole::User);
        let mut msgs = vec![ChatMessage::system("sys"), m, p];
        assert_eq!(coalesce_consecutive_user_messages(&mut msgs), 1);
        assert_eq!(msgs.len(), 2);
        assert_eq!(user_text(&msgs[1]), "From alice:\nmsg M|From alice:\nmsg P");
    }

    #[test]
    fn partial_turn_to_save_decision() {
        use crate::interrupt::InterruptCause::*;

        // Silent merge with streamed text → save it as an assistant turn.
        let saved = partial_turn_to_save(PriorityMessage, "partial answer", "")
            .expect("priority + text must save");
        assert_eq!(saved.role, ChatRole::Assistant);
        assert!(saved
            .content
            .parts()
            .iter()
            .any(|p| matches!(p, ContentPart::Text(t) if t == "partial answer")));

        // Reasoning-only partial still saves (thinking attached, empty text).
        assert!(partial_turn_to_save(PriorityMessage, "", "thinking...").is_some());

        // Nothing streamed yet → nothing to save (coalesce handles alternation).
        assert!(partial_turn_to_save(PriorityMessage, "", "").is_none());

        // Non-silent causes never save here — the framing-notice path owns them.
        assert!(partial_turn_to_save(OperatorStop, "partial", "").is_none());
        assert!(partial_turn_to_save(Terminated, "partial", "").is_none());
    }

    #[test]
    fn tail_cache_breakpoint_marks_only_the_last_message() {
        let msgs = vec![
            ChatMessage::system("sys"),
            ChatMessage::user("u1"),
            ChatMessage::assistant("a1"),
        ];
        let marked = with_tail_cache_breakpoint(msgs);
        // Exactly one cache_control marker, on the final message.
        let with_cc: Vec<usize> = marked
            .iter()
            .enumerate()
            .filter(|(_, m)| {
                m.options
                    .as_ref()
                    .and_then(|o| o.cache_control.clone())
                    .is_some()
            })
            .map(|(i, _)| i)
            .collect();
        assert_eq!(
            with_cc,
            vec![2],
            "only the last message gets the breakpoint"
        );
        assert!(matches!(
            marked[2]
                .options
                .as_ref()
                .and_then(|o| o.cache_control.clone()),
            Some(CacheControl::Ephemeral)
        ));
    }

    #[test]
    fn tail_cache_breakpoint_handles_empty() {
        // No panic, no marker, on an empty message list.
        assert!(with_tail_cache_breakpoint(Vec::new()).is_empty());
    }

    #[test]
    fn cap_tool_response_passes_short_content_through_untouched() {
        let small = serde_json::json!({"results": ["a", "b", "c"]}).to_string();
        let out = cap_tool_response(small.clone(), "web_search");
        assert_eq!(out, small);
    }

    fn send_msg_args(to: &str) -> serde_json::Value {
        serde_json::json!({ "to_agent": to, "payload": "hi" })
    }

    #[test]
    fn dup_cap_allows_calls_under_limit() {
        let mut c = HashMap::new();
        let args = send_msg_args("alice");
        for _ in 0..3 {
            assert!(check_send_message_dup_cap(&mut c, "send_message", &args, 3).is_none());
        }
        assert_eq!(c.get("send_message:alice").copied(), Some(3));
    }

    #[test]
    fn dup_cap_blocks_fourth_call_to_same_target() {
        let mut c = HashMap::new();
        let args = send_msg_args("alice");
        for _ in 0..3 {
            check_send_message_dup_cap(&mut c, "send_message", &args, 3);
        }
        let err = check_send_message_dup_cap(&mut c, "send_message", &args, 3)
            .expect("fourth call must be blocked");
        assert!(err.contains("alice"), "error must name the target: {err}");
        assert!(err.contains("cap: 3"), "error must name the cap: {err}");
        assert!(
            err.contains("End your turn"),
            "error must give corrective action: {err}"
        );
        // Counter must NOT increment past the cap.
        assert_eq!(c.get("send_message:alice").copied(), Some(3));
    }

    #[test]
    fn dup_cap_per_target() {
        let mut c = HashMap::new();
        let alice = send_msg_args("alice");
        let bob = send_msg_args("bob");
        for _ in 0..3 {
            check_send_message_dup_cap(&mut c, "send_message", &alice, 3);
        }
        assert!(
            check_send_message_dup_cap(&mut c, "send_message", &alice, 3).is_some(),
            "alice should be capped"
        );
        assert!(
            check_send_message_dup_cap(&mut c, "send_message", &bob, 3).is_none(),
            "bob has its own counter and should pass"
        );
    }

    #[test]
    fn dup_cap_only_applies_to_send_message() {
        let mut c = HashMap::new();
        let args = send_msg_args("alice");
        for _ in 0..50 {
            assert!(
                check_send_message_dup_cap(&mut c, "ask_agent", &args, 3).is_none(),
                "ask_agent is not capped"
            );
            assert!(
                check_send_message_dup_cap(&mut c, "spawn_agent", &args, 3).is_none(),
                "spawn_agent is not capped"
            );
        }
    }

    #[test]
    fn dup_cap_missing_to_agent_returns_none() {
        // send_message used to respond to a callback derives the recipient
        // via db lookup, not the `to_agent` arg — those calls must bypass.
        let mut c = HashMap::new();
        let args = serde_json::json!({ "callback_id": "cb-1", "payload": "ok" });
        for _ in 0..10 {
            assert!(check_send_message_dup_cap(&mut c, "send_message", &args, 3).is_none());
        }
        assert!(c.is_empty(), "no counter entry when to_agent is absent");
    }

    #[test]
    fn cap_tool_response_truncates_oversize_content_into_envelope() {
        let big = "x".repeat(MAX_TOOL_RESPONSE_CHARS + 10_000);
        let original_len = big.len();
        let out = cap_tool_response(big, "web_search");
        let parsed: serde_json::Value =
            serde_json::from_str(&out).expect("envelope must be valid JSON");
        assert_eq!(parsed["truncated"], serde_json::json!(true));
        assert_eq!(
            parsed["original_len"].as_u64().unwrap() as usize,
            original_len
        );
        assert_eq!(parsed["tool_name"], serde_json::json!("web_search"));
        let head = parsed["head"].as_str().unwrap();
        assert_eq!(head.len(), MAX_TOOL_RESPONSE_CHARS);
        assert!(parsed["note"].as_str().unwrap().contains("truncated"));
    }

    #[test]
    fn cap_tool_response_keeps_envelope_size_dominated_by_head() {
        let big = "y".repeat(MAX_TOOL_RESPONSE_CHARS * 2);
        let out = cap_tool_response(big, "mcp_telegram_send_message");
        // Envelope (truncated/original_len/tool_name/note) is bounded; the
        // capped output should be MAX + a small overhead, never close to 2×.
        assert!(out.len() < MAX_TOOL_RESPONSE_CHARS + 1_000);
    }

    #[test]
    fn count_tools_def_tokens_scales_with_number_of_tools() {
        let one = vec![genai::chat::Tool::new("t1")
            .with_description("does the thing")
            .with_schema(serde_json::json!({"type": "object"}))];
        let many: Vec<_> = (0..10)
            .map(|i| {
                genai::chat::Tool::new(format!("t{}", i))
                    .with_description("does the thing")
                    .with_schema(serde_json::json!({"type": "object"}))
            })
            .collect();
        let one_tokens = context::count_tools_def_tokens(&one);
        let many_tokens = context::count_tools_def_tokens(&many);
        assert!(
            one_tokens > 0,
            "single tool should contribute non-zero tokens"
        );
        // Not exactly 10× because of name digit length, but clearly larger.
        assert!(
            many_tokens > one_tokens * 5,
            "many_tokens={} should be substantially larger than one_tokens={}",
            many_tokens,
            one_tokens,
        );
    }

    #[test]
    fn interrupted_tool_result_payload_carries_cause_and_interrupted_flag() {
        // Wire-shape regression. The next-turn LLM sees these as structured
        // tool failures; the visualizer surfaces them as "interrupted" rows.
        // Both shapes must remain stable.
        let s =
            interrupted_tool_result_payload("bash", crate::interrupt::InterruptCause::OperatorStop)
                .expect("OperatorStop must yield a synthetic payload");
        let v: serde_json::Value = serde_json::from_str(&s).unwrap();
        assert_eq!(v["interrupted"], true);
        assert_eq!(v["cause"], "operator_stop");
        assert!(
            v["error"].as_str().unwrap().contains("bash"),
            "error string should name the tool, got: {}",
            v["error"]
        );
        assert!(
            v["error"].as_str().unwrap().contains("operator_stop"),
            "error string should name the cause"
        );

        let p = interrupted_tool_result_payload(
            "http_get",
            crate::interrupt::InterruptCause::PriorityMessage,
        )
        .expect("PriorityMessage must yield a synthetic payload");
        let v: serde_json::Value = serde_json::from_str(&p).unwrap();
        assert_eq!(v["cause"], "priority_message");
    }

    #[test]
    fn interrupted_tool_result_payload_is_none_for_terminated() {
        // Terminations are a clean cut — no synthetic tool_result is written
        // for in-flight or un-started tool calls in the round. There's no
        // next prompt that needs balanced tool_use ↔ tool_result, and a
        // synthetic `"interrupted by terminated"` entry would surface as a
        // misleading tool error in the agent's final history (this is the
        // regression: an ephemeral agent's auto-terminate would otherwise
        // leak the synthetic into the chat panel — see screenshot from the
        // user report).
        assert!(interrupted_tool_result_payload(
            "send_message",
            crate::interrupt::InterruptCause::Terminated,
        )
        .is_none());
    }

    // ---- redact_tool_args ----

    #[test]
    fn redact_tool_args_replaces_sensitive_key_values_with_redacted_marker() {
        // Each canonical sensitive-key variant maps to [REDACTED] regardless
        // of value length. Locks the SENSITIVE_KEY_SUBSTRINGS list.
        for key in [
            "token",
            "password",
            "passwd",
            "secret",
            "bearer",
            "api_key",
            "apikey",
            "authorization",
            "credential",
        ] {
            let args = serde_json::json!({ key: "sk-actually-a-real-looking-token" });
            let out = redact_tool_args(&args);
            assert!(
                out.contains("[REDACTED]"),
                "{} should redact; got: {}",
                key,
                out
            );
            assert!(
                !out.contains("sk-actually-a-real-looking-token"),
                "{} must NOT leak value; got: {}",
                key,
                out
            );
        }
    }

    #[test]
    fn redact_tool_args_case_insensitive_substring_match_on_key() {
        // Catches case variants and substring keys: `apiKey`, `BearerToken`,
        // `OAuthSecret`, `clientCredential`, `pAsSwOrD`.
        for key in [
            "apiKey",
            "BearerToken",
            "OAuthSecret",
            "clientCredential",
            "pAsSwOrD",
            "MY_API_KEY",
            "authToken",
        ] {
            let args = serde_json::json!({ key: "leaky-value-xyz" });
            let out = redact_tool_args(&args);
            assert!(
                out.contains("[REDACTED]"),
                "{} should redact; got: {}",
                key,
                out
            );
            assert!(
                !out.contains("leaky-value-xyz"),
                "{} must NOT leak value; got: {}",
                key,
                out
            );
        }
    }

    #[test]
    fn redact_tool_args_truncates_non_sensitive_long_values_with_char_count() {
        // Long `payload` (non-sensitive key) gets truncated, not redacted.
        let long_val = "x".repeat(200);
        let args = serde_json::json!({ "payload": long_val.clone() });
        let out = redact_tool_args(&args);
        assert!(out.contains("payload:"));
        assert!(
            out.contains("(200 chars)"),
            "should include char count; got: {}",
            out
        );
        assert!(
            out.contains("..."),
            "should include truncation marker; got: {}",
            out
        );
        // Truncated head must be short — 80 chars + format overhead, not the full 200.
        assert!(
            out.len() < long_val.len(),
            "output should be shorter than input"
        );
    }

    #[test]
    fn redact_tool_args_passes_short_non_sensitive_values_through() {
        let args = serde_json::json!({ "to_agent": "alice", "msg_type": "standard" });
        let out = redact_tool_args(&args);
        // Both values present, not redacted, not truncated.
        assert!(out.contains("alice"), "got: {}", out);
        assert!(out.contains("standard"), "got: {}", out);
        assert!(!out.contains("[REDACTED]"));
    }

    #[test]
    fn redact_tool_args_handles_non_object_args() {
        // Array / scalar — fall back to length-only truncation.
        let arr = serde_json::json!(["a", "b", "c"]);
        let out = redact_tool_args(&arr);
        assert!(out.contains("a"));

        let scalar = serde_json::json!(42);
        assert_eq!(redact_tool_args(&scalar), "42");
    }

    #[test]
    fn redact_tool_args_multiple_sensitive_keys_all_redacted_independently() {
        let args = serde_json::json!({
            "url": "https://api.example.com/v1",
            "bearer": "sk-abc-123",
            "api_key": "key-xyz-456",
            "method": "POST",
        });
        let out = redact_tool_args(&args);
        // Sensitive keys both redacted.
        assert!(out.contains("bearer: [REDACTED]"), "got: {}", out);
        assert!(out.contains("api_key: [REDACTED]"), "got: {}", out);
        // Non-sensitive keys pass through with values.
        assert!(out.contains("https://api.example.com/v1"));
        assert!(out.contains("POST"));
        // No plaintext credentials leak.
        assert!(!out.contains("sk-abc-123"));
        assert!(!out.contains("key-xyz-456"));
    }

    // -----------------------------------------------------------------
    // Cross-provider tool_call id sanitization
    // -----------------------------------------------------------------

    #[test]
    fn sanitize_call_id_passes_anthropic_compatible_ids_through() {
        assert_eq!(sanitize_call_id("toolu_01ABCxyz"), None);
        assert_eq!(sanitize_call_id("call_abc_123-def"), None);
        assert_eq!(sanitize_call_id("simple"), None);
    }

    #[test]
    fn sanitize_call_id_rewrites_moonshot_shape() {
        // `functions.<name>:<index>` is the documented Moonshot/Kimi shape.
        // Anthropic's regex (`^[a-zA-Z0-9_-]+$`) rejects both `.` and `:`.
        let out =
            sanitize_call_id("functions.search:0").expect("moonshot-shape id must be rewritten");
        assert!(out.starts_with("id_"), "got: {out}");
        // Match the Anthropic regex character set.
        assert!(
            out.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-'),
            "rewrite must satisfy Anthropic's regex; got: {out}"
        );
    }

    #[test]
    fn sanitize_call_id_is_deterministic() {
        // Locks the load-bearing property: a `ToolCall` and its matching
        // `ToolResponse` (carrying the same raw id) must rewrite to the
        // same new id so the pair stays balanced.
        let a = sanitize_call_id("functions.search:0").unwrap();
        let b = sanitize_call_id("functions.search:0").unwrap();
        assert_eq!(a, b);
    }

    #[test]
    fn sanitize_call_id_rewrites_empty_string() {
        // Empty id is also outside the regex (which requires `+`, not `*`).
        // Defensive: rewrite rather than pass through.
        assert!(sanitize_call_id("").is_some());
    }

    #[test]
    fn sanitize_tool_call_ids_balances_call_and_response_pair() {
        // The exact scenario from the visualizer-reported bug: a stored
        // assistant message with a Moonshot-shape ToolCall, followed by a
        // tool message with the matching ToolResponse. After sanitization,
        // both ids must equal each other (or Anthropic rejects the next
        // turn for unmatched tool_use ↔ tool_result blocks).
        let raw_id = "functions.bash:0";
        let assistant = ChatMessage {
            role: ChatRole::Assistant,
            content: MessageContent::from_tool_calls(vec![ToolCall {
                call_id: raw_id.to_string(),
                fn_name: "bash".to_string(),
                fn_arguments: serde_json::json!({"command": "ls"}),
                thought_signatures: None,
            }]),
            options: None,
        };
        let tool = ChatMessage {
            role: ChatRole::Tool,
            content: MessageContent::from_tool_responses(vec![ToolResponse::new(
                raw_id.to_string(),
                serde_json::json!({"stdout": "file.txt"}).to_string(),
            )]),
            options: None,
        };
        let mut messages = vec![assistant, tool];
        let rewrites = sanitize_tool_call_ids_for_provider(&mut messages, true);
        assert_eq!(rewrites, 2, "one ToolCall + one ToolResponse rewritten");

        let new_call_id = match &messages[0].content.parts()[0] {
            ContentPart::ToolCall(tc) => tc.call_id.clone(),
            _ => panic!("expected ToolCall"),
        };
        let new_response_id = match &messages[1].content.parts()[0] {
            ContentPart::ToolResponse(tr) => tr.call_id.clone(),
            _ => panic!("expected ToolResponse"),
        };
        assert_eq!(
            new_call_id, new_response_id,
            "ToolCall.call_id and ToolResponse.call_id must rewrite to the same value to stay paired",
        );
        assert!(new_call_id.starts_with("id_"));
        assert_ne!(new_call_id, raw_id);
    }

    #[test]
    fn sanitize_tool_call_ids_skips_non_anthropic_target() {
        // The gate: a Kimi-shaped id must be left untouched (and no rewrite
        // counted, so no log fires) when the turn's target provider isn't
        // Anthropic — Kimi accepts its own id shapes.
        let raw_id = "functions.bash:0";
        let assistant = ChatMessage {
            role: ChatRole::Assistant,
            content: MessageContent::from_tool_calls(vec![ToolCall {
                call_id: raw_id.to_string(),
                fn_name: "bash".to_string(),
                fn_arguments: serde_json::json!({"command": "ls"}),
                thought_signatures: None,
            }]),
            options: None,
        };
        let mut messages = vec![assistant];
        let rewrites = sanitize_tool_call_ids_for_provider(&mut messages, false);
        assert_eq!(rewrites, 0, "non-Anthropic target must not rewrite");
        match &messages[0].content.parts()[0] {
            ContentPart::ToolCall(tc) => {
                assert_eq!(
                    tc.call_id, raw_id,
                    "id left untouched for a non-Anthropic target"
                )
            }
            _ => panic!("expected ToolCall"),
        }
    }

    #[test]
    fn sanitize_tool_call_ids_is_noop_on_clean_history() {
        let assistant = ChatMessage {
            role: ChatRole::Assistant,
            content: MessageContent::from_tool_calls(vec![ToolCall {
                call_id: "toolu_01ABCxyz".to_string(),
                fn_name: "bash".to_string(),
                fn_arguments: serde_json::json!({}),
                thought_signatures: None,
            }]),
            options: None,
        };
        let tool = ChatMessage {
            role: ChatRole::Tool,
            content: MessageContent::from_tool_responses(vec![ToolResponse::new(
                "toolu_01ABCxyz".to_string(),
                "{}".to_string(),
            )]),
            options: None,
        };
        let mut messages = vec![assistant, tool];
        assert_eq!(sanitize_tool_call_ids_for_provider(&mut messages, true), 0);
        // Ids unchanged.
        match &messages[0].content.parts()[0] {
            ContentPart::ToolCall(tc) => assert_eq!(tc.call_id, "toolu_01ABCxyz"),
            _ => panic!("expected ToolCall"),
        };
    }
}
