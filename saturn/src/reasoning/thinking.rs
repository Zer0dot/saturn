use super::{has_protocol, AdapterKind, ChatMessage, ContentPart, ProviderName};
use genai::chat::{ChatRequest, ChatRole, MessageContent};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;

fn native(message: &ChatMessage) -> bool {
    message.role == ChatRole::Assistant
        && has_protocol(
            message,
            json!({"provider": ProviderName::Anthropic, "adapter": AdapterKind::Anthropic}),
        )
}

fn digest(domain: &str, opaque: &str) -> Option<String> {
    (!opaque.is_empty()).then(|| {
        hex::encode(
            Sha256::new()
                .chain_update(domain)
                .chain_update(opaque)
                .finalize(),
        )
    })
}

fn signature(value: &str) -> Option<String> {
    digest("thinking\0", value)
}

fn custom(part: &ContentPart) -> Option<String> {
    let ContentPart::Custom(c) = part else {
        return None;
    };
    match c.typ()? {
        "redacted_thinking" => digest("redacted_thinking\0", c.data["data"].as_str()?),
        "thinking" => signature(c.data["signature"].as_str()?),
        _ => None,
    }
}

// genai pairs by ordinal, falling back to the first tool mirror only
// when there are no explicit signatures. Unpaired sets never reach the wire.
fn paired(parts: &[ContentPart]) -> (bool, Vec<&str>) {
    let mut values: Vec<_> = parts
        .iter()
        .filter_map(ContentPart::as_thought_signature)
        .collect();
    let mirrored = values.is_empty();
    if mirrored {
        if let Some(mirror) = parts.iter().find_map(|part| match part {
            ContentPart::ToolCall(call) => call.thought_signatures.as_ref(),
            _ => None,
        }) {
            values.extend(mirror.iter().map(String::as_str));
        }
    }
    if values.len() != parts.iter().filter(|p| p.is_reasoning_content()).count() {
        values.clear();
    }
    (mirrored, values)
}

// One slot per emitted assistant block, including non-thinking positions.
fn blocks(parts: &[ContentPart]) -> Vec<Option<String>> {
    let (mirrored, values) = paired(parts);
    let mut signed = values.into_iter().map(signature);
    let mut blocks = Vec::new();
    if mirrored {
        blocks.extend(signed.by_ref());
    }
    for part in parts {
        match part {
            ContentPart::ThoughtSignature(_) => blocks.extend(signed.next()),
            // genai sends none of these as a block, so they hold no position.
            ContentPart::Custom(_)
                if super::is_gateway_reasoning(part) || super::is_header(part) => {}
            ContentPart::Custom(_) => blocks.push(custom(part)),
            ContentPart::Text(_) | ContentPart::ToolCall(_) => blocks.push(None),
            ContentPart::Binary(_)
            | ContentPart::ToolResponse(_)
            | ContentPart::ReasoningContent(_) => (),
        }
    }
    blocks
}

pub(crate) fn native_thinking_digests(message: &ChatMessage) -> BTreeSet<String> {
    if !native(message) {
        return BTreeSet::new();
    }
    blocks(message.content.parts())
        .into_iter()
        .flatten()
        .collect()
}

pub(crate) fn exclude_thinking(messages: &mut [ChatMessage], exclusions: &BTreeSet<String>) {
    if exclusions.is_empty() {
        return;
    }
    let excluded = |digest: Option<String>| digest.is_some_and(|d| exclusions.contains(&d));
    for message in messages
        .iter_mut()
        .filter(|m| m.role == ChatRole::Assistant)
    {
        if !native(message) {
            exclude_encrypted(message, excluded);
            continue;
        }
        let (_, values) = paired(message.content.parts());
        let remove: Vec<_> = values.into_iter().map(|s| excluded(signature(s))).collect();
        // Never shorten a malformed mirror into a newly valid signed set.
        let trim_mirrors = !remove.is_empty() || !message.content.contains_reasoning_content();
        let mut reasoning = remove.iter();
        let mut signatures = remove.iter();
        let mut parts = std::mem::take(&mut message.content).into_parts();
        parts.retain_mut(|part| match part {
            ContentPart::ReasoningContent(_) => reasoning.next() != Some(&true),
            ContentPart::ThoughtSignature(_) => signatures.next() != Some(&true),
            ContentPart::Custom(_) => !excluded(custom(part)),
            ContentPart::ToolCall(call) if trim_mirrors => {
                if let Some(mirror) = call.thought_signatures.as_mut().filter(|v| !v.is_empty()) {
                    mirror.retain(|s| !excluded(signature(s)));
                    if mirror.is_empty() {
                        call.thought_signatures = None;
                    }
                }
                true
            }
            _ => true,
        });
        message.content = without_idle_marker(parts);
    }
}

/// `parts`, which keep their provenance only while it says something.
fn without_idle_marker(mut parts: Vec<ContentPart>) -> MessageContent {
    if !parts.iter().any(super::needs_provenance) {
        parts.retain(|part| !super::is_provenance(part));
    }
    MessageContent::from_parts(parts)
}

fn encrypted(value: &str) -> Option<String> {
    digest("reasoning\0", value)
}

/// OpenAI's encrypted reasoning in `parts`, with its copies on tool calls.
fn encrypted_values(parts: &[ContentPart]) -> impl Iterator<Item = &str> {
    parts.iter().flat_map(|part| {
        let copies = part
            .as_tool_call()
            .and_then(|c| c.thought_signatures.as_ref());
        let copies = copies.into_iter().flatten().map(String::as_str);
        part.as_thought_signature().into_iter().chain(copies)
    })
}

/// All reasoning that `chat` replays to OpenAI.
pub(crate) fn encrypted_digests(chat: &ChatRequest) -> BTreeSet<String> {
    let rows = chat.messages.iter().map(|row| row.content.parts());
    rows.flat_map(|parts| encrypted_values(parts))
        .filter_map(encrypted)
        .collect()
}

/// The id of an OpenAI item that no reasoning came before. genai leaves out
/// that of any other item once the reasoning is gone.
pub(crate) fn free_id(part: &ContentPart) -> Option<&str> {
    let header = part.as_custom()?;
    let id = header.openai_resp_item()?["id"].as_str()?;
    header.data.get("reasoning").is_none().then_some(id)
}

fn free_id_digest(part: &ContentPart) -> Option<String> {
    digest("item\0", free_id(part)?)
}

/// Every such id that `chat` replays.
pub(crate) fn free_id_digests(chat: &ChatRequest) -> BTreeSet<String> {
    let parts = chat.messages.iter().flat_map(|row| row.content.parts());
    parts.filter_map(free_id_digest).collect()
}

fn exclude_encrypted(message: &mut ChatMessage, excluded: impl Fn(Option<String>) -> bool) {
    let is_refused = |value: &str| excluded(encrypted(value));
    let parts = message.content.parts();
    if !encrypted_values(parts).any(is_refused)
        && !parts.iter().any(|it| excluded(free_id_digest(it)))
    {
        return;
    }
    let mut parts = std::mem::take(&mut message.content).into_parts();
    parts.retain_mut(|part| {
        let has_refused_id = excluded(free_id_digest(part));
        match part {
            ContentPart::ToolCall(call) => {
                if let Some(copies) = &mut call.thought_signatures {
                    copies.retain(|copy| !is_refused(copy));
                }
                call.thought_signatures.take_if(|copies| copies.is_empty());
            }
            ContentPart::Custom(header) if has_refused_id => {
                let item = header.data["item"].as_object_mut();
                item.map(|item| item.shift_remove("id"));
            }
            _ => {}
        }
        !part.as_thought_signature().is_some_and(is_refused)
    });
    message.content = without_idle_marker(parts);
}

// Paths address the prepared request, after provenance and empty rows are gone.
pub(crate) fn confirmed_drops(chat: &ChatRequest, paths: &[String]) -> Option<BTreeSet<String>> {
    let mut pending: BTreeSet<_> = paths.iter().map(String::as_str).collect();
    let mut seen = BTreeSet::new();
    let mut confirmed = BTreeSet::new();
    let openai_item = |part: &ContentPart| {
        let custom = part.as_custom();
        custom.is_some_and(|custom| custom.openai_resp_item().is_some())
    };
    let messages = chat.messages.iter().filter(|m| match m.role {
        ChatRole::System => false,
        // genai omits a message that has nothing but these.
        _ if !m.content.is_empty() && m.content.parts().iter().all(openai_item) => false,
        // genai omits a tool message only when none of its parts is sendable.
        ChatRole::Tool => m.content.parts().iter().any(|part| match part {
            ContentPart::ToolResponse(_) | ContentPart::Text(_) => true,
            ContentPart::Custom(_) => !super::is_header(part),
            _ => false,
        }),
        _ => true,
    });
    for (i, message) in messages.enumerate() {
        if message.role != ChatRole::Assistant {
            continue;
        }
        for (j, block) in blocks(message.content.parts()).into_iter().enumerate() {
            let Some(digest) = block else { continue };
            let matched = pending.remove(format!("messages.{i}.content.{j}").as_str());
            if !seen.insert(digest.clone()) && (matched || confirmed.contains(&digest)) {
                return None;
            }
            if matched {
                confirmed.insert(digest);
            }
        }
    }
    pending.is_empty().then_some(confirmed)
}

#[cfg(test)]
mod tests;
