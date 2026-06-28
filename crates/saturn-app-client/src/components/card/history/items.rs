//! Data-prep tier for the chat history tab: classifies raw `HistoryEntry`
//! rows and folds them into keyed [`DisplayItem`]s — merging tool call +
//! response pairs, splitting parallel tool calls, and coalescing tool runs —
//! ready for the rendering components in the parent module.

use serde_json::Value;

use crate::helpers::color::user_color;
use crate::helpers::format::truncate_text;
use crate::models::{GraphState, HistoryEntry};

/// Classify a history entry into a chat message kind.
enum MessageKind {
    User,
    Assistant,
    AgentToAgent(String), // agent title or UUID fallback
    ToolUse,              // tool call (Assistant role) or tool result (Tool role)
    System,
    /// Synthetic entries Saturn injects for LLM-context plumbing (notably
    /// `role=User + from=self` messages carrying binary tool results so the
    /// multimodal LLM can see them). They are not real conversation — the
    /// originating tool call already appears in history, and rendering these
    /// as user bubbles misattributes agent-read images to the current user.
    SelfInternal,
}

fn classify_entry(entry: &HistoryEntry, graph: &GraphState) -> MessageKind {
    // System-originated messages (rename notices, callback pings, dispatcher
    // reminders) arrive with role="User" and from="system" — the LLM expects
    // them in the user role, but we should display them as system messages.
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
                // "self" → synthetic entry Saturn injected for LLM-context plumbing.
                // For role=User these are binary-content re-injections (images
                // returned by tools like read_file). Skip — the tool call row
                // already shows the file, rendering as a user bubble misattributes
                // it to the human.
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

/// For an Assistant entry whose content is a mixed array of text parts and
/// tool_call parts, return an Array value containing only the non-empty text
/// parts. Returns None if there's no text content worth rendering.
///
/// This is used to split mixed Assistant+ToolCall entries into two display
/// items: the text/reasoning portion becomes a chat bubble, then the tool call
/// follows as a ToolUseRow. Without this, the "thinking out loud" text *and* the
/// captured `ReasoningContent` an agent emits before calling a tool would be
/// silently dropped (the bubble renders both — see `ChatBubbleAssistant`).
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

/// Join any `ReasoningContent` parts (genai normalizes extended-thinking /
/// `reasoning_content` from Anthropic, Kimi, DeepSeek, etc. into this variant)
/// from an assistant entry's content array. `None` when there's no reasoning.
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
    // Format: "<agent_id>:<title>" — extract the title after the colon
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

/// Strip the Saturn envelope header from message content.
/// Multi-line format: `[timestamp]\nFrom: LABEL (id)\nType: type\n\n<body>`
/// The agent sees this metadata but the visualizer should display only the body.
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

/// Extract the Saturn-assigned `call_id` (e.g. `"bash:0"`) from a tool call or
/// tool response entry's content. Used as the stable unique key for merged
/// ToolUse display items — necessary because timestamp-only keys collide
/// whenever an agent calls multiple tools in the same second.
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

/// Resolve a tool name from a single part: try the field cascade in order,
/// then fall back to the `call_id` prefix (`"bash:0"` → `"bash"`). `None`
/// when neither a name field nor a `call_id` is present.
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

/// Resolve the display name and accent color for a human-sent history entry.
/// Parses the `"user:<uuid>:<display_name>"` multi-user format. Falls back to
/// `sender_info` defaults for the legacy `"user"` sentinel or missing `from`.
fn resolve_user_sender(from: &Option<String>, sender_info: &SenderInfo) -> (String, String) {
    if let Some(ref f) = from {
        // "user:<uuid>:<display_name>" — multi-user format
        if let Some(rest) = f.strip_prefix("user:") {
            if let Some((id, name)) = rest.split_once(':') {
                return (name.to_string(), user_color(id).to_string());
            }
        }
    }
    // Legacy "user" sentinel or missing from → current user defaults
    (
        sender_info.default_name.clone(),
        sender_info.default_color.clone(),
    )
}

/// Display name + accent color for an optimistic ("just sent") bubble. The
/// sender is always the current user, so this mirrors the attribution the
/// finalized self-sent history entry resolves to (`resolve_user_sender`'s
/// default path) — keeping the pre-/post-SSE render visually identical.
pub(super) fn optimistic_sender(sender_info: &SenderInfo) -> (String, String) {
    (
        sender_info.default_name.clone(),
        sender_info.default_color.clone(),
    )
}

/// A display-level item that may merge multiple history entries (e.g. ToolCall + ToolResponse).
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
    /// Run of N≥2 consecutive `ToolUse` items with the same `tool_name`.
    /// Collapsed into one row so iterative agent exploration (Bash×8 etc.)
    /// doesn't push the conversation off-screen. See `coalesce_tool_runs`.
    /// Each child keeps its own per-call key so per-child expand state
    /// piggybacks on the same `expanded_set` the batch row uses for itself.
    ToolUseBatch {
        key: String,
        tool_name: String,
        items: Vec<ToolBatchItem>,
    },
    /// Saturn brief: consecutive *different-named* singleton tool calls
    /// collapse into one muted `· N tool calls · show` summary row. Same-name
    /// runs are already folded into `ToolUseBatch`; this catches the mixed
    /// case so a chain of `bash → read → grep → write` doesn't push the
    /// conversation off-screen either. Produced by
    /// `coalesce_singleton_tool_runs` as a second pass.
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

/// Pre-process history entries into display items, merging consecutive
/// ToolCall (Assistant) + ToolResponse (Tool) entries into a single ToolUse
/// item. Returns each item paired with a unique key suitable for Dioxus's
/// keyed-diff (two items at the same second-precision timestamp would
/// otherwise collide and trip the `keyed siblings must each have a unique
/// key` assertion).
pub(super) fn build_display_items(
    entries: &[HistoryEntry],
    graph: &GraphState,
    sender_info: &SenderInfo,
) -> Vec<(String, DisplayItem)> {
    let raw = build_display_items_raw(entries, graph, sender_info);
    let coalesced = coalesce_tool_runs(raw);
    // Saturn brief: also fold any remaining run of N≥2 *singleton* tool
    // calls (different names) into one muted `· N tool calls · show`
    // summary. Same-name runs were already folded into ToolUseBatch above.
    let coalesced = coalesce_singleton_tool_runs(coalesced);
    // Dedupe keys by suffixing collisions with an incrementing counter. We
    // intentionally keep the first occurrence un-suffixed so that the common
    // case (no collision) produces the same key as before, preserving any
    // expand/collapse state the user had toggled.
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
                    // Mixed-content check: if the Assistant entry also contains
                    // leading text parts (the "thinking out loud" that LLMs emit
                    // before calling a tool), emit those first as a chat bubble.
                    // Without this, that text is silently dropped.
                    if let Some(text_content) = extract_text_parts(&entry.content) {
                        let mut text_entry = entry.clone();
                        text_entry.content = text_content;
                        items.push(DisplayItem::AssistantMsg(text_entry));
                    }

                    // Parallel tool calls: one Assistant entry can carry N
                    // `ToolCall` parts; the matching Tool entry carries N
                    // `ToolResponse` parts. Emit one display row per call,
                    // pairing by `call_id`.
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
                        // Defensive: classify said ToolUse but iter found no
                        // tool_call parts. Fall back to old behavior so the
                        // entry isn't dropped.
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

                            // Match by call_id; fall back to positional pairing
                            // if call_id isn't present on the response.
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
                    // Standalone Tool entry without preceding Assistant call
                    // (orphaned — shouldn't happen often). Could itself carry
                    // multiple `tool_response` parts; emit one row per.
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
                        // "user:<uuid>:<name>" → extract uuid and compare
                        from.strip_prefix("user:")
                            .and_then(|rest| rest.split_once(':'))
                            .map(|(id, _)| id == my_id)
                            .unwrap_or(true) // legacy "user" sentinel = current user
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
            MessageKind::SelfInternal => {} // dropped — see MessageKind::SelfInternal docs
        }
        i += 1;
    }
    items
}

/// Collapse runs of N≥2 consecutive `ToolUse` items with the same `tool_name`
/// into a single `ToolUseBatch`. In-flight items (no `result_entry` yet) join
/// the batch immediately — there's no per-tool live indicator to preserve
/// (the bottom-of-chat "Processing…" pulse handles that), and excluding the
/// tail caused a one-frame flash where a newly-arriving call renders as a
/// singleton before snapping into the batch on result arrival.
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

        // Key off the first item's stable per-call key (call_id + ts, set
        // once when Saturn emits the entry). Including last_ts here would shift
        // the batch's identity every time a new tool joins, collapsing any
        // expand state the user had set on the row.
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

/// Second-pass coalesce: any remaining run of N≥2 *singleton* `ToolUse`
/// items (different names — same-name runs already became `ToolUseBatch`)
/// gets wrapped in a `ToolUseGroup`. Saturn brief: a chain of mixed tools
/// should fold into one `· N tool calls · show` summary so the conversation
/// stays readable.
///
/// `ToolUseBatch` items are *not* swept into groups — each batch already
/// represents a structurally interesting cluster (e.g. "Bash×8"), and
/// wrapping it in another collapse layer would force two clicks to see
/// any individual call.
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
        // Key off the first child's key so the group's expand state survives
        // a new sibling joining the tail (same reasoning as ToolUseBatch).
        let group_key = format!("group-{}", group_items[0].key());

        out.push(DisplayItem::ToolUseGroup {
            key: group_key,
            items: group_items,
        });

        i = run_end + 1;
    }
    out
}

// ── Content-part lookups ────────────────────────────────────────────────

pub(super) fn get_text(value: &Value) -> Option<&str> {
    match value {
        Value::String(s) => Some(s.as_str()),
        Value::Object(map) => map.get("Text").or(map.get("text")).and_then(|v| v.as_str()),
        _ => None,
    }
}

/// Dual-case content-part lookup: genai serializes part keys as PascalCase
/// (`ToolCall`) while older snapshots use snake_case (`tool_call`); both must
/// resolve. Returns every matching part, in order, for Object or Array content.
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

/// First `ToolCall` part only — one Assistant entry can carry multiple when
/// the LLM does parallel tool calls; use `iter_tool_calls` where every part
/// matters.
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

/// All `ToolCall` parts, in order. One Assistant entry can carry multiple
/// when the LLM does parallel tool calls (Claude Sonnet/Opus 4+ routinely);
/// `build_display_items_raw` uses this to emit one row per call.
fn iter_tool_calls(value: &Value) -> Vec<&Value> {
    iter_parts(value, "ToolCall", "tool_call")
}

fn iter_tool_responses(value: &Value) -> Vec<&Value> {
    iter_parts(value, "ToolResponse", "tool_response")
}

/// Build a synthetic single-part content array wrapping one `ToolCall` or
/// `ToolResponse` part, so existing renderers (which already handle Array
/// content via `get_tool_call` / `get_tool_response`) Just Work after a
/// parallel-call entry has been split into per-call display items.
fn wrap_single_part(key: &str, part: &Value) -> Value {
    let mut m = serde_json::Map::new();
    m.insert(key.to_string(), part.clone());
    Value::Array(vec![Value::Object(m)])
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Locks the seamless-swap invariant: an optimistic "just sent" bubble must
    /// derive the same (name, color) as the same user's finalized self-sent
    /// history entry, so replacing one with the other on SSE arrival doesn't
    /// restyle. Covers the multi-user `user:<id>:<name>` format and the legacy
    /// `user` / missing-`from` fallbacks. (The bubble's class-string parity with
    /// `ChatBubbleHuman` is enforced by the rendering code, not this test.)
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
}
