//! Normalize persisted messages for provider replay.

use crate::agent_processes::is_note_text;
use crate::executor::message_builder::build_tool_results_message;
use crate::prefix::notice::escape_tags;
use crate::prefix::Wire;
use crate::provider_keys::ProviderName;
use genai::adapter::AdapterKind;
use genai::chat::{ChatMessage, ChatRole, ContentPart, MessageContent, ToolResponse};

/// `Some(new_id)` iff `id` breaks Anthropic's `^[a-zA-Z0-9_-]+$`. The rewrite
/// is a SHA-256 prefix, so a call and its response stay paired.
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

/// Rewrites the tool call ids that Anthropic rejects.
pub(super) fn sanitize_call_ids(message: &mut ChatMessage, model: &str) {
    if !matches!(AdapterKind::from_model(model), Ok(AdapterKind::Anthropic)) {
        return;
    }
    for part in message.content.iter_mut() {
        let id = match part {
            ContentPart::ToolCall(call) => &mut call.call_id,
            ContentPart::ToolResponse(response) => &mut response.call_id,
            _ => continue,
        };
        if let Some(sanitized) = sanitize_call_id(id) {
            *id = sanitized;
        }
    }
}

/// A runtime row as its own user message, since adapters lift system messages
/// out of the conversation. Provider errors are only for the user to see.
fn notice(row: ChatMessage) -> Option<ChatMessage> {
    let text = row.content.into_joined_texts()?;
    if text.is_empty() || text.starts_with("[Provider error: ") {
        return None;
    }
    let text = escape_tags(&text, true).unwrap_or(text);
    if text.starts_with(Wire::NOTICE_TAG) {
        return Some(ChatMessage::user(text));
    }
    Some(ChatMessage::user(format!("{} {text}", Wire::NOTICE_TAG)))
}

/// Keeps what others wrote from passing for a notice: some wires and
/// providers join messages, so that a notice starts a line like any other.
fn escape_user_text(message: &mut ChatMessage) {
    if message.role != ChatRole::User {
        return;
    }
    for (index, part) in message.content.iter_mut().enumerate() {
        if let ContentPart::Text(text) = part {
            // Older versions stored a process note as a message of its own.
            let is_notice = index == 0 && is_note_text(text);
            if let Some(escaped) = escape_tags(text, is_notice) {
                *text = escaped;
            }
        }
    }
}

/// One row after the standing prompt as it is sent; `None` = never sent.
/// Depends on nothing but the row and its destination, so a row is sent the
/// same way in every request.
pub(crate) fn replay_message(
    message: ChatMessage,
    provider: Option<ProviderName>,
    model: &str,
) -> Option<ChatMessage> {
    if message.role == ChatRole::System {
        return notice(message);
    }
    let mut message = replay_reasoning(message, provider, model)?;
    escape_user_text(&mut message);
    sanitize_call_ids(&mut message, model);
    join_texts(&mut message, model);
    Some(message)
}

/// The OpenAI adapters join text parts only while no cache marker is set.
fn join_texts(message: &mut ChatMessage, model: &str) {
    let text = message.role == ChatRole::User && message.content.is_text_only();
    if text && is_openai(model) {
        message.content = message.content.joined_texts().unwrap_or_default().into();
    }
}

fn is_openai(model: &str) -> bool {
    use AdapterKind::{OpenAI, OpenAIResp};
    matches!(AdapterKind::from_model(model), Ok(OpenAI | OpenAIResp))
}

/// Anthropic replays proven native blocks; DeepSeek and Moonshot echo reasoning.
/// Other adapters retain their opaque state but omit the reasoning text field.
fn replay_reasoning(
    message: ChatMessage,
    provider: Option<ProviderName>,
    model: &str,
) -> Option<ChatMessage> {
    let mut message = crate::reasoning::prepare_replay(message, provider, model);
    if message.content.parts().is_empty() {
        return None;
    }
    if matches!(
        provider,
        Some(ProviderName::Anthropic | ProviderName::Moonshot)
    ) {
        return Some(message);
    }
    if provider == Some(ProviderName::DeepSeek)
        || crate::config::model_wants_deepseek_reasoning_echo(model)
    {
        if message.role == ChatRole::Assistant && !message.content.contains_reasoning_content() {
            message
                .content
                .push(ContentPart::ReasoningContent(String::new()));
        }
        return Some(message);
    }
    if message.content.contains_reasoning_content() {
        let parts: Vec<ContentPart> = std::mem::take(&mut message.content)
            .into_parts()
            .into_iter()
            .filter(|part| !part.is_reasoning_content())
            .collect();
        if parts.is_empty() {
            return None;
        }
        message.content = MessageContent::from_parts(parts);
    }
    Some(message)
}

/// Outcome counts of a `normalize_tool_rounds` pass, for logging.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(super) struct ToolRoundRepairs {
    /// Real responses re-homed from a non-adjacent position to their tool_use.
    pub moved: usize,
    /// Synthetic error responses injected for tool_uses with no response.
    pub synthesized: usize,
    /// Extra responses dropped for a call_id that already had one.
    pub deduped: usize,
    /// Responses with no matching tool_use, reframed as user text.
    pub orphaned: usize,
}

impl ToolRoundRepairs {
    pub fn total(&self) -> usize {
        self.moved + self.synthesized + self.deduped + self.orphaned
    }
}

/// Rebuilds history so each tool_use is followed by one tool message with one
/// response per call_id: later responses are re-homed, missing ones get a
/// synthetic error, duplicates are dropped and orphans become user text.
pub(super) fn normalize_tool_rounds(messages: &mut Vec<ChatMessage>) -> ToolRoundRepairs {
    use std::collections::HashMap;
    let mut repairs = ToolRoundRepairs::default();

    // Ids (e.g. Moonshot's functions.<name>:<idx>) repeat across rounds.
    // Track only the latest requester seen so far: a hole mustn't steal a
    // later round's result, and a stray must never bind to a future call.
    let mut latest = HashMap::new();
    let mut assigned = HashMap::new();
    let mut orphan_positions = std::collections::HashSet::new();
    for (i, m) in messages.iter().enumerate() {
        match m.role {
            ChatRole::Assistant => {
                for p in m.content.parts() {
                    if let ContentPart::ToolCall(tc) = p {
                        latest.insert(tc.call_id.as_str(), i);
                    }
                }
            }
            ChatRole::Tool => {
                for (pi, p) in m.content.parts().iter().enumerate() {
                    let ContentPart::ToolResponse(tr) = p else {
                        continue;
                    };
                    let Some(&r) = latest.get(tr.call_id.as_str()) else {
                        orphan_positions.insert((i, pi));
                        continue;
                    };
                    match assigned.entry((tr.call_id.clone(), r)) {
                        std::collections::hash_map::Entry::Occupied(_) => repairs.deduped += 1,
                        std::collections::hash_map::Entry::Vacant(slot) => {
                            slot.insert((i, tr.clone()));
                        }
                    }
                }
            }
            _ => {}
        }
    }

    let mut out: Vec<ChatMessage> = Vec::with_capacity(messages.len());
    for (i, m) in std::mem::take(messages).into_iter().enumerate() {
        match m.role {
            ChatRole::Assistant => {
                let mut responses = Vec::new();
                for part in m.content.parts() {
                    let ContentPart::ToolCall(tc) = part else {
                        continue;
                    };
                    match assigned.remove(&(tc.call_id.clone(), i)) {
                        Some((src, tr)) => {
                            if src != i + 1 {
                                repairs.moved += 1;
                            }
                            responses.push(tr);
                        }
                        None => {
                            repairs.synthesized += 1;
                            responses.push(ToolResponse::new(
                                tc.call_id.clone(),
                                serde_json::json!({
                                    "error": format!(
                                        "Tool '{}' has no recorded result; its execution outcome is unknown. Inspect the current state before deciding whether to retry.",
                                        tc.fn_name
                                    )
                                })
                                .to_string(),
                            ));
                        }
                    }
                }
                out.push(m);
                if !responses.is_empty() {
                    out.push(build_tool_results_message(responses));
                }
            }
            ChatRole::Tool => {
                // Matched responses were re-homed above; only orphans remain
                // (unknown ids, plus strays with no preceding requester).
                let orphans: Vec<String> = m
                    .content
                    .parts()
                    .iter()
                    .enumerate()
                    .filter_map(|(pi, p)| match p {
                        ContentPart::ToolResponse(tr) if orphan_positions.contains(&(i, pi)) => {
                            Some(format!(
                                "[tool result from a summarized call: {}]",
                                tr.content
                            ))
                        }
                        _ => None,
                    })
                    .collect();
                repairs.orphaned += orphans.len();
                if !orphans.is_empty() {
                    out.push(ChatMessage::user(orphans.join("\n")));
                }
            }
            _ => out.push(m),
        }
    }

    *messages = out;
    repairs
}

/// Whether `model`'s wire is known to take user messages in a row, as it does
/// where a tool result is a user message as well.
fn takes_user_runs(model: &str) -> bool {
    use AdapterKind::{Anthropic, Gemini};
    // Compatible servers share OpenAI's adapters, but not its model ids.
    let id = model.rsplit("::").next().unwrap_or(model);
    matches!(AdapterKind::from_model(model), Ok(Anthropic | Gemini))
        || is_openai(model) && is_openai(id)
}

/// Merges runs of user messages for a wire that may demand alternating roles,
/// which rewrites the last message sent when another follows it unanswered.
pub(super) fn merge_user_runs(messages: &mut Vec<ChatMessage>, model: &str) {
    if takes_user_runs(model) {
        return;
    }
    messages.dedup_by(|later, first| {
        let run = first.role == ChatRole::User && later.role == ChatRole::User;
        if run {
            let parts = std::mem::take(&mut later.content).into_parts();
            first.content.extend(parts);
            join_texts(first, model);
        }
        run
    });
}

#[cfg(test)]
mod tests;
