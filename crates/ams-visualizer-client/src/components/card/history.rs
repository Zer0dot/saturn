use dioxus::prelude::*;
use serde_json::Value;
use wasm_bindgen::closure::Closure;
use wasm_bindgen::JsCast;

use crate::helpers::files::parse_file_refs;
use crate::helpers::format::{relative_time, truncate_text};
use crate::helpers::hooks::use_tick;
use crate::helpers::markdown::render_markdown;
use crate::helpers::color::user_color;
use crate::models::{
    CurrentUserState, FilesState, GraphState, HistoryEntry, HistoryStreamState, PendingSendsState,
    SimState, StreamingState, UiState,
};
use crate::net::api;

/// Classify a history entry into a chat message kind.
enum MessageKind {
    User,
    Assistant,
    AgentToAgent(String), // agent title or UUID fallback
    ToolUse,              // tool call (Assistant role) or tool result (Tool role)
    System,
    /// Synthetic entries AMS injects for LLM-context plumbing (notably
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
                // "self" → synthetic entry AMS injected for LLM-context plumbing.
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
    match content {
        Value::Object(map) => map.contains_key("ToolCall") || map.contains_key("tool_call"),
        Value::Array(arr) => arr.iter().any(|item| {
            item.as_object().is_some_and(|m| m.contains_key("ToolCall") || m.contains_key("tool_call"))
        }),
        _ => false,
    }
}

/// For an Assistant entry whose content is a mixed array of text parts and
/// tool_call parts, return an Array value containing only the non-empty text
/// parts. Returns None if there's no text content worth rendering.
///
/// This is used to split mixed Assistant+ToolCall entries into two display
/// items: the text portion becomes a chat bubble, then the tool call follows
/// as a ToolUseRow. Without this, the "thinking out loud" text that agents
/// emit before calling a tool would be silently dropped.
fn extract_text_parts(content: &Value) -> Option<Value> {
    let arr = content.as_array()?;
    let text_parts: Vec<Value> = arr
        .iter()
        .filter(|item| {
            item.as_object()
                .is_some_and(|m| m.contains_key("Text") || m.contains_key("text"))
        })
        .cloned()
        .collect();
    let has_content = text_parts.iter().any(|item| {
        item.as_object()
            .and_then(|m| m.get("Text").or(m.get("text")))
            .and_then(|v| v.as_str())
            .is_some_and(|s| !s.trim().is_empty())
    });
    if has_content {
        Some(Value::Array(text_parts))
    } else {
        None
    }
}

/// Parse the `from` field which may be `"<agent_id>:<title>"` or just a UUID.
/// Returns the agent title, falling back to graph lookup or truncated ID.
fn parse_agent_from(from: &str, graph: &GraphState) -> String {
    // Format: "<agent_id>:<title>" — extract the title after the colon
    if let Some((_id, title)) = from.split_once(':') {
        return title.to_string();
    }
    // Fallback: look up UUID in graph nodes
    graph.nodes.get(from)
        .map(|n| n.title.clone())
        .unwrap_or_else(|| truncate_text(from, 12).to_string())
}

/// Strip the AMS envelope header from message content.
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

/// Extract the AMS-assigned `call_id` (e.g. `"bash:0"`) from a tool call or
/// tool response entry's content. Used as the stable unique key for merged
/// ToolUse display items — necessary because timestamp-only keys collide
/// whenever an agent calls multiple tools in the same second.
fn extract_call_id(content: &Value) -> Option<String> {
    // ToolCall path (Assistant role)
    let tc = match content {
        Value::Object(map) => map.get("ToolCall").or(map.get("tool_call")).cloned(),
        Value::Array(arr) => arr.iter().find_map(|item| {
            item.as_object()
                .and_then(|m| m.get("ToolCall").or(m.get("tool_call")).cloned())
        }),
        _ => None,
    };
    if let Some(v) = tc.as_ref() {
        if let Some(id) = v.get("call_id").and_then(|c| c.as_str()) {
            return Some(id.to_string());
        }
    }
    // ToolResponse path (Tool role)
    let tr = match content {
        Value::Object(map) => map.get("ToolResponse").or(map.get("tool_response")).cloned(),
        Value::Array(arr) => arr.iter().find_map(|item| {
            item.as_object()
                .and_then(|m| m.get("ToolResponse").or(m.get("tool_response")).cloned())
        }),
        _ => None,
    };
    if let Some(v) = tr.as_ref() {
        if let Some(id) = v.get("call_id").and_then(|c| c.as_str()) {
            return Some(id.to_string());
        }
    }
    None
}

/// Extract the tool function name from a tool call or tool response entry's content.
fn extract_tool_name(content: &Value) -> String {
    // Try ToolCall first (Assistant role entries)
    let tc = match content {
        Value::Object(map) => map.get("ToolCall").or(map.get("tool_call")).cloned(),
        Value::Array(arr) => arr.iter().find_map(|item| {
            item.as_object().and_then(|m| m.get("ToolCall").or(m.get("tool_call")).cloned())
        }),
        _ => None,
    };
    if let Some(ref v) = tc {
        // Search common field names for the function name
        let name = v.get("fn_name")
            .or(v.get("name"))
            .or(v.get("function"))
            .or(v.get("function_name"))
            .or(v.get("tool_name"))
            .and_then(|n| n.as_str());
        if let Some(n) = name {
            return n.to_string();
        }
        // Parse from call_id: "tool_name:index" → "tool_name"
        if let Some(call_id) = v.get("call_id").and_then(|c| c.as_str()) {
            if let Some((name, _)) = call_id.rsplit_once(':') {
                return name.to_string();
            }
            return call_id.to_string();
        }
    }
    // Try ToolResponse (Tool role entries) — extract name from call_id ("tool_name:index")
    let tr = match content {
        Value::Object(map) => map.get("ToolResponse").or(map.get("tool_response")).cloned(),
        Value::Array(arr) => arr.iter().find_map(|item| {
            item.as_object().and_then(|m| m.get("ToolResponse").or(m.get("tool_response")).cloned())
        }),
        _ => None,
    };
    if let Some(ref v) = tr {
        // Try explicit name fields first
        let name = v.get("fn_name")
            .or(v.get("name"))
            .or(v.get("tool_name"))
            .and_then(|n| n.as_str());
        if let Some(n) = name {
            return n.to_string();
        }
        // Parse from call_id: "tool_name:index" → "tool_name"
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
/// Parses the `"user:<uuid>:<display_name>"` format from AMS Phase 0.3+.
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
    (sender_info.default_name.clone(), sender_info.default_color.clone())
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
    SystemMsg(HistoryEntry),
    AgentMsg(HistoryEntry, String), // entry + agent name
}

impl DisplayItem {
    fn key(&self) -> String {
        match self {
            Self::UserMsg { entry: e, .. }
            | Self::AssistantMsg(e)
            | Self::SystemMsg(e) => format!("{}", e.created_at as i64),
            Self::ToolUse { key, .. } => key.clone(),
            Self::AgentMsg(e, _) => format!("{}", e.created_at as i64),
        }
    }

    /// Stable integer timestamp used for the DOM `id` on entry wrappers.
    /// Scroll-to-entry looks this up via `getElementById`.
    fn timestamp_id(&self) -> i64 {
        match self {
            Self::UserMsg { entry: e, .. }
            | Self::AssistantMsg(e)
            | Self::SystemMsg(e) => e.created_at as i64,
            Self::ToolUse { call_entry, result_entry, .. } => {
                call_entry
                    .as_ref()
                    .or(result_entry.as_ref())
                    .map(|e| e.created_at as i64)
                    .unwrap_or(0)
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
    // Dedupe keys by suffixing collisions with an incrementing counter. We
    // intentionally keep the first occurrence un-suffixed so that the common
    // case (no collision) produces the same key as before, preserving any
    // expand/collapse state the user had toggled.
    let mut seen: std::collections::HashMap<String, u32> = std::collections::HashMap::new();
    raw.into_iter()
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
                let tool_name = extract_tool_name(&entry.content);
                // Build a unique key. Timestamp-only keys collide when an agent
                // calls multiple tools in the same second (very common — agents
                // chain tools rapidly). The call_id (e.g. "bash:0") is globally
                // unique within an agent's history. Fall back to timestamp +
                // index if call_id is missing for any reason.
                let call_id = extract_call_id(&entry.content)
                    .unwrap_or_else(|| format!("ts{}-{}", entry.created_at as i64, i));
                let ts_i64 = entry.created_at as i64;
                let unique_key = format!("tool-{call_id}-{ts_i64}");
                // Check if this is a call (Assistant) followed by a result (Tool)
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
                    // Look ahead for matching ToolResponse
                    let next = entries.get(i + 1);
                    let has_result = next.is_some_and(|n| n.role == "Tool");
                    if has_result {
                        items.push(DisplayItem::ToolUse {
                            key: unique_key,
                            tool_name,
                            call_entry: Some(entry.clone()),
                            result_entry: Some(entries[i + 1].clone()),
                        });
                        i += 2;
                        continue;
                    }
                    // Standalone tool call (no result yet)
                    items.push(DisplayItem::ToolUse {
                        key: unique_key,
                        tool_name,
                        call_entry: Some(entry.clone()),
                        result_entry: None,
                    });
                } else {
                    // Standalone tool result (orphaned — shouldn't happen often)
                    items.push(DisplayItem::ToolUse {
                        key: unique_key,
                        tool_name,
                        call_entry: None,
                        result_entry: Some(entry.clone()),
                    });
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
            MessageKind::AgentToAgent(name) => items.push(DisplayItem::AgentMsg(entry.clone(), name)),
            MessageKind::SelfInternal => {} // dropped — see MessageKind::SelfInternal docs
        }
        i += 1;
    }
    items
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
    let mut local_stream_text = use_signal(|| Option::<String>::None);
    let mut last_stream_len = use_signal(|| 0usize);
    // Track which entries are expanded (tool calls, tool responses, agent messages)
    let mut expanded_set = use_signal(std::collections::HashSet::<String>::new);

    let tick = use_tick(10_000);

    // Reset state when agent changes (component is reused, not remounted)
    if *current_agent.read() != agent_id {
        current_agent.set(agent_id.clone());
        entries.set(Vec::new());
        offset.set(0);
        all_loaded.set(false);
        loading.set(false);
        initial_loaded.set(false);
        needs_scroll_bottom.set(false);
        is_at_bottom.set(true);
        last_stream_len.set(0);
        local_stream_text.set(None);
        expanded_set.set(std::collections::HashSet::new());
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
            entries.set(Vec::new());
            offset.set(0);
            all_loaded.set(false);
            loading.set(false);
            initial_loaded.set(false);
            needs_scroll_bottom.set(false);
            is_at_bottom.set(true);
            last_stream_len.set(0);
            local_stream_text.set(None);
            expanded_set.set(std::collections::HashSet::new());
        }
    });

    // Initial fetch (re-runs when current_agent changes)
    let _initial = use_resource(move || {
        let id = current_agent.read().clone();
        async move {
            if id.is_empty() || initial_loaded() {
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
                    web_sys::console::warn_1(&format!("fetch_history failed: {e}").into());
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
        let Some((tgt_agent, tgt_ts)) = target else { return };
        if tgt_agent != aid_scroll_target || !initial_loaded() {
            return;
        }
        let tgt_ts_i64 = tgt_ts as i64;
        let has = entries.read().iter().any(|e| (e.created_at as i64) == tgt_ts_i64);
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
                        // Best-effort smooth scroll via scrollIntoView. We use
                        // scroll_into_view_with_bool(true) which aligns to top;
                        // browser will clamp if already visible.
                        el.scroll_into_view_with_bool(true);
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

    // Drain this agent's SSE buffer. Now that the buffer is partitioned per
    // agent, we take the whole bucket atomically and dedup against `entries`.
    // Entries that were already in `entries` (REST refetch overlap) are
    // skipped; everything else is appended.
    let aid_drain = agent_id.clone();
    use_effect(move || {
        if !initial_loaded() || !history_stream.read().has_pending(&aid_drain) {
            return;
        }
        let pending = history_stream.write().take(&aid_drain);
        if pending.is_empty() {
            return;
        }
        let current = entries.read().clone();
        let fresh: Vec<HistoryEntry> = pending
            .into_iter()
            .filter(|entry| !current.contains(entry))
            .collect();
        if fresh.is_empty() {
            return;
        }

        // Clear pending "Sending..." bubbles for arriving user messages.
        // Match by `from` field (starts with "user") since `role` varies.
        let user_msg_count = fresh
            .iter()
            .filter(|e| e.from.as_deref().is_some_and(|f| f.starts_with("user")))
            .count();
        if user_msg_count > 0 {
            let mut ps = pending_sends.write();
            for _ in 0..user_msg_count {
                if let Some(idx) = ps.messages.iter().position(|(id, _)| id == &aid_drain) {
                    ps.messages.remove(idx);
                }
            }
        }

        let new_count = fresh.len() as u32;
        entries.write().extend(fresh);
        offset.set(offset() + new_count);
        // Clear streaming preview — finalized entries replace it in the same render
        local_stream_text.set(None);
        last_stream_len.set(0);
        if is_at_bottom() {
            needs_scroll_bottom.set(true);
        }
    });

    // Shadow global streaming state into local signal.
    // Only updates when new content arrives — never clears here.
    // The drain effect clears it when finalized entries arrive, making the swap atomic.
    let aid_stream = agent_id.clone();
    use_effect(move || {
        let text = streaming.read().streams.get(&aid_stream).cloned();
        if let Some(ref t) = text {
            let len = t.len();
            let prev = last_stream_len();
            if len != prev {
                local_stream_text.set(text);
                if len > prev && is_at_bottom() {
                    needs_scroll_bottom.set(true);
                }
                last_stream_len.set(len);
            }
        }
    });

    // Scroll to bottom when a pending send is added for this agent
    let aid_pending = agent_id.clone();
    use_effect(move || {
        let count = pending_sends.read().messages.iter()
            .filter(|(id, _)| id == &aid_pending)
            .count();
        if count > 0 && is_at_bottom() {
            needs_scroll_bottom.set(true);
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
            if scroll_top < 40 && !all_loaded() && !loading() {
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
                            web_sys::console::warn_1(
                                &format!("fetch_history (load more) failed: {e}").into(),
                            );
                        }
                    }
                    loading.set(false);
                });
            }
        }
    };

    let entry_list = entries.read().clone();
    let stream_text = local_stream_text.read().clone();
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
                default_color: "#3b82f6".to_string(),
                current_user_id: None,
            },
        }
    };

    // Agent title and status for labeling + executing indicator.
    let agent_node = graph_read.nodes.get(&agent_id);
    let agent_title = agent_node.map(|n| n.title.clone()).unwrap_or_default();
    let agent_executing = agent_node
        .is_some_and(|n| matches!(n.status, crate::models::AgentStatus::Executing));

    // Pre-process entries into display items, merging consecutive ToolCall + ToolResponse pairs.
    let display_items = build_display_items(&entry_list, &graph_read, &sender_info);

    // Dioxus 0.7 VDOM workaround: always-render these status banners with
    // display:none toggle. Conditional `if` blocks that insert/remove elements
    // during the data-arrival render cascade trigger HierarchyRequestError
    // crashes. Remove on Dioxus 0.8+.
    let initial_loading_display = if loading() && !initial_loaded() { "" } else { "display: none;" };
    let more_loading_display = if loading() && initial_loaded() { "" } else { "display: none;" };
    let empty_display = if entry_list.is_empty() && !loading() { "" } else { "display: none;" };

    rsx! {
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
                    agent_title: agent_title.clone(),
                    is_expanded: expanded_snapshot.contains(item_key),
                    tick: t,
                    on_toggle: {
                        let key = item_key.clone();
                        let mut set = expanded_set;
                        move |_| {
                            let mut s = set.write();
                            if s.contains(&key) {
                                s.remove(&key);
                            } else {
                                s.insert(key.clone());
                            }
                        }
                    },
                }
            }

            // Pending sends — optimistic "Sending..." bubbles for messages
            // the user has sent but SSE hasn't echoed yet.
            {
                let ps = pending_sends.read();
                let pending: Vec<_> = ps.messages.iter()
                    .filter(|(id, _)| id == &agent_id)
                    .map(|(_, text)| text.clone())
                    .collect();
                drop(ps);
                rsx! {
                    for (idx, text) in pending.iter().enumerate() {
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
                }
            }

            // Executing indicator — shown when agent is processing but hasn't
            // started streaming yet. Vanishes once StreamingPreview takes over.
            if agent_executing && stream_text.is_none() {
                div {
                    class: "flex justify-start",
                    div {
                        class: "px-3 py-2 text-xs text-gray-400 italic flex items-center gap-2",
                        span { class: "text-blue-400 animate-pulse", "●" }
                        "Processing…"
                    }
                }
            }

            if let Some(ref text) = stream_text {
                if !text.is_empty() {
                    StreamingPreview { text: text.clone() }
                }
            }
        }
    }
}

/// Dedicated component for the live LLM streaming preview bubble.
#[component]
fn StreamingPreview(text: String) -> Element {
    rsx! {
        div {
            class: "flex justify-start",
            div {
                class: "max-w-[85%] px-3 py-2 rounded-2xl rounded-tl-sm bg-gray-800/50 border border-gray-700/50 text-xs",
                div {
                    class: "flex items-center gap-2 mb-1",
                    span { class: "text-green-400 animate-pulse text-xs", "●" }
                }
                div {
                    class: "text-gray-300 break-words",
                    {render_text_with_files(&text, "Assistant")}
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
    agent_title: String,
    is_expanded: bool,
    tick: u64,
    on_toggle: EventHandler<()>,
) -> Element {
    let entry_dom_id = format!("history-entry-{}", item.timestamp_id());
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
                        on_toggle: move |_| on_toggle.call(()),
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
                        on_toggle: move |_| on_toggle.call(()),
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
        ("flex justify-end", "bg-blue-900/40 border border-blue-800/50", "border-right", "rounded-tr-sm", "text-right")
    } else {
        ("flex justify-start", "bg-gray-800/50 border border-gray-700/50", "border-left", "rounded-tl-sm", "text-left")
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
                    div {
                        class: "text-[10px] font-medium text-gray-400 mb-0.5",
                        "{agent_title}"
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
    let arrow = if expanded { "\u{25BC}" } else { "\u{25B6}" }; // ▼ or ▶
    // Extract a short result preview for the collapsed state
    let result_preview = result_content.as_ref().map(|c| {
        let raw = extract_tool_result_text(c);
        truncate_text(&raw, 60).to_string()
    });
    rsx! {
        div {
            class: "flex justify-start",
            div {
                class: "max-w-[90%] px-3 py-1.5 rounded-lg bg-amber-900/10 border border-amber-800/20 text-xs text-amber-300/70 cursor-pointer hover:bg-amber-900/20 transition-colors",
                onclick: move |_| on_toggle.call(()),
                div {
                    class: "flex items-center gap-2",
                    span { class: "text-amber-400/50", "{arrow}" }
                    span { class: "font-mono text-amber-300", "{tool_name}" }
                    if let Some(ref preview) = result_preview {
                        if !expanded {
                            span { class: "text-gray-500 truncate", "{preview}" }
                        }
                    }
                }
                if expanded {
                    div {
                        class: "mt-2 border-t border-amber-800/20 pt-2 text-gray-400",
                        if let Some(ref cc) = call_content {
                            div {
                                class: "mb-2",
                                {render_tool_call_args(cc)}
                            }
                        }
                        if let Some(ref rc) = result_content {
                            div {
                                span { class: "text-amber-400/60 font-mono text-[10px]", "result" }
                                pre {
                                    class: "mt-1 whitespace-pre-wrap break-words max-h-48 overflow-y-auto text-gray-400",
                                    {extract_tool_result_text(rc)}
                                }
                            }
                        }
                    }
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
                onclick: move |_| on_toggle.call(()),
                div {
                    class: "flex items-center gap-2",
                    span { class: "text-gray-400", "{arrow}" }
                    span { class: "font-medium text-purple-300", "{agent_name}" }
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

fn should_render_markdown(role: &str) -> bool {
    matches!(role, "assistant" | "user" | "Assistant" | "User")
}

/// Render a text segment (between `[File:]` markers) as markdown when the
/// role supports it, otherwise as plain pre-wrapped text. Each segment is
/// treated as its own block — attachment markers in the middle of a
/// paragraph will split it visually, which is fine since AMS virtually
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
    let mut remaining = text;
    while let Some(start) = remaining.find("[File: ") {
        let before = &remaining[..start];
        if !before.is_empty() {
            parts.push(render_segment(before, role));
        }
        let after_tag = &remaining[start + 7..]; // skip "[File: "
        if let Some(end) = after_tag.find(']') {
            let inner = &after_tag[..end]; // "filename (mime/type)"
            if let Some((filename, mime_rest)) = inner.rsplit_once(" (") {
                let mime_type = mime_rest.trim_end_matches(')');
                parts.push(rsx! {
                    FilePlaceholder {
                        filename: filename.to_string(),
                        mime_type: mime_type.to_string(),
                    }
                });
            } else {
                // Malformed placeholder — render as-is
                let raw = format!("[File: {inner}]");
                parts.push(rsx! { span { class: "text-gray-500 italic", "{raw}" } });
            }
            remaining = &after_tag[end + 1..];
        } else {
            break;
        }
    }
    if !remaining.is_empty() {
        parts.push(render_segment(remaining, role));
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
        Value::String(s) => {
            render_text_with_files(s, role)
        }
        Value::Object(map) => {
            if let Some(text) = map.get("Text").or(map.get("text")) {
                return render_text_with_files(text.as_str().unwrap_or(""), role);
            }
            if map.contains_key("ToolCall") || map.contains_key("tool_call") {
                return render_tool_call_args(value);
            }
            if map.contains_key("ToolResponse") || map.contains_key("tool_response") {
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
        Value::Object(map) => {
            if map.contains_key("Text") || map.contains_key("text") {
                let text = map
                    .get("Text")
                    .or(map.get("text"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                return rsx! { div { class: "mb-1", {render_text_with_files(text, role)} } };
            }
            if map.contains_key("ToolCall") || map.contains_key("tool_call") {
                return render_tool_call_args(item);
            }
            if map.contains_key("ToolResponse") || map.contains_key("tool_response") {
                let txt = extract_tool_result_text(item);
                return rsx! { pre { class: "text-gray-400 text-xs whitespace-pre-wrap mb-1", "{txt}" } };
            }
            // Fallback
            let json_str = serde_json::to_string_pretty(item).unwrap_or_default();
            rsx! {
                pre { class: "text-gray-400 text-xs overflow-x-auto whitespace-pre-wrap mb-1", "{json_str}" }
            }
        }
        Value::String(s) => {
            rsx! { div { class: "mb-1", {render_text_with_files(s, role)} } }
        }
        _ => {
            render_content(item, role)
        }
    }
}

/// Extract a plain-text preview from content for chips/dividers.
fn extract_text_preview(content: &Value, max_len: usize) -> String {
    let raw = match content {
        Value::String(s) => s.clone(),
        Value::Object(map) => {
            if let Some(text) = map.get("Text").or(map.get("text")).and_then(|v| v.as_str()) {
                text.to_string()
            } else {
                return String::new();
            }
        }
        Value::Array(arr) => {
            for item in arr {
                if let Some(text) = item.as_object().and_then(|m| {
                    m.get("Text").or(m.get("text")).and_then(|v| v.as_str())
                }) {
                    return truncate_text(text, max_len).to_string();
                }
            }
            return String::new();
        }
        _ => return String::new(),
    };
    let stripped = strip_envelope(&raw);
    truncate_text(stripped, max_len).to_string()
}

/// Find the ToolCall object inside content (handles both Object and Array shapes).
fn find_tool_call(content: &Value) -> Option<Value> {
    match content {
        Value::Object(map) => map.get("ToolCall").or(map.get("tool_call")).cloned(),
        Value::Array(arr) => arr.iter().find_map(|item| {
            item.as_object().and_then(|m| m.get("ToolCall").or(m.get("tool_call")).cloned())
        }),
        _ => None,
    }
}

/// Find the ToolResponse object inside content (handles both Object and Array shapes).
fn find_tool_response(content: &Value) -> Option<Value> {
    match content {
        Value::Object(map) => map.get("ToolResponse").or(map.get("tool_response")).cloned(),
        Value::Array(arr) => arr.iter().find_map(|item| {
            item.as_object().and_then(|m| m.get("ToolResponse").or(m.get("tool_response")).cloned())
        }),
        _ => None,
    }
}

/// Render tool call arguments as a compact key/value display.
fn render_tool_call_args(content: &Value) -> Element {
    let tc = find_tool_call(content).unwrap_or(Value::Null);
    let args = tc.get("fn_arguments")
        .or(tc.get("arguments"))
        .cloned()
        .unwrap_or(Value::Null);
    let args_str = if args.is_null() {
        String::new()
    } else {
        serde_json::to_string_pretty(&args).unwrap_or_default()
    };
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
    let tr = find_tool_response(content).unwrap_or(Value::Null);
    tr.get("content")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string()
}

