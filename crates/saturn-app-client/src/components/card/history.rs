use dioxus::prelude::*;
use serde_json::Value;
use wasm_bindgen::closure::Closure;
use wasm_bindgen::JsCast;

use crate::helpers::color::user_color;
use crate::helpers::files::{parse_file_markers, parse_file_refs, FileMarkerToken};
use crate::helpers::format::{relative_time, truncate_text};
use crate::helpers::hooks::use_tick;
use crate::helpers::markdown::render_markdown;
use crate::helpers::typewriter::{start_typewriter, TypewriterSignals};
use crate::models::{
    CurrentUserState, FilesState, GraphState, HistoryEntry, HistoryStreamState, PendingSendsState,
    SimState, StreamingState, ToastState, UiState,
};
use crate::net::api;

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
fn extract_reasoning(content: &Value) -> Option<String> {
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
fn strip_envelope(text: &str) -> &str {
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

/// Extract the tool function name from a tool call or tool response entry's content.
fn extract_tool_name(content: &Value) -> String {
    if let Some(v) = get_tool_call(content) {
        let name = v
            .get("fn_name")
            .or(v.get("name"))
            .or(v.get("function"))
            .or(v.get("function_name"))
            .or(v.get("tool_name"))
            .and_then(|n| n.as_str());
        if let Some(n) = name {
            return n.to_string();
        }
        if let Some(call_id) = v.get("call_id").and_then(|c| c.as_str()) {
            if let Some((name, _)) = call_id.rsplit_once(':') {
                return name.to_string();
            }
            return call_id.to_string();
        }
    }
    if let Some(v) = get_tool_response(content) {
        let name = v
            .get("fn_name")
            .or(v.get("name"))
            .or(v.get("tool_name"))
            .and_then(|n| n.as_str());
        if let Some(n) = name {
            return n.to_string();
        }
        if let Some(call_id) = v.get("call_id").and_then(|c| c.as_str()) {
            if let Some((name, _)) = call_id.rsplit_once(':') {
                return name.to_string();
            }
            return call_id.to_string();
        }
    }
    "tool".to_string()
}

/// Pre-resolved info about the current human sender(s). Built once per render
/// from `CurrentUserState` context and threaded into `build_display_items`.
struct SenderInfo {
    default_name: String,
    default_color: String,
    current_user_id: Option<String>,
}

/// Resolve the display name and accent color for a human-sent history entry.
/// Parses the `"user:<uuid>:<display_name>"` format from Saturn Phase 0.3+.
/// Falls back to `sender_info` defaults for the legacy `"user"` sentinel or
/// missing `from`.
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

/// A display-level item that may merge multiple history entries (e.g. ToolCall + ToolResponse).
#[derive(Clone, PartialEq)]
enum DisplayItem {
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
struct ToolBatchItem {
    key: String,
    call_entry: Option<HistoryEntry>,
    result_entry: Option<HistoryEntry>,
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
    fn timestamp_id(&self) -> i64 {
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
fn build_display_items(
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

#[component]
pub fn HistoryView(agent_id: String) -> Element {
    let sim = use_context::<Signal<SimState>>();
    let graph = use_context::<Signal<GraphState>>();
    let mut files_state = use_context::<Signal<FilesState>>();
    let mut ui = use_context::<Signal<UiState>>();
    let mut pending_sends = use_context::<Signal<PendingSendsState>>();
    let batch_size = sim.read().params.history_batch_size;

    let mut entries = use_signal(Vec::<HistoryEntry>::new);
    let mut offset = use_signal(|| 0u32);
    let mut all_loaded = use_signal(|| false);
    let mut loading = use_signal(|| false);
    let mut initial_loaded = use_signal(|| false);
    let mut needs_scroll_bottom = use_signal(|| false);
    let mut history_stream = use_context::<Signal<HistoryStreamState>>();
    let mut is_at_bottom = use_signal(|| true);
    let mut current_agent = use_signal(String::new);
    let mut last_invalidation = use_signal(|| 0u64);
    let scroll_id = format!("history-scroll-{}", agent_id);
    let streaming = use_context::<Signal<StreamingState>>();
    let mut toasts = use_context::<Signal<ToastState>>();
    // Two-buffer typewriter model: `stream_target` holds the full accumulated
    // SSE text; `stream_visible_len` (in chars) drives what the bubble renders.
    // `typewriter_anim_id` is the generation-counter cancellation token for
    // the rAF loop in `helpers::typewriter`.
    let mut stream_target = use_signal(|| Option::<String>::None);
    let mut stream_visible_len = use_signal(|| 0usize);
    let mut typewriter_anim_id = use_signal(|| Option::<u64>::None);
    let mut last_pending_count = use_signal(|| 0usize);
    // Track which entries are expanded (tool calls, tool responses, agent messages)
    let mut expanded_set = use_signal(std::collections::HashSet::<String>::new);

    let tick = use_tick(10_000);

    let mut reset_view_state = move || {
        entries.set(Vec::new());
        offset.set(0);
        all_loaded.set(false);
        loading.set(false);
        initial_loaded.set(false);
        needs_scroll_bottom.set(false);
        is_at_bottom.set(true);
        last_pending_count.set(0);
        stream_target.set(None);
        stream_visible_len.set(0);
        typewriter_anim_id.set(None);
        expanded_set.set(std::collections::HashSet::new());
    };

    // Reset state when agent changes (component is reused, not remounted)
    if *current_agent.read() != agent_id {
        current_agent.set(agent_id.clone());
        reset_view_state();
        // Baseline the invalidation counter so we don't refetch-loop on a
        // pre-existing bump that belongs to the old agent.
        last_invalidation.set(
            history_stream
                .read()
                .invalidations
                .get(&agent_id)
                .copied()
                .unwrap_or(0),
        );
    }

    // Watch for structural history rewrites (compaction today). On bump,
    // reset and let `use_resource` below re-fetch fresh history from REST.
    let aid_invalidation = agent_id.clone();
    use_effect(move || {
        let current = history_stream
            .read()
            .invalidations
            .get(&aid_invalidation)
            .copied()
            .unwrap_or(0);
        if current > last_invalidation() {
            last_invalidation.set(current);
            reset_view_state();
        }
    });

    // Initial fetch (re-runs when current_agent changes)
    let _initial = use_resource(move || {
        let id = current_agent.read().clone();
        async move {
            // Local drafts have no server-side history; skip the fetch (a draft
            // can now reach the Chat tab before it's persisted).
            if id.is_empty() || id.starts_with("local-") || initial_loaded() {
                return;
            }
            loading.set(true);
            match api::fetch_history(&id, batch_size, 0).await {
                Ok(mut batch) => {
                    if (batch.len() as u32) < batch_size {
                        all_loaded.set(true);
                    }
                    // Backfill pass: atomically drain any SSE entries that
                    // arrived for this agent while REST was in flight. Drop
                    // duplicates that REST already returned. This closes the
                    // race where tab-switch + return would lose entries whose
                    // SSE event outran their REST persistence.
                    let pending = history_stream.write().take(&id);
                    for entry in pending {
                        if !batch.contains(&entry) {
                            batch.push(entry);
                        }
                    }
                    // Scan fetched entries for file markers and populate the
                    // global FilesState. The SSE path handles live entries;
                    // this covers pre-session history when the card is opened.
                    {
                        let mut fs = files_state.write();
                        for entry in &batch {
                            for fr in parse_file_refs(entry, &id) {
                                fs.insert_unique(fr);
                            }
                        }
                    }
                    let len = batch.len() as u32;
                    entries.set(batch);
                    offset.set(len);
                    initial_loaded.set(true);
                    needs_scroll_bottom.set(true);
                }
                Err(e) => {
                    crate::helpers::errors::report_api_error(&mut toasts, "Load chat history", e);
                }
            }
            loading.set(false);
        }
    });

    // Scroll to bottom after browser layout via requestAnimationFrame.
    // use_effect fires after Dioxus's vdom commit but before browser layout,
    // so scrollHeight isn't accurate yet. rAF defers to after layout/paint.
    let scroll_id_effect = scroll_id.clone();
    use_effect(move || {
        if needs_scroll_bottom() {
            needs_scroll_bottom.set(false);
            let sid = scroll_id_effect.clone();
            let cb = Closure::once(move || {
                scroll_to_bottom(&sid);
            });
            let window = web_sys::window().unwrap();
            let _ = window.request_animation_frame(cb.as_ref().unchecked_ref());
            cb.forget();
        }
    });

    // Watch for a scroll-to-entry request from the Files panel (or elsewhere).
    // When `ui.scroll_target` matches this agent AND the entry is in the currently
    // loaded batch, scroll the entry into view via its DOM id. The entry rendering
    // below tags each wrapper with `history-entry-{ts}`.
    let aid_scroll_target = agent_id.clone();
    use_effect(move || {
        let target = ui.read().scroll_target.clone();
        let Some((tgt_agent, tgt_ts)) = target else {
            return;
        };
        if tgt_agent != aid_scroll_target || !initial_loaded() {
            return;
        }
        let tgt_ts_i64 = tgt_ts as i64;
        let has = entries
            .read()
            .iter()
            .any(|e| (e.created_at as i64) == tgt_ts_i64);
        if !has {
            // Not in the loaded batch — clear the target and give up for now
            // (deferred: fetch-backward loop until found).
            ui.write().scroll_target = None;
            return;
        }
        let element_id = format!("history-entry-{tgt_ts_i64}");
        let cb = Closure::once(move || {
            if let Some(win) = web_sys::window() {
                if let Some(doc) = win.document() {
                    if let Some(el) = doc.get_element_by_id(&element_id) {
                        // Align to bottom — chat scrolls top→down newest-last,
                        // and a "Jump to message" lands on the file-attachment
                        // marker which is naturally at the bottom of its
                        // message bubble. Aligning to top would push the
                        // marker below the visible window.
                        el.scroll_into_view_with_bool(false);
                    }
                }
            }
        });
        if let Some(window) = web_sys::window() {
            let _ = window.request_animation_frame(cb.as_ref().unchecked_ref());
        }
        cb.forget();
        // Clear the target so we don't re-scroll on every re-render
        ui.write().scroll_target = None;
    });

    // Consolidated stream/drain/scroll effect. Three operations share this
    // effect because all three converge on the same outputs (entries +
    // local_stream_text + needs_scroll_bottom). Each branch is a no-op when
    // its own input hasn't changed, so re-firing on any subscribed signal is
    // harmless. The drain branch's clears of local_stream_text/last_stream_len
    // happen *before* the stream-shadow branch reads `streaming.streams` so a
    // stream_end + history_appended pair swaps atomically without a flash.
    let aid_effect = agent_id.clone();
    use_effect(move || {
        // Drain branch: SSE buffer → entries.
        if initial_loaded() && history_stream.read().has_pending(&aid_effect) {
            let pending = history_stream.write().take(&aid_effect);
            if !pending.is_empty() {
                let current = entries.read().clone();
                let fresh: Vec<HistoryEntry> = pending
                    .into_iter()
                    .filter(|entry| !current.contains(entry))
                    .collect();
                if !fresh.is_empty() {
                    let user_msg_count = fresh
                        .iter()
                        .filter(|e| e.from.as_deref().is_some_and(|f| f.starts_with("user")))
                        .count();
                    if user_msg_count > 0 {
                        let mut ps = pending_sends.write();
                        for _ in 0..user_msg_count {
                            if let Some(idx) =
                                ps.messages.iter().position(|(id, _)| id == &aid_effect)
                            {
                                ps.messages.remove(idx);
                            }
                        }
                    }

                    let new_count = fresh.len() as u32;
                    entries.write().extend(fresh);
                    offset.set(offset() + new_count);
                    // Atomic swap: finalized entry replaces the streaming
                    // bubble. Clearing `typewriter_anim_id` here cancels any
                    // in-flight rAF loop on its next tick.
                    stream_target.set(None);
                    stream_visible_len.set(0);
                    typewriter_anim_id.set(None);
                    if is_at_bottom() {
                        needs_scroll_bottom.set(true);
                    }
                }
            }
        }

        // Stream-shadow branch: global streaming text → local target. We track
        // the *target* (full accumulated text); the typewriter rAF loop
        // controls how fast `stream_visible_len` chases it. Snap mode (toggle
        // off) is handled by jumping `visible_len` straight to the end.
        let text = streaming.read().streams.get(&aid_effect).cloned();
        if let Some(ref t) = text {
            let new_total_chars = t.chars().count();
            let prev_total_chars = stream_target
                .read()
                .as_ref()
                .map(|s| s.chars().count())
                .unwrap_or(0);
            if new_total_chars != prev_total_chars {
                stream_target.set(Some(t.clone()));
                let enabled = ui.read().typewriter_enabled;
                if !enabled {
                    stream_visible_len.set(new_total_chars);
                    if new_total_chars > prev_total_chars && is_at_bottom() {
                        needs_scroll_bottom.set(true);
                    }
                } else if typewriter_anim_id.read().is_none() {
                    // No loop running — kick one off. The loop self-bails on
                    // catch-up or when `typewriter_anim_id` flips to None.
                    start_typewriter(
                        TypewriterSignals {
                            streaming,
                            ui,
                            stream_target,
                            visible_len: stream_visible_len,
                            anim_id: typewriter_anim_id,
                            needs_scroll: needs_scroll_bottom,
                            is_at_bottom,
                        },
                        aid_effect.clone(),
                    );
                }
                // If a loop is already running, it picks up the new target
                // length on its next tick — nothing else to do here.
            }
        }

        // Pending-sends branch: scroll only on a *change* in pending count
        // for this agent. Without the tracker, every consolidated re-fire
        // (e.g. each streaming chunk) would re-write `needs_scroll_bottom`,
        // self-triggering against the scroll effect.
        let pending_count = pending_sends
            .read()
            .messages
            .iter()
            .filter(|(id, _)| id == &aid_effect)
            .count();
        let prev_pending = last_pending_count();
        if pending_count != prev_pending {
            last_pending_count.set(pending_count);
            if pending_count > prev_pending && is_at_bottom() {
                needs_scroll_bottom.set(true);
            }
        }
    });

    let aid2 = agent_id.clone();
    let scroll_id_scroll = scroll_id.clone();
    let onscroll = move |_evt: Event<ScrollData>| {
        // Check scroll position
        let window = web_sys::window().unwrap();
        let document = window.document().unwrap();
        if let Some(el) = document.get_element_by_id(&scroll_id_scroll) {
            let scroll_top = el.scroll_top();
            let client_height = el.client_height();
            let scroll_height = el.scroll_height();
            let at_bottom = scroll_top + client_height >= scroll_height - 30;
            is_at_bottom.set(at_bottom);
            if scroll_top < 40 && !all_loaded() && !loading() && !aid2.starts_with("local-") {
                let id = aid2.clone();
                let sid = scroll_id_scroll.clone();
                loading.set(true);
                wasm_bindgen_futures::spawn_local(async move {
                    let current_offset = offset();
                    let bs = batch_size;
                    let old_height = {
                        let window = web_sys::window().unwrap();
                        let document = window.document().unwrap();
                        document
                            .get_element_by_id(&sid)
                            .map(|el| el.scroll_height())
                            .unwrap_or(0)
                    };

                    match api::fetch_history(&id, bs, current_offset).await {
                        Ok(batch) => {
                            if (batch.len() as u32) < bs {
                                all_loaded.set(true);
                            }
                            // Scan the older batch for file markers too
                            {
                                let mut fs = files_state.write();
                                for entry in &batch {
                                    for fr in parse_file_refs(entry, &id) {
                                        fs.insert_unique(fr);
                                    }
                                }
                            }
                            let new_count = batch.len() as u32;
                            // Prepend older entries
                            let mut combined = batch;
                            combined.extend(entries.read().iter().cloned());
                            entries.set(combined);
                            offset.set(current_offset + new_count);

                            // Restore scroll position after prepend
                            gloo_timers::future::TimeoutFuture::new(30).await;
                            let window = web_sys::window().unwrap();
                            let document = window.document().unwrap();
                            if let Some(el) = document.get_element_by_id(&sid) {
                                let new_height = el.scroll_height();
                                el.set_scroll_top(new_height - old_height);
                            }
                        }
                        Err(e) => {
                            crate::helpers::errors::report_api_error(
                                &mut toasts,
                                "Load older history",
                                e,
                            );
                        }
                    }
                    loading.set(false);
                });
            }
        }
    };

    let entry_list = entries.read().clone();
    // Read pending sends at the top level so reactivity tracking subscribes
    // the component to `pending_sends`. Reading this inside a block-wrapped
    // rsx in the body silently fails to track (see MEMORY.md: block-wrapped
    // rsx kills reactivity) — the optimistic "Sending…" bubble would only
    // appear when something *else* re-rendered the component.
    let pending_for_agent: Vec<String> = pending_sends
        .read()
        .messages
        .iter()
        .filter(|(id, _)| id == &agent_id)
        .map(|(_, text)| text.clone())
        .collect();
    // Char-cursor slice of the target. `char_indices().nth(n)` gives the byte
    // boundary at the start of char `n`, keeping the slice safe across
    // multi-byte UTF-8 (emoji, accents). `None` here = no active stream.
    let stream_text = {
        let target_read = stream_target.read();
        let n = stream_visible_len();
        target_read.as_ref().map(|t| {
            let cut = t.char_indices().nth(n).map(|(i, _)| i).unwrap_or(t.len());
            t[..cut].to_string()
        })
    };
    // Live reasoning (raw, no typewriter) — shown as an auto-expanded "Thinking"
    // block in the streaming preview until the turn finalizes and the collapsed
    // history disclosure takes over.
    let stream_reasoning = streaming.read().reasoning.get(&agent_id).cloned();
    let has_stream_text = stream_text.as_ref().is_some_and(|t| !t.is_empty());
    let has_stream_reasoning = stream_reasoning.as_ref().is_some_and(|r| !r.is_empty());

    let graph_read = graph.read();
    let t = tick;
    let expanded_snapshot = expanded_set.read().clone();

    // Resolve current user info for sender attribution on human-sent messages.
    let current_user = use_context::<Signal<CurrentUserState>>();
    let sender_info = {
        let cu = current_user.read();
        match cu.user.as_ref() {
            Some(u) => SenderInfo {
                default_name: u.display_name.clone(),
                default_color: user_color(&u.id).to_string(),
                current_user_id: Some(u.id.clone()),
            },
            None => SenderInfo {
                default_name: "User".to_string(),
                // Saturn sky tone — fallback when current_user signal is
                // empty (rare; bootstrap window only).
                default_color: "#7a92b0".to_string(),
                current_user_id: None,
            },
        }
    };

    // Agent title and status for labeling + executing indicator.
    let agent_node = graph_read.nodes.get(&agent_id);
    let agent_title = agent_node.map(|n| n.title.clone()).unwrap_or_default();
    let agent_executing =
        agent_node.is_some_and(|n| matches!(n.status, crate::models::AgentStatus::Executing));
    let agent_compacting = agent_node.is_some_and(|n| n.compacting);

    // Pre-process entries into display items, merging consecutive ToolCall + ToolResponse pairs.
    let display_items = build_display_items(&entry_list, &graph_read, &sender_info);

    // Dioxus 0.7 VDOM workaround: always-render these status banners with
    // display:none toggle. Conditional `if` blocks that insert/remove elements
    // during the data-arrival render cascade trigger HierarchyRequestError
    // crashes. Remove on Dioxus 0.8+.
    let initial_loading_display = if loading() && !initial_loaded() {
        ""
    } else {
        "display: none;"
    };
    let more_loading_display = if loading() && initial_loaded() {
        ""
    } else {
        "display: none;"
    };
    let empty_display = if entry_list.is_empty() && !loading() {
        ""
    } else {
        "display: none;"
    };

    // Reactivity-bound read (drives the conditional render below).
    let show_jump = !is_at_bottom();
    let scroll_id_jump = scroll_id.clone();
    let on_jump_click = move |_| {
        scroll_to_bottom(&scroll_id_jump);
        is_at_bottom.set(true);
    };

    rsx! {
        div {
            class: "relative h-full",

        div {
            id: "{scroll_id}",
            class: "h-full overflow-y-auto p-3 flex flex-col gap-1",
            onscroll: onscroll,

            p { class: "text-xs text-gray-500 text-center py-4", style: "{initial_loading_display}", "Loading history..." }
            p { class: "text-xs text-gray-500 text-center py-1", style: "{more_loading_display}", "Loading older messages..." }
            p { class: "text-xs text-gray-500 text-center py-4", style: "{empty_display}", "No history" }

            for (item_key, item) in display_items.iter() {
                HistoryItemRow {
                    key: "{item_key}",
                    item: item.clone(),
                    item_key: item_key.clone(),
                    agent_title: agent_title.clone(),
                    expanded_keys: expanded_snapshot.clone(),
                    tick: t,
                    on_toggle_key: {
                        let mut set = expanded_set;
                        move |key: String| {
                            let mut s = set.write();
                            if s.contains(&key) {
                                s.remove(&key);
                            } else {
                                s.insert(key);
                            }
                        }
                    },
                }
            }

            // Pending sends — optimistic "Sending..." bubbles for messages
            // the user has sent but SSE hasn't echoed yet. The filtered list
            // is computed at the top level (above this rsx) so reactivity
            // tracking works; rendering inline here as a flat `for` loop.
            for (idx, text) in pending_for_agent.iter().enumerate() {
                div {
                    key: "pending-{idx}",
                    class: "flex justify-end",
                    div {
                        class: "max-w-[85%] px-3 py-2 rounded-2xl rounded-tr-sm bg-blue-900/20 border border-blue-800/30 text-xs opacity-60",
                        div {
                            class: "text-gray-300 break-words",
                            "{text}"
                        }
                        div {
                            class: "text-right mt-1",
                            span { class: "text-gray-500 text-[10px] italic", "Sending..." }
                        }
                    }
                }
            }

            // Activity indicator. Compacting takes priority over generic
            // executing (and generic executing hides while StreamingPreview
            // is taking over). Amber matches the compaction ring on the node.
            if agent_compacting {
                div {
                    class: "flex justify-start",
                    div {
                        class: "px-3 py-2 text-xs text-gray-400 italic flex items-center gap-2",
                        span { class: "text-amber animate-pulse", "●" }
                        "Compacting conversation…"
                    }
                }
            } else if agent_executing && !has_stream_text && !has_stream_reasoning {
                div {
                    class: "flex justify-start",
                    div {
                        class: "px-3 py-2 text-xs text-gray-400 italic flex items-center gap-2",
                        span { class: "text-sky animate-pulse", "●" }
                        "Processing…"
                    }
                }
            }

            if has_stream_text || has_stream_reasoning {
                StreamingPreview {
                    text: stream_text.clone().unwrap_or_default(),
                    reasoning: stream_reasoning.clone(),
                }
            }
        }

        // Jump-to-latest pill, centered above the bottom of the chat. Visible
        // only when the user has scrolled up past the at-bottom threshold.
        if show_jump {
            button {
                class: "absolute bottom-3 left-1/2 -translate-x-1/2 px-3 py-1 bg-gray-800/95 hover:bg-gray-700 border border-gold/50 rounded-full shadow-lg text-[11px] text-cream flex items-center gap-1.5 backdrop-blur z-10",
                onclick: on_jump_click,
                span { class: "text-amber", "\u{2193}" }
                "Jump to latest"
            }
        }

        }
    }
}

/// Dedicated component for the live LLM streaming preview bubble. `reasoning`
/// carries the live thinking stream (separate `agent.reasoning_chunk` channel),
/// shown auto-expanded above the answer; on finalize the `ChatBubbleAssistant`
/// collapsed disclosure takes over.
#[component]
fn StreamingPreview(text: String, reasoning: Option<String>) -> Element {
    let has_text = !text.is_empty();
    let reasoning = reasoning.filter(|r| !r.trim().is_empty());
    rsx! {
        div {
            class: "flex justify-start",
            div {
                class: "max-w-[85%] px-3 py-2 rounded-2xl rounded-tl-sm bg-gray-800/50 border border-gray-700/50 text-xs",
                div {
                    class: "flex items-center gap-2 mb-1",
                    span { class: "text-good animate-pulse text-xs", "●" }
                }
                if let Some(r) = reasoning {
                    details {
                        open: !has_text,
                        class: "mb-1.5",
                        summary {
                            class: "cursor-pointer select-none text-[10px] font-semibold uppercase tracking-wider text-gray-500 hover:text-gray-300",
                            "Thinking"
                        }
                        div {
                            class: "mt-1 pl-2 border-l-2 border-gray-700 text-[11px] text-gray-400 whitespace-pre-wrap break-words",
                            "{r}"
                        }
                    }
                }
                if has_text {
                    div {
                        class: "text-gray-300 break-words",
                        {render_text_with_files(&text, "Assistant")}
                    }
                }
            }
        }
    }
}

fn scroll_to_bottom(id: &str) {
    let window = web_sys::window().unwrap();
    let document = window.document().unwrap();
    if let Some(el) = document.get_element_by_id(id) {
        let html_el: web_sys::HtmlElement = el.unchecked_into();
        html_el.set_scroll_top(html_el.scroll_height());
    }
}

// ── Chat bubble components ──────────────────────────────────────────────

/// Per-item row component for the history for-loop. Exists so the `for` loop
/// in `HistoryView` can use the canonical direct-child pattern (without a
/// wrapping block around `rsx!`), which is required for Dioxus 0.7 to extract
/// the per-iteration `key` correctly. Block-wrapped for-loop bodies silently
/// fall back to position-based diffing, which combined with conditional DOM
/// insertion triggers `HierarchyRequestError` crashes.
#[component]
fn HistoryItemRow(
    item: DisplayItem,
    item_key: String,
    agent_title: String,
    expanded_keys: std::collections::HashSet<String>,
    tick: u64,
    on_toggle_key: EventHandler<String>,
) -> Element {
    let entry_dom_id = format!("history-entry-{}", item.timestamp_id());
    let is_expanded = expanded_keys.contains(&item_key);
    let self_key = item_key.clone();
    rsx! {
        div {
            id: "{entry_dom_id}",
            match &item {
                DisplayItem::UserMsg { entry, sender_name, sender_color, is_me } => rsx! {
                    ChatBubbleHuman {
                        entry: entry.clone(),
                        sender_name: sender_name.clone(),
                        sender_color: sender_color.clone(),
                        is_me: *is_me,
                        tick,
                    }
                },
                DisplayItem::AssistantMsg(entry) => rsx! {
                    ChatBubbleAssistant {
                        entry: entry.clone(),
                        agent_title: agent_title.clone(),
                        tick,
                    }
                },
                DisplayItem::ToolUse { tool_name, call_entry, result_entry, .. } => rsx! {
                    ToolUseRow {
                        tool_name: tool_name.clone(),
                        call_content: call_entry.as_ref().map(|e| e.content.clone()),
                        result_content: result_entry.as_ref().map(|e| e.content.clone()),
                        expanded: is_expanded,
                        on_toggle: {
                            let k = self_key.clone();
                            move |_| on_toggle_key.call(k.clone())
                        },
                    }
                },
                DisplayItem::ToolUseBatch { tool_name, items, .. } => rsx! {
                    ToolUseBatchRow {
                        tool_name: tool_name.clone(),
                        items: items.clone(),
                        batch_expanded: is_expanded,
                        child_expanded: expanded_keys.clone(),
                        on_toggle_self: {
                            let k = self_key.clone();
                            move |_| on_toggle_key.call(k.clone())
                        },
                        on_toggle_child: on_toggle_key,
                    }
                },
                DisplayItem::SystemMsg(entry) => rsx! {
                    SystemDivider { entry: entry.clone() }
                },
                DisplayItem::AgentMsg(entry, agent_name) => rsx! {
                    AgentMessageChip {
                        entry: entry.clone(),
                        agent_name: agent_name.clone(),
                        expanded: is_expanded,
                        tick,
                        on_toggle: {
                            let k = self_key.clone();
                            move |_| on_toggle_key.call(k.clone())
                        },
                    }
                },
                DisplayItem::ToolUseGroup { items, .. } => rsx! {
                    ToolUseGroupRow {
                        items: items.clone(),
                        group_expanded: is_expanded,
                        child_expanded: expanded_keys.clone(),
                        on_toggle_self: {
                            let k = self_key.clone();
                            move |_| on_toggle_key.call(k.clone())
                        },
                        on_toggle_child: on_toggle_key,
                    }
                },
            }
        }
    }
}

#[component]
fn ChatBubbleHuman(
    entry: HistoryEntry,
    sender_name: String,
    sender_color: String,
    is_me: bool,
    tick: u64,
) -> Element {
    let _ = tick; // prop change forces re-render so relative_time recomputes
    let time_str = relative_time(entry.created_at);

    // Current user → right-aligned blue bubble; other users → left-aligned gray bubble
    let (justify, bg, border_side, rounded, time_align) = if is_me {
        (
            "flex justify-end",
            "bg-blue-900/40 border border-blue-800/50",
            "border-right",
            "rounded-tr-sm",
            "text-right",
        )
    } else {
        (
            "flex justify-start",
            "bg-gray-800/50 border border-gray-700/50",
            "border-left",
            "rounded-tl-sm",
            "text-left",
        )
    };

    rsx! {
        div {
            class: "{justify}",
            div {
                class: "max-w-[85%] px-3 py-2 rounded-2xl {rounded} {bg} text-xs",
                style: "{border_side}: 3px solid {sender_color};",
                div {
                    class: "text-[10px] font-medium mb-0.5",
                    style: "color: {sender_color};",
                    "{sender_name}"
                }
                div {
                    class: "text-gray-200 break-words",
                    {render_content(&entry.content, "User")}
                }
                div {
                    class: "{time_align} mt-1",
                    span { class: "text-gray-500 text-[10px]", "{time_str}" }
                }
            }
        }
    }
}

#[component]
fn ChatBubbleAssistant(entry: HistoryEntry, agent_title: String, tick: u64) -> Element {
    let _ = tick; // prop change forces re-render so relative_time recomputes
    let time_str = relative_time(entry.created_at);
    rsx! {
        div {
            class: "flex justify-start",
            div {
                class: "max-w-[85%] px-3 py-2 rounded-2xl rounded-tl-sm bg-gray-800/50 border border-gray-700/50 text-xs",
                if !agent_title.is_empty() {
                    // Saturn brief: other-agent author name in sky-blue.
                    div {
                        class: "text-[10px] font-semibold text-sky mb-0.5",
                        "{agent_title}"
                    }
                }
                if let Some(reasoning) = extract_reasoning(&entry.content) {
                    details {
                        class: "mb-1.5",
                        summary {
                            class: "cursor-pointer select-none text-[10px] font-semibold uppercase tracking-wider text-gray-500 hover:text-gray-300",
                            "Thinking"
                        }
                        div {
                            class: "mt-1 pl-2 border-l-2 border-gray-700 text-[11px] text-gray-400 whitespace-pre-wrap break-words",
                            "{reasoning}"
                        }
                    }
                }
                div {
                    class: "text-gray-300 break-words",
                    {render_content(&entry.content, "Assistant")}
                }
                div {
                    class: "mt-1",
                    span { class: "text-gray-500 text-[10px]", "{time_str}" }
                }
            }
        }
    }
}

/// Unified tool use row: merges a ToolCall + ToolResponse pair into one compact row.
/// Collapsed: "▶ bash [preview]" — Expanded: shows call args and result.
///
/// This uses **conditional rendering** (`if expanded { ... }`), not
/// always-render with display:none. The always-render pattern is needed only
/// in specific cases where conditional DOM insertion happens during a rapid
/// re-render cascade (e.g. HistoryView's loading/empty banners flipping
/// during stream_chunk bursts). Tool row expansion is a discrete user click,
/// not a rapid cascade — applying always-render here prophylactically broke
/// rendering (data vanished on expand) because the previous variant stashed
/// Element variables and toggled nested display:none in ways Dioxus 0.7's
/// diffing couldn't handle. This is the original working form from commit
/// 7519c87.
#[component]
fn ToolUseRow(
    tool_name: String,
    call_content: Option<Value>,
    result_content: Option<Value>,
    expanded: bool,
    on_toggle: EventHandler<()>,
) -> Element {
    render_tool_row(
        tool_name,
        call_content,
        result_content,
        expanded,
        on_toggle,
        false,
    )
}

/// Group of N≥2 same-named tool calls. Collapsed by default into a single
/// `▶ Bash ×5 calls` header — click to expand into the tight stacked list
/// of child rows, each itself click-to-expand for args + result detail.
/// Two-level toggle: header collapses/expands the whole list; child rows
/// collapse/expand individual call detail. Both states piggyback on the
/// shared `expanded_set` from `HistoryView`.
#[component]
fn ToolUseBatchRow(
    tool_name: String,
    items: Vec<ToolBatchItem>,
    batch_expanded: bool,
    child_expanded: std::collections::HashSet<String>,
    on_toggle_self: EventHandler<()>,
    on_toggle_child: EventHandler<String>,
) -> Element {
    let count = items.len();
    let arrow = if batch_expanded {
        "\u{25BC}"
    } else {
        "\u{25B6}"
    };
    rsx! {
        div {
            class: "flex flex-col gap-0.5 border-l-2 border-amber-800/40 pl-2 my-1",
            div {
                class: "text-[11px] text-amber-300 font-semibold flex items-center gap-1.5 cursor-pointer hover:bg-amber-900/10 rounded px-1 py-0.5 transition-colors",
                onclick: move |_| {
                    if click_during_text_selection() { return; }
                    on_toggle_self.call(());
                },
                span { class: "text-amber-400/60", "{arrow}" }
                span { class: "font-mono", "{tool_name}" }
                span { class: "text-amber-400/70 text-[10px] uppercase tracking-wider", "\u{00d7}{count} calls" }
            }
            if batch_expanded {
                for item in items.iter() {
                    ToolBatchChildRow {
                        key: "{item.key}",
                        tool_name: tool_name.clone(),
                        call_content: item.call_entry.as_ref().map(|e| e.content.clone()),
                        result_content: item.result_entry.as_ref().map(|e| e.content.clone()),
                        expanded: child_expanded.contains(&item.key),
                        on_toggle: {
                            let k = item.key.clone();
                            move |_| on_toggle_child.call(k.clone())
                        },
                    }
                }
            }
        }
    }
}

/// Saturn-brief group row: a mute `· N tool calls · show` summary collapsing
/// a run of N≥2 different-named singleton tool calls. Click anywhere on the
/// row to expand; the expanded state delegates each child to a normal
/// `ToolUseRow`, with per-child expansion driven by the same shared
/// `child_expanded` set as the batch row above. Two-level toggle: group
/// header collapses/expands the list; each child independently expands
/// args + result detail.
#[component]
fn ToolUseGroupRow(
    items: Vec<DisplayItem>,
    group_expanded: bool,
    child_expanded: std::collections::HashSet<String>,
    on_toggle_self: EventHandler<()>,
    on_toggle_child: EventHandler<String>,
) -> Element {
    let count = items.len();
    rsx! {
        div {
            class: "flex flex-col gap-0.5 my-1",
            // Mute summary row — Saturn brief: 10.5px mono, 60% opacity,
            // small dot bullet, `show` link on the right.
            div {
                class: "flex items-center gap-2 cursor-pointer text-mute hover:text-cream transition-colors px-1 py-0.5 rounded",
                style: "opacity: 0.6;",
                onclick: move |_| {
                    if click_during_text_selection() { return; }
                    on_toggle_self.call(());
                },
                span {
                    class: "inline-block w-1.5 h-1.5 bg-mute",
                    style: "border-radius: 50%;",
                }
                span { class: "font-mono text-[10.5px]", "{count} tool calls" }
                span { class: "ml-auto font-mono text-[10px] text-gold", if group_expanded { "hide" } else { "show" } }
            }
            if group_expanded {
                for child in items.iter() {
                    if let DisplayItem::ToolUse { key, tool_name, call_entry, result_entry } = child {
                        ToolUseRow {
                            key: "{key}",
                            tool_name: tool_name.clone(),
                            call_content: call_entry.as_ref().map(|e| e.content.clone()),
                            result_content: result_entry.as_ref().map(|e| e.content.clone()),
                            expanded: child_expanded.contains(key),
                            on_toggle: {
                                let k = key.clone();
                                move |_| on_toggle_child.call(k.clone())
                            },
                        }
                    }
                }
            }
        }
    }
}

/// One-line compact tool row for use inside `ToolUseBatchRow`. Tighter than
/// `ToolUseRow` (no pill background, smaller padding) so a run of N tools
/// stacks without dominating the chat. Click to expand the args + result
/// detail inline.
#[component]
fn ToolBatchChildRow(
    tool_name: String,
    call_content: Option<Value>,
    result_content: Option<Value>,
    expanded: bool,
    on_toggle: EventHandler<()>,
) -> Element {
    render_tool_row(
        tool_name,
        call_content,
        result_content,
        expanded,
        on_toggle,
        true,
    )
}

/// True when the user just drag-selected text. Suppresses click-to-toggle on
/// expandable rows so a select-and-release inside an expanded body (typical
/// when copying a tool's args/result) doesn't also collapse the row.
fn click_during_text_selection() -> bool {
    web_sys::window()
        .and_then(|w| w.get_selection().ok().flatten())
        .and_then(|s| s.to_string().as_string())
        .map(|s| !s.is_empty())
        .unwrap_or(false)
}

fn render_tool_row(
    tool_name: String,
    call_content: Option<Value>,
    result_content: Option<Value>,
    expanded: bool,
    on_toggle: EventHandler<()>,
    compact: bool,
) -> Element {
    let arrow = if expanded { "\u{25BC}" } else { "\u{25B6}" };
    let preview_limit = if compact { 80 } else { 60 };
    let result_preview = result_content
        .as_ref()
        .map(|c| truncate_text(&extract_tool_result_text(c), preview_limit).to_string());
    let header_gap = if compact { "gap-1.5" } else { "gap-2" };
    let name_class = if compact {
        "font-mono text-amber-300/90"
    } else {
        "font-mono text-amber-300"
    };
    let details_class = if compact {
        "mt-1 ml-3 text-gray-400 text-[10px]"
    } else {
        "mt-2 border-t border-amber-800/20 pt-2 text-gray-400"
    };
    let args_wrapper_class = if compact { "mb-1" } else { "mb-2" };
    let result_label_class = if compact {
        "text-amber-400/60 font-mono text-[9px]"
    } else {
        "text-amber-400/60 font-mono text-[10px]"
    };
    let result_pre_class = if compact {
        "mt-0.5 whitespace-pre-wrap break-words max-h-32 overflow-y-auto text-gray-400"
    } else {
        "mt-1 whitespace-pre-wrap break-words max-h-48 overflow-y-auto text-gray-400"
    };

    let body = rsx! {
        div {
            class: "flex items-center {header_gap}",
            span { class: "text-amber-400/50", "{arrow}" }
            span { class: name_class, "{tool_name}" }
            if let Some(ref preview) = result_preview {
                if !expanded {
                    span { class: "text-gray-500 truncate", "{preview}" }
                }
            }
        }
        if expanded {
            div {
                class: details_class,
                if let Some(ref cc) = call_content {
                    div {
                        class: args_wrapper_class,
                        {render_tool_call_args(cc)}
                    }
                }
                if let Some(ref rc) = result_content {
                    div {
                        span { class: result_label_class, "result" }
                        pre {
                            class: result_pre_class,
                            {extract_tool_result_text(rc)}
                        }
                    }
                }
            }
        }
    };

    if compact {
        rsx! {
            div {
                class: "text-[11px] text-amber-300/70 cursor-pointer hover:bg-amber-900/10 rounded px-1 py-0.5 transition-colors",
                onclick: move |_| {
                    if click_during_text_selection() { return; }
                    on_toggle.call(());
                },
                {body}
            }
        }
    } else {
        rsx! {
            div {
                class: "flex justify-start",
                div {
                    class: "max-w-[90%] px-3 py-1.5 rounded-lg bg-amber-900/10 border border-amber-800/20 text-xs text-amber-300/70 cursor-pointer hover:bg-amber-900/20 transition-colors",
                    onclick: move |_| {
                        if click_during_text_selection() { return; }
                        on_toggle.call(());
                    },
                    {body}
                }
            }
        }
    }
}

#[component]
fn SystemDivider(entry: HistoryEntry) -> Element {
    // Strip the "[SYSTEM NOTICE]" prefix if present — we're already labeling this
    // as a system message visually, so the inline marker is redundant.
    let raw = extract_text_preview(&entry.content, 240);
    let body = raw.trim_start_matches("[SYSTEM NOTICE]").trim().to_string();
    rsx! {
        div {
            class: "flex justify-center my-1",
            div {
                class: "px-3 py-1.5 rounded-full bg-gray-800/40 border border-gray-700/40 max-w-[90%]",
                div {
                    class: "flex items-center gap-2",
                    span { class: "text-gray-500 text-[10px] uppercase tracking-wider", "system" }
                    span { class: "text-gray-400 text-[11px] break-words", "{body}" }
                }
            }
        }
    }
}

/// Collapsed agent-to-agent message chip. Uses conditional rendering (same
/// as ToolUseRow) — expand/collapse is a discrete user click, not a rapid
/// re-render cascade, so the always-render pattern is not needed here and
/// applying it prophylactically broke rendering.
#[component]
fn AgentMessageChip(
    entry: HistoryEntry,
    agent_name: String,
    expanded: bool,
    tick: u64,
    on_toggle: EventHandler<()>,
) -> Element {
    let _ = tick; // prop change forces re-render so relative_time recomputes
    let preview = extract_text_preview(&entry.content, 40);
    let time_str = relative_time(entry.created_at);
    let arrow = if expanded { "\u{25BC}" } else { "\u{25B6}" }; // ▼ or ▶
    rsx! {
        div {
            class: "flex justify-start",
            div {
                class: "max-w-[85%] px-3 py-1.5 rounded-lg bg-gray-800/30 border border-gray-600/30 text-xs cursor-pointer hover:bg-gray-800/50 transition-colors",
                onclick: move |_| {
                    if click_during_text_selection() { return; }
                    on_toggle.call(());
                },
                div {
                    class: "flex items-center gap-2",
                    span { class: "text-mute", "{arrow}" }
                    // Saturn brief: other-agent author name in sky-blue.
                    span { class: "font-semibold text-sky", "{agent_name}" }
                    if !expanded {
                        span { class: "text-gray-500 truncate", "{preview}" }
                    }
                    span { class: "text-gray-600 text-[10px] ml-auto flex-shrink-0", "{time_str}" }
                }
                if expanded {
                    div {
                        class: "mt-2 text-gray-300 break-words",
                        {render_content(&entry.content, "User")}
                    }
                }
            }
        }
    }
}

// ── Content rendering helpers (unchanged from before) ───────────────────

fn get_text(value: &Value) -> Option<&str> {
    match value {
        Value::String(s) => Some(s.as_str()),
        Value::Object(map) => map.get("Text").or(map.get("text")).and_then(|v| v.as_str()),
        _ => None,
    }
}

fn get_tool_call(value: &Value) -> Option<&Value> {
    match value {
        Value::Object(map) => map.get("ToolCall").or(map.get("tool_call")),
        Value::Array(arr) => arr.iter().find_map(|item| {
            item.as_object()
                .and_then(|m| m.get("ToolCall").or(m.get("tool_call")))
        }),
        _ => None,
    }
}

fn get_tool_response(value: &Value) -> Option<&Value> {
    match value {
        Value::Object(map) => map.get("ToolResponse").or(map.get("tool_response")),
        Value::Array(arr) => arr.iter().find_map(|item| {
            item.as_object()
                .and_then(|m| m.get("ToolResponse").or(m.get("tool_response")))
        }),
        _ => None,
    }
}

/// All `ToolCall` parts, in order. One Assistant entry can carry multiple
/// when the LLM does parallel tool calls (Claude Sonnet/Opus 4+ routinely);
/// `get_tool_call` returns only the first via `find_map`, which silently
/// drops the rest. `build_display_items_raw` uses this to emit one row per
/// call.
fn iter_tool_calls(value: &Value) -> Vec<&Value> {
    match value {
        Value::Object(map) => map
            .get("ToolCall")
            .or(map.get("tool_call"))
            .map(|v| vec![v])
            .unwrap_or_default(),
        Value::Array(arr) => arr
            .iter()
            .filter_map(|item| {
                item.as_object()
                    .and_then(|m| m.get("ToolCall").or(m.get("tool_call")))
            })
            .collect(),
        _ => Vec::new(),
    }
}

fn iter_tool_responses(value: &Value) -> Vec<&Value> {
    match value {
        Value::Object(map) => map
            .get("ToolResponse")
            .or(map.get("tool_response"))
            .map(|v| vec![v])
            .unwrap_or_default(),
        Value::Array(arr) => arr
            .iter()
            .filter_map(|item| {
                item.as_object()
                    .and_then(|m| m.get("ToolResponse").or(m.get("tool_response")))
            })
            .collect(),
        _ => Vec::new(),
    }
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

/// Tool name from a single `tool_call` or `tool_response` part (not a full
/// content value). Mirrors `extract_tool_name`'s field-fallback chain but
/// without the wrapping unwrap.
fn tool_name_from_part(part: &Value) -> String {
    let direct = part
        .get("fn_name")
        .or(part.get("name"))
        .or(part.get("function"))
        .or(part.get("function_name"))
        .or(part.get("tool_name"))
        .and_then(|n| n.as_str());
    if let Some(n) = direct {
        return n.to_string();
    }
    if let Some(call_id) = part.get("call_id").and_then(|c| c.as_str()) {
        if let Some((name, _)) = call_id.rsplit_once(':') {
            return name.to_string();
        }
        return call_id.to_string();
    }
    "tool".to_string()
}

fn should_render_markdown(role: &str) -> bool {
    matches!(role, "assistant" | "user" | "Assistant" | "User")
}

/// Render a text segment (between `[File:]` markers) as markdown when the
/// role supports it, otherwise as plain pre-wrapped text. Each segment is
/// treated as its own block — attachment markers in the middle of a
/// paragraph will split it visually, which is fine since Saturn virtually
/// always emits markers on their own line.
fn render_segment(text: &str, role: &str) -> Element {
    if should_render_markdown(role) {
        render_markdown(text)
    } else {
        let owned = text.to_string();
        rsx! { span { class: "whitespace-pre-wrap", "{owned}" } }
    }
}

/// Render text, replacing `[File: filename (mime/type)]` placeholders with inline
/// images or file chips. Files are served at `GET /api/v1/files/{filename}`.
fn render_text_with_files(text: &str, role: &str) -> Element {
    let text = strip_envelope(text);
    if !text.contains("[File: ") {
        if text.is_empty() {
            return rsx! {};
        }
        return if should_render_markdown(role) {
            render_markdown(text)
        } else {
            rsx! { p { class: "whitespace-pre-wrap", "{text}" } }
        };
    }

    let mut parts: Vec<Element> = Vec::new();
    for token in parse_file_markers(text) {
        match token {
            FileMarkerToken::Text(seg) => {
                if !seg.is_empty() {
                    parts.push(render_segment(seg, role));
                }
            }
            FileMarkerToken::File { filename, mime } => {
                parts.push(rsx! {
                    FilePlaceholder {
                        filename,
                        mime_type: mime,
                    }
                });
            }
        }
    }

    rsx! {
        div { class: "break-words",
            for part in parts { {part} }
        }
    }
}

/// Render a `[File: filename (mime/type)]` placeholder as an inline image or
/// file chip. Non-image chips are an `<a download>` for click-to-download.
/// Images open a full-screen lightbox on click; the wrapping `<a href>`
/// preserves middle-click / Cmd-click "open in new tab" and right-click
/// "Save image as".
#[component]
fn FilePlaceholder(filename: String, mime_type: String) -> Element {
    let mut lightbox = use_context::<Signal<crate::models::LightboxState>>();
    let url = format!("{}/files/{filename}", api::BASE_URL);
    let is_image = mime_type.starts_with("image/");

    let ext = filename
        .rsplit_once('.')
        .map(|(_, e)| e.to_uppercase())
        .unwrap_or_default();

    let url_for_click = url.clone();
    rsx! {
        div {
            class: "mb-1 max-w-full",
            if is_image {
                a {
                    href: "{url}",
                    class: "inline-block max-w-full",
                    onclick: move |evt| {
                        // Plain left-click → lightbox. Middle-click and modified
                        // clicks fall through to the browser, opening the image
                        // in a new tab via the href. Right-click is unaffected.
                        let m = evt.modifiers();
                        if !m.ctrl() && !m.meta() && !m.shift() && !m.alt() {
                            evt.prevent_default();
                            lightbox.write().url = Some(url_for_click.clone());
                        }
                    },
                    img {
                        src: "{url}",
                        class: "max-w-full max-h-[200px] rounded object-contain cursor-zoom-in",
                        alt: "{filename}",
                    }
                }
            } else {
                a {
                    href: "{url}",
                    download: "{filename}",
                    target: "_blank",
                    class: "inline-flex items-center gap-2 p-2 bg-gray-700 rounded border border-gray-600 max-w-full hover:bg-gray-600 transition-colors no-underline",
                    span {
                        class: "text-xs text-gray-400 font-mono bg-gray-600 px-1.5 py-0.5 rounded flex-shrink-0",
                        "{ext}"
                    }
                    span { class: "text-xs text-gray-300 truncate", "{filename}" }
                }
            }
        }
    }
}

fn render_content(value: &Value, role: &str) -> Element {
    match value {
        Value::String(s) => render_text_with_files(s, role),
        Value::Object(_) => {
            if let Some(text) = get_text(value) {
                return render_text_with_files(text, role);
            }
            if get_tool_call(value).is_some() {
                return render_tool_call_args(value);
            }
            if get_tool_response(value).is_some() {
                let txt = extract_tool_result_text(value);
                return rsx! { pre { class: "text-gray-400 text-xs whitespace-pre-wrap", "{txt}" } };
            }
            // Fallback: render as JSON
            let json_str = serde_json::to_string_pretty(value).unwrap_or_default();
            rsx! {
                pre { class: "text-gray-400 text-xs overflow-x-auto whitespace-pre-wrap", "{json_str}" }
            }
        }
        Value::Array(arr) => {
            rsx! {
                for (i, item) in arr.iter().enumerate() {
                    {render_array_item(item, role, i)}
                }
            }
        }
        Value::Null => rsx! {
            p { class: "text-gray-500 italic", "(empty)" }
        },
        _ => {
            let s = value.to_string();
            rsx! {
                p { class: "whitespace-pre-wrap", "{s}" }
            }
        }
    }
}

fn render_array_item(item: &Value, role: &str, _index: usize) -> Element {
    match item {
        Value::Object(_) => {
            // Reasoning is surfaced by the collapsible "Thinking" disclosure in
            // ChatBubbleAssistant — skip it here so it doesn't also dump as raw JSON.
            if item.get("ReasoningContent").is_some() {
                return rsx! {};
            }
            if let Some(text) = get_text(item) {
                return rsx! { div { class: "mb-1", {render_text_with_files(text, role)} } };
            }
            if get_tool_call(item).is_some() {
                return render_tool_call_args(item);
            }
            if get_tool_response(item).is_some() {
                let txt = extract_tool_result_text(item);
                return rsx! { pre { class: "text-gray-400 text-xs whitespace-pre-wrap mb-1", "{txt}" } };
            }
            let json_str = serde_json::to_string_pretty(item).unwrap_or_default();
            rsx! {
                pre { class: "text-gray-400 text-xs overflow-x-auto whitespace-pre-wrap mb-1", "{json_str}" }
            }
        }
        Value::String(s) => {
            rsx! { div { class: "mb-1", {render_text_with_files(s, role)} } }
        }
        _ => render_content(item, role),
    }
}

/// Extract a plain-text preview from content for chips/dividers.
fn extract_text_preview(content: &Value, max_len: usize) -> String {
    let raw = match content {
        Value::Array(arr) => {
            for item in arr {
                if let Some(text) = get_text(item) {
                    return truncate_text(text, max_len).to_string();
                }
            }
            return String::new();
        }
        _ => match get_text(content) {
            Some(s) => s.to_string(),
            None => return String::new(),
        },
    };
    let stripped = strip_envelope(&raw);
    truncate_text(stripped, max_len).to_string()
}

/// Render tool call arguments as a compact key/value display.
fn render_tool_call_args(content: &Value) -> Element {
    let args_str = get_tool_call(content)
        .and_then(|tc| tc.get("fn_arguments").or(tc.get("arguments")))
        .filter(|v| !v.is_null())
        .map(|v| serde_json::to_string_pretty(v).unwrap_or_default())
        .unwrap_or_default();
    if args_str.is_empty() {
        return rsx! {};
    }
    rsx! {
        pre {
            class: "whitespace-pre-wrap break-words max-h-32 overflow-y-auto text-gray-400 text-[11px]",
            "{args_str}"
        }
    }
}

/// Extract the text content of a tool result for display.
fn extract_tool_result_text(content: &Value) -> String {
    get_tool_response(content)
        .and_then(|tr| tr.get("content"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string()
}
