//! Normalize persisted messages for provider replay.

use crate::executor::message_builder::build_tool_results_message;
use genai::chat::{ChatMessage, ChatRole, ContentPart, MessageContent, ToolResponse};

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

/// Rewrites cross-provider-incompatible tool_call ids in place. Anthropic
/// rejects ids outside `^[a-zA-Z0-9_-]+$`; Moonshot/Kimi's
/// `functions.<name>:<index>` shape fails it. Matching ToolCall/ToolResponse
/// pairs rewrite to the same id (`sanitize_call_id` is deterministic).
/// Returns the count of part-level rewrites.
pub(super) fn sanitize_tool_call_ids_for_provider(
    messages: &mut [ChatMessage],
    target_is_anthropic: bool,
) -> usize {
    // Only Anthropic rejects these id shapes.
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

/// Anthropic replays proven native blocks; DeepSeek and Moonshot echo reasoning.
/// Other adapters retain their opaque state but omit the reasoning text field.
pub(super) fn normalize_replayed_reasoning(
    messages: Vec<ChatMessage>,
    provider: Option<crate::provider_keys::ProviderName>,
    model: &str,
) -> Vec<ChatMessage> {
    use crate::provider_keys::ProviderName;
    let messages: Vec<_> = messages
        .into_iter()
        .map(|message| crate::reasoning::prepare_replay(message, provider, model))
        .filter(|message| !message.content.parts().is_empty())
        .collect();
    if provider == Some(ProviderName::Anthropic) || provider == Some(ProviderName::Moonshot) {
        return messages;
    }
    if provider == Some(ProviderName::DeepSeek)
        || crate::config::model_wants_deepseek_reasoning_echo(model)
    {
        return messages
            .into_iter()
            .map(|msg| {
                if msg.role != ChatRole::Assistant || msg.content.contains_reasoning_content() {
                    return msg;
                }
                let mut parts = msg.content.into_parts();
                parts.push(ContentPart::ReasoningContent(String::new()));
                ChatMessage {
                    role: msg.role,
                    content: MessageContent::from_parts(parts),
                    options: msg.options,
                }
            })
            .collect();
    }
    messages
        .into_iter()
        .filter_map(|msg| {
            if !msg.content.contains_reasoning_content() {
                return Some(msg);
            }
            let parts: Vec<ContentPart> = msg
                .content
                .into_parts()
                .into_iter()
                .filter(|p| !p.is_reasoning_content())
                .collect();
            if parts.is_empty() {
                return None;
            }
            Some(ChatMessage {
                role: msg.role,
                content: MessageContent::from_parts(parts),
                options: msg.options,
            })
        })
        .collect()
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

/// Rebuilds history so every assistant tool_use is immediately followed by
/// exactly one tool message holding one response per call_id. Responses are
/// pulled from anywhere later (rows interleaved mid-round by concurrent
/// writers land after the round), missing ones get a synthetic error,
/// duplicates are dropped, and responses whose tool_use no longer exists
/// (e.g. summarized away by compaction) become plain user text.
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

/// Merges adjacent user-role messages (a silent-merge interrupt lands one
/// right after another; some providers 400 on that). Tool turns are
/// untouched. Returns the merge count.
pub(in crate::executor) fn coalesce_consecutive_user_messages(
    messages: &mut Vec<ChatMessage>,
) -> usize {
    let before = messages.len();
    // Vec passes the later message first. Move its parts into the first
    // turn (retaining that turn's options) and compact the vector once.
    messages.dedup_by(|later, first| {
        if first.role != ChatRole::User || later.role != ChatRole::User {
            return false;
        }
        first
            .content
            .extend(std::mem::take(&mut later.content).into_parts());
        true
    });
    before - messages.len()
}

#[cfg(test)]
mod tests;
