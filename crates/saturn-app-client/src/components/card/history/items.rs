//! Data-prep tier for chat history: classifies raw `HistoryEntry` rows and
//! folds them into keyed [`DisplayItem`]s (merging/splitting tool calls,
//! coalescing tool runs) for the parent module's renderers.

use serde_json::Value;

use crate::helpers::color::user_color;
use crate::helpers::format::truncate_text;
use crate::models::{GraphState, HistoryEntry};

/// Classify a history entry into a chat message kind.
enum MessageKind {
    User,
    Assistant,
    AgentToAgent(String), // agent title or UUID fallback
    ToolUse,              // tool call (Assistant) or tool result (Tool)
    System,
    /// Synthetic entries Saturn injects for LLM-context plumbing (binary tool
    /// results re-injected as `role=User + from=self`). Not real conversation
    /// — rendering as a user bubble would misattribute agent-read images.
    SelfInternal,
}

fn classify_entry(entry: &HistoryEntry, graph: &GraphState) -> MessageKind {
    // role="User"+from="system" (rename/callback/dispatcher notices) render
    // as system messages, not user bubbles, despite the LLM-facing role.
    if matches!(entry.from.as_deref(), Some("system")) {
        return MessageKind::System;
    }
    match entry.role.as_str() {
        "System" => MessageKind::System,
        "Tool" => MessageKind::ToolUse,
        "Assistant" => {
            if has_tool_calls(&entry.content) {
                MessageKind::ToolUse
            } else {
                MessageKind::Assistant
            }
        }
        "User" => {
            if let Some(ref from) = entry.from {
                // "user:<id>:<name>" → human sender (current or other user)
                if from.starts_with("user:") || from == "user" {
                    return MessageKind::User;
                }
                // "self" → synthetic LLM-context entry (e.g. tool-returned
                // images); skip, the tool-call row already renders it.
                if from == "self" {
                    return MessageKind::SelfInternal;
                }
                // Otherwise "<agent_id>:<title>" — agent-to-agent message
                let name = parse_agent_from(from, graph);
                return MessageKind::AgentToAgent(name);
            }
            MessageKind::User
        }
        _ => MessageKind::User,
    }
}

fn has_tool_calls(content: &Value) -> bool {
    get_tool_call(content).is_some()
}

/// Non-empty text/reasoning parts from a mixed Assistant content array, for
/// splitting "thinking out loud" text into a bubble ahead of the tool call.
/// `None` if there's no text content worth rendering.
fn extract_text_parts(content: &Value) -> Option<Value> {
    let arr = content.as_array()?;
    let is_reasoning = |item: &Value| {
        item.get("ReasoningContent")
            .and_then(|v| v.as_str())
            .is_some_and(|s| !s.trim().is_empty())
    };
    let parts: Vec<Value> = arr
        .iter()
        .filter(|item| get_text(item).is_some() || is_reasoning(item))
        .cloned()
        .collect();
    let has_content = parts
        .iter()
        .any(|item| get_text(item).is_some_and(|s| !s.trim().is_empty()) || is_reasoning(item));
    if has_content {
        Some(Value::Array(parts))
    } else {
        None
    }
}

/// Join `ReasoningContent` parts (genai's normalized extended-thinking) from
/// an assistant entry's content array. `None` when there's no reasoning.
pub(super) fn extract_reasoning(content: &Value) -> Option<String> {
    let arr = content.as_array()?;
    let mut out = String::new();
    for item in arr {
        if let Some(s) = item
            .get("ReasoningContent")
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
        {
            if !out.is_empty() {
                out.push_str("\n\n");
            }
            out.push_str(s);
        }
    }
    (!out.is_empty()).then_some(out)
}

/// Parse the `from` field which may be `"<agent_id>:<title>"` or just a UUID.
/// Returns the agent title, falling back to graph lookup or truncated ID.
fn parse_agent_from(from: &str, graph: &GraphState) -> String {
    if let Some((_id, title)) = from.split_once(':') {
        return title.to_string();
    }
    // Fallback: look up UUID in graph nodes
    graph
        .nodes
        .get(from)
        .map(|n| n.title.clone())
        .unwrap_or_else(|| truncate_text(from, 12).to_string())
}

/// Strip the Saturn envelope header (`[timestamp]\nFrom:...\nType:...\n\n<body>`)
/// so the visualizer displays only the body, not the LLM-facing metadata.
pub(super) fn strip_envelope(text: &str) -> &str {
    if !text.starts_with('[') {
        return text;
    }
    // Look for "Type:" line followed by double newline — body starts after
    if let Some(type_pos) = text.find("Type:") {
        let after_type = &text[type_pos..];
        if let Some(body_sep) = after_type.find("\n\n") {
            let body_start = type_pos + body_sep + 2;
            if body_start < text.len() {
                return &text[body_start..];
            }
        }
    }
    text
}

/// Extract the Saturn-assigned `call_id` (e.g. `"bash:0"`), used as the
/// stable key for merged ToolUse items since timestamp-only keys collide
/// when an agent calls multiple tools in the same second.
fn extract_call_id(content: &Value) -> Option<String> {
    if let Some(id) = get_tool_call(content)
        .and_then(|v| v.get("call_id"))
        .and_then(|c| c.as_str())
    {
        return Some(id.to_string());
    }
    get_tool_response(content)
        .and_then(|v| v.get("call_id"))
        .and_then(|c| c.as_str())
        .map(|s| s.to_string())
}

/// Name fields probed on tool-call parts, in priority order.
const CALL_NAME_FIELDS: &[&str] = &["fn_name", "name", "function", "function_name", "tool_name"];
/// Name fields probed on tool-response parts, in priority order.
const RESPONSE_NAME_FIELDS: &[&str] = &["fn_name", "name", "tool_name"];

/// Resolve a tool name via the field cascade, falling back to the call_id
/// prefix (`"bash:0"` → `"bash"`). `None` if neither is present.
fn tool_name_from_fields(part: &Value, fields: &[&str]) -> Option<String> {
    if let Some(n) = fields
        .iter()
        .find_map(|f| part.get(*f).and_then(|v| v.as_str()))
    {
        return Some(n.to_string());
    }
    let call_id = part.get("call_id").and_then(|c| c.as_str())?;
    Some(match call_id.rsplit_once(':') {
        Some((name, _)) => name.to_string(),
        None => call_id.to_string(),
    })
}

/// Extract the tool function name from a tool call or tool response entry's content.
fn extract_tool_name(content: &Value) -> String {
    if let Some(n) = get_tool_call(content).and_then(|v| tool_name_from_fields(v, CALL_NAME_FIELDS))
    {
        return n;
    }
    if let Some(n) =
        get_tool_response(content).and_then(|v| tool_name_from_fields(v, RESPONSE_NAME_FIELDS))
    {
        return n;
    }
    "tool".to_string()
}

/// Tool name from a single `tool_call` part (not a full content value).
fn tool_name_from_part(part: &Value) -> String {
    tool_name_from_fields(part, CALL_NAME_FIELDS).unwrap_or_else(|| "tool".to_string())
}

/// Pre-resolved info about the current human sender(s). Built once per render
/// from `CurrentUserState` context and threaded into `build_display_items`.
pub(super) struct SenderInfo {
    pub(super) default_name: String,
    pub(super) default_color: String,
    pub(super) current_user_id: Option<String>,
}

/// True iff a history `from` (`user:<id>[:<name>]`) belongs to `my_id`. Matches
/// the id as a prefix, not a first-`:` split, because a namespaced id
/// (`<provider>:<sub>`) itself contains `:`.
fn from_is_current_user(from: &str, my_id: &str) -> bool {
    match from.strip_prefix("user:") {
        Some(rest) => rest == my_id || rest.strip_prefix(my_id).is_some_and(|r| r.starts_with(':')),
        None => false,
    }
}

/// Resolve the display name and accent color for a human-sent history entry.
/// Self entries (incl. namespaced `<provider>:<sub>` ids) use the authoritative
/// current-user name+color; other users fall back to a best-effort parse of the
/// `"user:<id>:<display_name>"` format.
fn resolve_user_sender(from: &Option<String>, sender_info: &SenderInfo) -> (String, String) {
    if let Some(ref f) = from {
        if let Some(my_id) = &sender_info.current_user_id {
            if f == "user" || from_is_current_user(f, my_id) {
                return (
                    sender_info.default_name.clone(),
                    sender_info.default_color.clone(),
                );
            }
        }
        if let Some((id, name)) = f.strip_prefix("user:").and_then(|r| r.split_once(':')) {
            return (name.to_string(), user_color(id).to_string());
        }
    }
    (
        sender_info.default_name.clone(),
        sender_info.default_color.clone(),
    )
}

/// Name + color for an optimistic "just sent" bubble — mirrors
/// `resolve_user_sender`'s default path so pre-/post-SSE render matches.
pub(super) fn optimistic_sender(sender_info: &SenderInfo) -> (String, String) {
    (
        sender_info.default_name.clone(),
        sender_info.default_color.clone(),
    )
}

/// Display-level item, may merge multiple history entries (e.g. tool call + response).
#[derive(Clone, PartialEq)]
pub(super) enum DisplayItem {
    UserMsg {
        entry: HistoryEntry,
        sender_name: String,
        sender_color: String,
        is_me: bool,
    },
    AssistantMsg(HistoryEntry),
    ToolUse {
        key: String,
        tool_name: String,
        call_entry: Option<HistoryEntry>,
        result_entry: Option<HistoryEntry>,
    },
    /// Run of N≥2 consecutive same-named `ToolUse` items, collapsed into one
    /// row (see `coalesce_tool_runs`). Each child keeps its own key so
    /// per-child expand state piggybacks on the batch's `expanded_set`.
    ToolUseBatch {
        key: String,
        tool_name: String,
        items: Vec<ToolBatchItem>,
    },
    /// Consecutive *different-named* singleton tool calls collapsed into one
    /// muted "· N tool calls · show" row (second pass; same-name runs became
    /// `ToolUseBatch`). Produced by `coalesce_singleton_tool_runs`.
    ToolUseGroup {
        key: String,
        items: Vec<DisplayItem>, // each is a ToolUse singleton
    },
    SystemMsg(HistoryEntry),
    AgentMsg(HistoryEntry, String), // entry + agent name
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct ToolBatchItem {
    pub(super) key: String,
    pub(super) call_entry: Option<HistoryEntry>,
    pub(super) result_entry: Option<HistoryEntry>,
}

impl DisplayItem {
    fn key(&self) -> String {
        match self {
            Self::UserMsg { entry: e, .. } | Self::AssistantMsg(e) | Self::SystemMsg(e) => {
                format!("{}", e.created_at as i64)
            }
            Self::ToolUse { key, .. }
            | Self::ToolUseBatch { key, .. }
            | Self::ToolUseGroup { key, .. } => key.clone(),
            Self::AgentMsg(e, _) => format!("{}", e.created_at as i64),
        }
    }

    /// Stable integer timestamp used for the DOM `id` on entry wrappers.
    /// Scroll-to-entry looks this up via `getElementById`.
    pub(super) fn timestamp_id(&self) -> i64 {
        match self {
            Self::UserMsg { entry: e, .. } | Self::AssistantMsg(e) | Self::SystemMsg(e) => {
                e.created_at as i64
            }
            Self::ToolUse {
                call_entry,
                result_entry,
                ..
            } => call_entry
                .as_ref()
                .or(result_entry.as_ref())
                .map(|e| e.created_at as i64)
                .unwrap_or(0),
            Self::ToolUseBatch { items, .. } => items
                .first()
                .and_then(|i| i.call_entry.as_ref().or(i.result_entry.as_ref()))
                .map(|e| e.created_at as i64)
                .unwrap_or(0),
            Self::ToolUseGroup { items, .. } => {
                items.first().map(|i| i.timestamp_id()).unwrap_or(0)
            }
            Self::AgentMsg(e, _) => e.created_at as i64,
        }
    }
}

/// Pre-process history entries into keyed display items, merging ToolCall +
/// ToolResponse pairs into one ToolUse. Keys must be unique for Dioxus's
/// keyed diff — same-second timestamps would otherwise collide.
pub(super) fn build_display_items(
    entries: &[HistoryEntry],
    graph: &GraphState,
    sender_info: &SenderInfo,
) -> Vec<(String, DisplayItem)> {
    let raw = build_display_items_raw(entries, graph, sender_info);
    let coalesced = coalesce_tool_runs(raw);
    // Also fold remaining runs of N≥2 different-named singleton tool calls
    // into a muted summary row (same-name runs already became ToolUseBatch).
    let coalesced = coalesce_singleton_tool_runs(coalesced);
    // Suffix key collisions with a counter; keep first occurrence unsuffixed
    // so the no-collision case preserves any expand/collapse state.
    let mut seen: std::collections::HashMap<String, u32> = std::collections::HashMap::new();
    coalesced
        .into_iter()
        .map(|item| {
            let base = item.key();
            let count = seen.entry(base.clone()).or_insert(0);
            let key = if *count == 0 {
                base
            } else {
                format!("{base}#{count}")
            };
            *count += 1;
            (key, item)
        })
        .collect()
}

fn build_display_items_raw(
    entries: &[HistoryEntry],
    graph: &GraphState,
    sender_info: &SenderInfo,
) -> Vec<DisplayItem> {
    let mut items = Vec::new();
    let mut i = 0;
    while i < entries.len() {
        let entry = &entries[i];
        let kind = classify_entry(entry, graph);
        match kind {
            MessageKind::ToolUse => {
                let ts_i64 = entry.created_at as i64;
                let is_call = entry.role == "Assistant";
                if is_call {
                    // Leading text before a tool call ("thinking out loud") is emitted
                    // first as a chat bubble, or it would be silently dropped.
                    if let Some(text_content) = extract_text_parts(&entry.content) {
                        let mut text_entry = entry.clone();
                        text_entry.content = text_content;
                        items.push(DisplayItem::AssistantMsg(text_entry));
                    }

                    // Parallel tool calls: one Assistant entry may carry N ToolCall parts,
                    // paired with the Tool entry's N ToolResponse parts by call_id.
                    let calls = iter_tool_calls(&entry.content);
                    let next = entries.get(i + 1);
                    let has_result = next.is_some_and(|n| n.role == "Tool");
                    let responses: Vec<&Value> = if has_result {
                        iter_tool_responses(&next.unwrap().content)
                    } else {
                        Vec::new()
                    };
                    let response_by_id: std::collections::HashMap<String, &Value> = responses
                        .iter()
                        .filter_map(|v| {
                            v.get("call_id")
                                .and_then(|c| c.as_str())
                                .map(|id| (id.to_string(), *v))
                        })
                        .collect();

                    if calls.is_empty() {
                        // Defensive fallback: classified as ToolUse but no
                        // tool_call parts found; don't drop the entry.
                        let tool_name = extract_tool_name(&entry.content);
                        let call_id = extract_call_id(&entry.content)
                            .unwrap_or_else(|| format!("ts{ts_i64}-{i}"));
                        items.push(DisplayItem::ToolUse {
                            key: format!("tool-{call_id}-{ts_i64}"),
                            tool_name,
                            call_entry: Some(entry.clone()),
                            result_entry: next.cloned(),
                        });
                    } else {
                        for (idx, call_part) in calls.iter().enumerate() {
                            let call_part = *call_part;
                            let call_id = call_part
                                .get("call_id")
                                .and_then(|c| c.as_str())
                                .map(|s| s.to_string())
                                .unwrap_or_else(|| format!("ts{ts_i64}-{i}-{idx}"));
                            let unique_key = format!("tool-{call_id}-{ts_i64}");
                            let tool_name = tool_name_from_part(call_part);

                            // Match by call_id, falling back to positional pairing.
                            let matched = response_by_id
                                .get(&call_id)
                                .copied()
                                .or_else(|| responses.get(idx).copied());

                            let mut call_entry = entry.clone();
                            call_entry.content = wrap_single_part("ToolCall", call_part);

                            let result_entry = matched.map(|resp| {
                                let mut e = next.unwrap().clone();
                                e.content = wrap_single_part("ToolResponse", resp);
                                e
                            });

                            items.push(DisplayItem::ToolUse {
                                key: unique_key,
                                tool_name,
                                call_entry: Some(call_entry),
                                result_entry,
                            });
                        }
                    }

                    if has_result {
                        i += 2;
                        continue;
                    }
                } else {
                    // Orphaned standalone Tool entry (no preceding Assistant
                    // call); may carry multiple tool_response parts.
                    let responses = iter_tool_responses(&entry.content);
                    if responses.is_empty() {
                        let tool_name = extract_tool_name(&entry.content);
                        let call_id = extract_call_id(&entry.content)
                            .unwrap_or_else(|| format!("ts{ts_i64}-{i}"));
                        items.push(DisplayItem::ToolUse {
                            key: format!("tool-{call_id}-{ts_i64}"),
                            tool_name,
                            call_entry: None,
                            result_entry: Some(entry.clone()),
                        });
                    } else {
                        for (idx, resp_part) in responses.iter().enumerate() {
                            let resp_part = *resp_part;
                            let call_id = resp_part
                                .get("call_id")
                                .and_then(|c| c.as_str())
                                .map(|s| s.to_string())
                                .unwrap_or_else(|| format!("ts{ts_i64}-{i}-{idx}"));
                            let tool_name = call_id
                                .rsplit_once(':')
                                .map(|(name, _)| name.to_string())
                                .unwrap_or_else(|| "tool".to_string());
                            let mut result_entry = entry.clone();
                            result_entry.content = wrap_single_part("ToolResponse", resp_part);
                            items.push(DisplayItem::ToolUse {
                                key: format!("tool-{call_id}-{ts_i64}"),
                                tool_name,
                                call_entry: None,
                                result_entry: Some(result_entry),
                            });
                        }
                    }
                }
            }
            MessageKind::User => {
                let (name, color) = resolve_user_sender(&entry.from, sender_info);
                let is_me = match (&sender_info.current_user_id, &entry.from) {
                    (Some(my_id), Some(from)) => {
                        from == "user" || from_is_current_user(from, my_id)
                    }
                    _ => true, // no current user or no from → assume self
                };
                items.push(DisplayItem::UserMsg {
                    entry: entry.clone(),
                    sender_name: name,
                    sender_color: color,
                    is_me,
                });
            }
            MessageKind::Assistant => items.push(DisplayItem::AssistantMsg(entry.clone())),
            MessageKind::System => items.push(DisplayItem::SystemMsg(entry.clone())),
            MessageKind::AgentToAgent(name) => {
                items.push(DisplayItem::AgentMsg(entry.clone(), name))
            }
            MessageKind::SelfInternal => {} // dropped — synthetic, not real conversation
        }
        i += 1;
    }
    items
}

/// Collapse N≥2 consecutive same-named `ToolUse` items into one
/// `ToolUseBatch`. In-flight items (no result yet) join immediately to
/// avoid a one-frame flash before snapping into the batch.
fn coalesce_tool_runs(items: Vec<DisplayItem>) -> Vec<DisplayItem> {
    let mut out: Vec<DisplayItem> = Vec::with_capacity(items.len());
    let mut i = 0;
    while i < items.len() {
        let DisplayItem::ToolUse {
            tool_name: run_name,
            ..
        } = &items[i]
        else {
            out.push(items[i].clone());
            i += 1;
            continue;
        };

        let run_name = run_name.clone();
        let mut run_end = i;
        while run_end + 1 < items.len() {
            match &items[run_end + 1] {
                DisplayItem::ToolUse { tool_name, .. } if *tool_name == run_name => {
                    run_end += 1;
                }
                _ => break,
            }
        }

        let batch_len = run_end - i + 1;
        if batch_len < 2 {
            out.push(items[i].clone());
            i += 1;
            continue;
        }

        let mut batch_items: Vec<ToolBatchItem> = Vec::with_capacity(batch_len);
        for it in &items[i..=run_end] {
            if let DisplayItem::ToolUse {
                key,
                call_entry,
                result_entry,
                ..
            } = it
            {
                batch_items.push(ToolBatchItem {
                    key: key.clone(),
                    call_entry: call_entry.clone(),
                    result_entry: result_entry.clone(),
                });
            }
        }

        // Key off the first item's stable call_id+ts key; including the last
        // timestamp would shift identity as new tools join, losing expand state.
        let batch_key = batch_items
            .first()
            .map(|x| format!("batch-{run_name}-{}", x.key))
            .unwrap_or_else(|| format!("batch-{run_name}"));

        out.push(DisplayItem::ToolUseBatch {
            key: batch_key,
            tool_name: run_name,
            items: batch_items,
        });

        i = run_end + 1;
    }
    out
}

/// Second pass: wraps remaining runs of N≥2 differently-named singleton
/// `ToolUse` items into a `ToolUseGroup` summary. `ToolUseBatch` items are
/// excluded to avoid forcing two clicks to see an individual call.
fn coalesce_singleton_tool_runs(items: Vec<DisplayItem>) -> Vec<DisplayItem> {
    let mut out: Vec<DisplayItem> = Vec::with_capacity(items.len());
    let mut i = 0;
    while i < items.len() {
        if !matches!(items[i], DisplayItem::ToolUse { .. }) {
            out.push(items[i].clone());
            i += 1;
            continue;
        }

        let mut run_end = i;
        while run_end + 1 < items.len() && matches!(items[run_end + 1], DisplayItem::ToolUse { .. })
        {
            run_end += 1;
        }

        let run_len = run_end - i + 1;
        if run_len < 2 {
            out.push(items[i].clone());
            i += 1;
            continue;
        }

        let group_items: Vec<DisplayItem> = items[i..=run_end].to_vec();
        // Key off the first child so expand state survives new siblings joining.
        let group_key = format!("group-{}", group_items[0].key());

        out.push(DisplayItem::ToolUseGroup {
            key: group_key,
            items: group_items,
        });

        i = run_end + 1;
    }
    out
}

pub(super) fn get_text(value: &Value) -> Option<&str> {
    match value {
        Value::String(s) => Some(s.as_str()),
        Value::Object(map) => map.get("Text").or(map.get("text")).and_then(|v| v.as_str()),
        _ => None,
    }
}

/// Dual-case part lookup: genai serializes PascalCase (`ToolCall`) while
/// older snapshots use snake_case; returns every matching part, in order.
fn iter_parts<'a>(value: &'a Value, pascal: &str, snake: &str) -> Vec<&'a Value> {
    match value {
        Value::Object(map) => map
            .get(pascal)
            .or(map.get(snake))
            .map(|v| vec![v])
            .unwrap_or_default(),
        Value::Array(arr) => arr
            .iter()
            .filter_map(|item| {
                item.as_object()
                    .and_then(|m| m.get(pascal).or(m.get(snake)))
            })
            .collect(),
        _ => Vec::new(),
    }
}

/// First `ToolCall` part only; use `iter_tool_calls` when parallel calls matter.
pub(super) fn get_tool_call(value: &Value) -> Option<&Value> {
    iter_parts(value, "ToolCall", "tool_call")
        .into_iter()
        .next()
}

/// First `ToolResponse` part only — see `get_tool_call`.
pub(super) fn get_tool_response(value: &Value) -> Option<&Value> {
    iter_parts(value, "ToolResponse", "tool_response")
        .into_iter()
        .next()
}

/// All `ToolCall` parts, in order — one Assistant entry may carry several on
/// parallel tool calls; `build_display_items_raw` emits one row per call.
fn iter_tool_calls(value: &Value) -> Vec<&Value> {
    iter_parts(value, "ToolCall", "tool_call")
}

fn iter_tool_responses(value: &Value) -> Vec<&Value> {
    iter_parts(value, "ToolResponse", "tool_response")
}

/// Wrap one ToolCall/ToolResponse part as a synthetic single-part content
/// array so existing Array-content renderers work on split parallel calls.
fn wrap_single_part(key: &str, part: &Value) -> Value {
    let mut m = serde_json::Map::new();
    m.insert(key.to_string(), part.clone());
    Value::Array(vec![Value::Object(m)])
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Locks the seamless-swap invariant: optimistic "just sent" bubble and
    /// finalized self-sent entry must resolve to the same (name, color), so
    /// SSE replacement doesn't restyle. Covers multi-user and legacy formats.
    #[test]
    fn optimistic_sender_matches_finalized_self_sent_attribution() {
        let info = SenderInfo {
            default_name: "Ada".to_string(),
            default_color: user_color("u-1").to_string(),
            current_user_id: Some("u-1".to_string()),
        };
        let optimistic = optimistic_sender(&info);

        // Finalized self-sent entry returns as "user:<id>:<name>".
        let finalized = resolve_user_sender(&Some("user:u-1:Ada".to_string()), &info);
        assert_eq!(optimistic, finalized);

        // Legacy "user" sentinel and missing `from` resolve identically too.
        assert_eq!(
            optimistic,
            resolve_user_sender(&Some("user".to_string()), &info)
        );
        assert_eq!(optimistic, resolve_user_sender(&None, &info));

        assert_eq!(
            optimistic,
            ("Ada".to_string(), user_color("u-1").to_string())
        );
    }

    /// Regression: a namespaced `<provider>:<sub>` id contains ':', so the old
    /// first-`:` split mis-read it as another user (left-aligned, garbled name).
    #[test]
    fn namespaced_identity_resolves_as_self() {
        let info = SenderInfo {
            default_name: "Ada".to_string(),
            default_color: user_color("google:112").to_string(),
            current_user_id: Some("google:112".to_string()),
        };
        // display_name in the `from` is itself the namespaced identity.
        let from = "user:google:112:google:112";
        assert!(from_is_current_user(from, "google:112"));
        assert_eq!(
            resolve_user_sender(&Some(from.to_string()), &info),
            ("Ada".to_string(), user_color("google:112").to_string())
        );
        // A different user's namespaced id is NOT me.
        assert!(!from_is_current_user(
            "user:google:999:google:999",
            "google:112"
        ));
        // Prefix-but-not-a-segment must not false-match (google:1120 vs google:112).
        assert!(!from_is_current_user("user:google:1120:x", "google:112"));
    }
}
