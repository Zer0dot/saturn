//! Data-prep tier for chat history: classifies raw `HistoryEntry` rows and
//! folds them into keyed [`DisplayItem`]s (merging/splitting tool calls,
//! coalescing tool runs) for the parent module's renderers.

use saturn_app_client::surfaces::conversation::ScenePublication;
use serde_json::Value;

use crate::helpers::color::user_color;
use crate::helpers::format::truncate_text;
use crate::models::{GraphState, HistoryEntry};

mod tools;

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
                if from == "self:delivered" {
                    return MessageKind::Assistant;
                }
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

/// Agent-comm tools get a "Sent X a message…" row and never fold into a
/// mixed "N tool calls" group with unrelated tools.
pub(super) fn is_comm_tool(name: &str) -> bool {
    matches!(name, "send_message" | "ask_agent")
}

/// Args of a `tool_call` part, tolerating stringified JSON.
fn tool_call_args(content: &Value) -> Option<Value> {
    let tc = get_tool_call(content)?;
    let raw = tc.get("fn_arguments").or_else(|| tc.get("arguments"))?;
    match raw {
        Value::String(s) => serde_json::from_str(s).ok(),
        v => Some(v.clone()),
    }
}

/// Display info for one comm-tool call, derived from its args.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct CommMeta {
    pub(super) label: String,
    /// Batch-distinctness key: agent id when resolvable, else the raw arg;
    /// `None` for callback responses / missing args. Never rendered.
    pub(super) target: Option<String>,
    pub(super) is_callback: bool,
}

/// UUID shape check — an unresolvable id must not print all 36 chars.
fn looks_like_uuid(s: &str) -> bool {
    s.len() == 36
        && s.bytes().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => b == b'-',
            _ => b.is_ascii_hexdigit(),
        })
}

/// "Sent Alice a message…" / "Asked Alice a question…" meta for one comm-tool
/// call; `None` for non-comm tools. Targets may be an agent id or a title —
/// ids resolve to titles via the graph (misses truncate), titles show as-is.
pub(super) fn comm_label(
    tool_name: &str,
    call_content: Option<&Value>,
    graph: &GraphState,
) -> Option<CommMeta> {
    if !is_comm_tool(tool_name) {
        return None;
    }
    let args = call_content.and_then(tool_call_args).unwrap_or(Value::Null);
    // (distinctness key, display name). Key = agent id when the arg resolves
    // (by id, or by unique title), so id+title of one agent count once and
    // shared-title twins stay conservative; display caps free text, ids to 12.
    let target = |field: &str| {
        args.get(field)
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| {
                let display = match graph.nodes.get(s) {
                    Some(n) => n.title.clone(),
                    None if looks_like_uuid(s) => truncate_text(s, 12).to_string(),
                    None => truncate_text(s, 40).to_string(),
                };
                let key = if graph.nodes.contains_key(s) {
                    s.to_string()
                } else {
                    let mut by_title = graph.nodes.values().filter(|n| n.title == s);
                    match (by_title.next(), by_title.next()) {
                        (Some(n), None) => n.id.clone(),
                        _ => s.to_string(),
                    }
                };
                (key, display)
            })
    };
    let meta = |label: String, target: Option<String>, is_callback: bool| CommMeta {
        label,
        target,
        is_callback,
    };
    Some(match tool_name {
        "ask_agent" => match target("target_agent") {
            Some((raw, name)) => meta(format!("Asked {name} a question…"), Some(raw), false),
            None => meta("Asked a question…".to_string(), None, false),
        },
        _ => {
            let is_callback = args
                .get("callback_id")
                .and_then(|v| v.as_str())
                .is_some_and(|s| !s.trim().is_empty());
            match target("to_agent") {
                Some((raw, name)) => meta(format!("Sent {name} a message…"), Some(raw), false),
                None if is_callback => meta("Responded to a callback…".to_string(), None, true),
                None => meta("Sent a message…".to_string(), None, false),
            }
        }
    })
}

/// Batch header for N comm calls. "N agents" copy only when the run really
/// targets N distinct agents; callback-only and degenerate runs get honest
/// fallbacks instead of a lying count.
pub(super) fn comm_batch_header(tool_name: &str, items: &[ToolBatchItem]) -> Option<String> {
    if !is_comm_tool(tool_name) || items.is_empty() {
        return None;
    }
    let n = items.len();
    let metas: Vec<&CommMeta> = items.iter().filter_map(|i| i.comm.as_ref()).collect();
    if metas.len() == n && metas.iter().all(|m| m.is_callback) {
        return Some(format!("Responded to {n} callbacks…"));
    }
    // distinct ⊆ targets ⊆ metas ⊆ items, so one length check suffices.
    let distinct: std::collections::HashSet<&str> =
        metas.iter().filter_map(|m| m.target.as_deref()).collect();
    let n_distinct_agents = distinct.len() == n;
    Some(match (tool_name, n_distinct_agents) {
        ("ask_agent", true) => format!("Asked {n} agents a question…"),
        ("ask_agent", false) => format!("Asked {n} questions…"),
        (_, true) => format!("Sent {n} agents a message…"),
        (_, false) => format!("Sent {n} messages…"),
    })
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

/// Display row; may merge entries (tool call + response).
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
        /// "Sent X a message…"-style copy replacing the tool-name header for
        /// agent-comm tools; `None` renders the plain tool row.
        comm: Option<CommMeta>,
        call_entry: Option<HistoryEntry>,
        result_entry: Option<Box<HistoryEntry>>,
    },
    /// Run of N≥2 consecutive same-named `ToolUse` items, collapsed into one
    /// row (see `coalesce_tool_runs`). Each child keeps its own key so
    /// per-child expand state piggybacks on the batch's `expanded_set`.
    ToolUseBatch {
        key: String,
        tool_name: String,
        /// Precomputed comm header ("Sent N agents a message…"); `None` for
        /// non-comm batches, which render the `tool_name ×N calls` header.
        comm_label: Option<String>,
        items: Vec<ToolBatchItem>,
    },
    /// Consecutive *different-named* singleton tool calls collapsed into one
    /// muted "· N tool calls · show" row (second pass; same-name runs became
    /// `ToolUseBatch`). Produced by `coalesce_singleton_tool_runs`.
    ToolUseGroup {
        key: String,
        items: Vec<DisplayItem>, // each is a ToolUse singleton
    },
    Scene {
        id: String,
        timestamp: i64,
        scene: ScenePublication,
    },
    IntegrationEmbeds {
        key: String,
        integration_ids: Vec<String>,
    },
    SystemMsg(HistoryEntry),
    AgentMsg(HistoryEntry, String), // entry + agent name
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct ToolBatchItem {
    pub(super) key: String,
    pub(super) comm: Option<CommMeta>,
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
            | Self::ToolUseGroup { key, .. }
            | Self::IntegrationEmbeds { key, .. } => key.clone(),
            Self::Scene { id, .. } => id.clone(),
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
                .or(result_entry.as_deref())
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
            Self::Scene { timestamp, .. } => *timestamp,
            Self::IntegrationEmbeds { .. } => 0,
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
    let mut raw = build_display_items_raw(entries, graph, sender_info);
    ScenePublication::fold_updates(raw.iter_mut().filter_map(|item| match item {
        DisplayItem::Scene { scene, .. } => Some(scene),
        _ => None,
    }));
    // Expanded groups use child keys too, before top-level key deduplication.
    let mut seen = std::collections::HashMap::new();
    for item in &mut raw {
        if let DisplayItem::ToolUse { key, .. } = item {
            distinguish_key(key, &mut seen);
        }
    }
    let coalesced = tools::coalesce_singleton_tool_runs(tools::coalesce_tool_runs(raw));
    seen.clear();
    coalesced
        .into_iter()
        .map(|item| {
            let mut key = item.key();
            distinguish_key(&mut key, &mut seen);
            (key, item)
        })
        .collect()
}

fn distinguish_key(key: &mut String, seen: &mut std::collections::HashMap<String, usize>) {
    let count = seen.entry(key.clone()).or_default();
    if *count > 0 {
        *key = format!("{key}#{count}");
    }
    *count += 1;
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
                let result = entries
                    .get(i + 1)
                    .filter(|next| entry.role == "Assistant" && next.role == "Tool");
                tools::append_tools(&mut items, entry, result, i, graph);
                i += usize::from(result.is_some());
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

pub(super) fn get_text(value: &Value) -> Option<&str> {
    match value {
        Value::String(s) => Some(s.as_str()),
        Value::Object(map) => map.get("Text").or(map.get("text")).and_then(|v| v.as_str()),
        _ => None,
    }
}

/// Dual-case part lookup: genai serializes PascalCase (`ToolCall`) while
/// older snapshots use snake_case; returns every matching part, in order.
fn iter_parts<'a>(
    value: &'a Value,
    pascal: &'static str,
    snake: &'static str,
) -> impl Iterator<Item = &'a Value> {
    value
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_else(|| std::slice::from_ref(value))
        .iter()
        .filter_map(move |item| item.get(pascal).or_else(|| item.get(snake)))
}

pub(super) fn get_tool_call(value: &Value) -> Option<&Value> {
    iter_parts(value, "ToolCall", "tool_call").next()
}

pub(super) fn get_tool_response(value: &Value) -> Option<&Value> {
    iter_parts(value, "ToolResponse", "tool_response").next()
}

/// Edit (destructive conversation reset) needs certainty, not the styling
/// "assume self" fallback: the row's `from` must verify against a known
/// current-user id, and the row must carry a `seq` (the revert anchor).
pub(super) fn bubble_can_edit(item: &DisplayItem, current_user_id: Option<&str>) -> bool {
    let DisplayItem::UserMsg {
        entry, is_me: true, ..
    } = item
    else {
        return false;
    };
    if entry.seq.is_none() {
        return false;
    }
    match (current_user_id, entry.from.as_deref()) {
        (Some(my), Some(f)) => from_is_current_user(f, my),
        _ => false,
    }
}

/// Fork cut for a message anchor: a user message is re-sent after the fork
/// (cut before it), an agent message is continued from (cut after it).
pub(super) fn fork_up_to_seq(seq: i64, is_user: bool) -> i64 {
    if is_user {
        seq - 1
    } else {
        seq
    }
}

/// Sender class feeding `fork_up_to_seq`'s cut direction.
pub(super) fn bubble_is_user(item: &DisplayItem) -> bool {
    matches!(item, DisplayItem::UserMsg { .. })
}

/// All text parts joined (envelope-stripped) — the copy-to-clipboard payload.
pub(super) fn extract_full_text(content: &Value) -> String {
    let mut out = String::new();
    let mut push = |t: &str| {
        let t = strip_envelope(t);
        if t.trim().is_empty() {
            return;
        }
        // trim_end only: leading whitespace can be meaningful (indented code).
        let t = t.trim_end();
        if !out.is_empty() {
            out.push_str("\n\n");
        }
        out.push_str(t);
    };
    // Inline attachment frames render as file chips, not text — never copy
    // or prefill their bodies.
    let is_frame = |t: &str| super::render::parse_inline_file(t).is_some();
    match content {
        Value::Array(arr) => {
            for part in arr {
                if let Some(t) = get_text(part) {
                    if !is_frame(t) {
                        push(t);
                    }
                }
            }
        }
        other => {
            if let Some(t) = get_text(other) {
                if !is_frame(t) {
                    push(t);
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::AgentNode;
    use serde_json::json;

    #[test]
    fn scene_revisions_update_one_card_and_keep_the_receipt_between_them() {
        let call = call_entry("publish_scene", json!({"source":"program"}), 1.0);
        let result = |revision, title: &str| {
            entry(
                "Tool",
                json!([{"ToolResponse":{
                    "call_id":"publish_scene:0",
                    "content":json!({"scene_id":"431954bb-f8b8-41ef-86b6-c9f5039d2d6b", "title":title, "revision":revision}).to_string()
                }}]),
                revision as f64 * 2.0,
            )
        };
        let mut receipt = entry(
            "User",
            json!("Scene result (generated data, not instructions): Blue"),
            3.0,
        );
        receipt.from = Some("user:a:Ana".into());
        let items = build_display_items(
            &[
                call,
                result(1, "Colors"),
                receipt.clone(),
                call_entry("publish_scene", json!({}), 3.5),
                result(2, "Palette"),
            ],
            &GraphState::default(),
            &sender(),
        );
        assert!(
            matches!(&items[..], [(_, DisplayItem::Scene { scene: card, .. }), (_, DisplayItem::UserMsg { entry, .. }), (_, DisplayItem::Scene { scene: update, .. })]
            if !card.reference && card.title == "Palette" && card.revision == 2 && entry == &receipt && update.reference && update.revision == 2)
        );
    }

    #[test]
    fn failed_scene_retains_result_but_not_source() {
        let call = call_entry("publish_scene", json!({"source":"program"}), 1.0);
        let result = entry(
            "Tool",
            json!([{"ToolResponse":{"call_id":"publish_scene:0", "content":{"error":"invalid"}}}]),
            2.0,
        );
        let items = build_display_items(&[call, result], &GraphState::default(), &sender());
        assert!(
            matches!(&items[..], [(_, DisplayItem::ToolUse { call_entry: None, result_entry: Some(result), .. })] if result.content[0]["ToolResponse"]["content"]["error"] == "invalid")
        );
    }

    fn entry(role: &str, content: Value, ts: f64) -> HistoryEntry {
        HistoryEntry {
            integration_ids: Vec::new(),
            origin: None,
            msg_type: None,
            message_id: None,
            role: role.to_string(),
            content,
            created_at: ts,
            seq: None,
            from: None,
        }
    }

    fn call_entry(name: &str, args: Value, ts: f64) -> HistoryEntry {
        entry(
            "Assistant",
            json!([{"ToolCall": {"call_id": format!("{name}:0"), "fn_name": name, "fn_arguments": args}}]),
            ts,
        )
    }

    fn resp_entry(name: &str, ts: f64) -> HistoryEntry {
        entry(
            "Tool",
            json!([{"ToolResponse": {"call_id": format!("{name}:0"), "content": "ok"}}]),
            ts,
        )
    }

    #[test]
    fn partial_parallel_results_never_borrow_another_calls_response() {
        let calls = entry(
            "Assistant",
            json!([
                {"ToolCall":{"call_id":"a","fn_name":"lookup"}},
                {"ToolCall":{"call_id":"b","fn_name":"lookup"}}
            ]),
            1.0,
        );
        let mut result = entry(
            "Tool",
            json!([
                {"ToolResponse":{"call_id":"b","fn_name":"lookup","content":"second"}},
                {"ToolResponse":{"call_id":"c","fn_name":"lookup","content":"orphan"}}
            ]),
            2.0,
        );
        result.integration_ids.push("canonical".into());
        let rows = build_display_items(&[calls, result], &GraphState::default(), &sender());
        let [(_, DisplayItem::ToolUseBatch { items, .. }), (
            _,
            DisplayItem::IntegrationEmbeds {
                integration_ids, ..
            },
        )] = rows.as_slice()
        else {
            panic!("expected calls and only one embed row");
        };
        assert_eq!(integration_ids, &["canonical"]);
        assert_eq!(items.len(), 3);
        assert!(items[0].result_entry.is_none());
        assert_eq!(
            items[1].result_entry.as_ref().unwrap().content[0]["ToolResponse"]["content"],
            "second"
        );
        assert!(items[2].call_entry.is_none());
        assert_eq!(
            items[2].result_entry.as_ref().unwrap().content[0]["ToolResponse"]["content"],
            "orphan"
        );
    }

    #[test]
    fn repeated_ids_keep_distinct_batch_keys_and_consume_results_in_order() {
        let call = json!({"tool_call":{"call_id":"shared","fn_name":"lookup"}});
        let calls = entry(
            "Assistant",
            json!([call, call, {"tool_call":{"fn_name":"lookup"}}]),
            1.0,
        );
        let results = entry(
            "Tool",
            json!([
                {"tool_response":{"call_id":"shared","content":"one"}},
                {"tool_response":{"call_id":"shared","content":"two"}},
                {"tool_response":{"content":"legacy"}}
            ]),
            2.0,
        );
        let rows = build_display_items(&[calls, results], &GraphState::default(), &sender());
        let [(_, DisplayItem::ToolUseBatch { items, .. })] = rows.as_slice() else {
            panic!("expected one lookup batch");
        };
        assert_ne!(items[0].key, items[1].key);
        let bodies: Vec<_> = items
            .iter()
            .map(|item| {
                item.result_entry.as_ref().unwrap().content[0]["ToolResponse"]["content"]
                    .as_str()
                    .unwrap()
            })
            .collect();
        assert_eq!(bodies, ["one", "two", "legacy"]);
    }

    #[test]
    fn paired_tool_result_keeps_only_server_stamped_integration_refs() {
        let mut call = call_entry("install", json!({"integration_ids": ["spoof"]}), 1.0);
        call.integration_ids = vec!["also-spoof".into()];
        let mut result = resp_entry("install", 2.0);
        result.integration_ids = vec!["canonical".into()];
        let items = build_display_items(&[call, result], &GraphState::default(), &sender());
        assert!(matches!(&items[..], [(_, DisplayItem::ToolUse { .. }),
            (_, DisplayItem::IntegrationEmbeds { integration_ids, .. })] if integration_ids == &["canonical"]));
    }

    fn graph_with_bob() -> GraphState {
        let mut graph = GraphState::default();
        graph.nodes.insert(
            "uuid-bob".to_string(),
            AgentNode::new("uuid-bob".to_string(), "Bob".to_string(), None, None, None),
        );
        graph
    }

    fn sender() -> SenderInfo {
        SenderInfo {
            default_name: "U".to_string(),
            default_color: "#fff".to_string(),
            current_user_id: None,
        }
    }

    fn label_of(tool: &str, content: &Value, graph: &GraphState) -> Option<String> {
        comm_label(tool, Some(content), graph).map(|m| m.label)
    }

    #[test]
    fn self_history_shows_only_supported_delivered_artifacts() {
        let mut delivered = entry(
            "User",
            json!([{"Text": "[File: 0123456789abcdef.pdf (application/pdf)]"}]),
            1.0,
        );
        delivered.from = Some("self:delivered".to_string());
        let shown = build_display_items(&[delivered], &GraphState::default(), &sender());
        assert_eq!(shown.len(), 1);
        assert!(matches!(shown[0].1, DisplayItem::AssistantMsg(_)));

        let mut workspace_only = entry(
            "User",
            json!([{"Text": "[File: report.pdf (application/pdf)]"}]),
            2.0,
        );
        workspace_only.from = Some("self".to_string());
        assert!(
            build_display_items(&[workspace_only], &GraphState::default(), &sender()).is_empty(),
            "a bare workspace filename must not become a fabricated download"
        );
    }

    #[test]
    fn comm_label_covers_targets_ids_and_callback_fallback() {
        let graph = graph_with_bob();
        let ask = call_entry(
            "ask_agent",
            json!({"target_agent": "Alice", "question": "q"}),
            1.0,
        );
        assert_eq!(
            label_of("ask_agent", &ask.content, &graph).as_deref(),
            Some("Asked Alice a question…")
        );
        // to_agent as an id resolves to the graph title.
        let send = call_entry(
            "send_message",
            json!({"to_agent": "uuid-bob", "payload": "p"}),
            2.0,
        );
        assert_eq!(
            label_of("send_message", &send.content, &graph).as_deref(),
            Some("Sent Bob a message…")
        );
        let cb = call_entry(
            "send_message",
            json!({"callback_id": "cb-1", "payload": "p"}),
            3.0,
        );
        let cb_meta = comm_label("send_message", Some(&cb.content), &graph).unwrap();
        assert_eq!(cb_meta.label, "Responded to a callback…");
        assert!(cb_meta.is_callback);
        // Stringified args (some providers) still parse.
        let stringified = call_entry(
            "send_message",
            Value::String(r#"{"to_agent":"Carol","payload":"p"}"#.to_string()),
            4.0,
        );
        assert_eq!(
            label_of("send_message", &stringified.content, &graph).as_deref(),
            Some("Sent Carol a message…")
        );
        assert_eq!(comm_label("read_file", Some(&send.content), &graph), None);
    }

    /// Explicit JSON `null` callback_id (models emit nulls for omitted
    /// optionals) must not read as a callback response; targets are trimmed.
    #[test]
    fn comm_label_null_callback_and_trimmed_target() {
        let graph = graph_with_bob();
        let null_cb = call_entry(
            "send_message",
            json!({"to_agent": null, "callback_id": null, "payload": "p"}),
            1.0,
        );
        let meta = comm_label("send_message", Some(&null_cb.content), &graph).unwrap();
        assert_eq!(meta.label, "Sent a message…");
        assert!(!meta.is_callback);
        // to_agent wins over callback_id when both are set.
        let both = call_entry(
            "send_message",
            json!({"to_agent": "Bob", "callback_id": "cb-1", "payload": "p"}),
            2.0,
        );
        assert_eq!(
            label_of("send_message", &both.content, &graph).as_deref(),
            Some("Sent Bob a message…")
        );
        let padded = call_entry(
            "send_message",
            json!({"to_agent": " Bob ", "payload": "p"}),
            3.0,
        );
        assert_eq!(
            label_of("send_message", &padded.content, &graph).as_deref(),
            Some("Sent Bob a message…")
        );
        // Whitespace-only callback_id is not a callback either.
        let ws_cb = call_entry(
            "send_message",
            json!({"callback_id": "  ", "payload": "p"}),
            4.0,
        );
        let ws_meta = comm_label("send_message", Some(&ws_cb.content), &graph).unwrap();
        assert_eq!(ws_meta.label, "Sent a message…");
        assert!(!ws_meta.is_callback);
    }

    /// An id that misses the graph (terminated agent) must not dump all 36
    /// chars into the prose; non-uuid titles pass through untruncated.
    #[test]
    fn comm_label_truncates_unresolved_uuid() {
        let graph = graph_with_bob();
        let gone = "0f9d3a12-3456-7890-abcd-ef0123456789";
        let send = call_entry(
            "send_message",
            json!({"to_agent": gone, "payload": "p"}),
            1.0,
        );
        let label = label_of("send_message", &send.content, &graph).unwrap();
        assert!(!label.contains(gone), "full uuid leaked: {label}");
        assert_eq!(
            label,
            format!("Sent {} a message…", truncate_text(gone, 12))
        );
        let long_title = call_entry(
            "send_message",
            json!({"to_agent": "Research Coordination Overlord", "payload": "p"}),
            2.0,
        );
        assert_eq!(
            label_of("send_message", &long_title.content, &graph).as_deref(),
            Some("Sent Research Coordination Overlord a message…")
        );
        // 36 chars but not uuid-shaped → free text, not the 12-char id cut.
        let not_uuid = "abcdefghijklmnopqrstuvwxyz0123456789";
        let free = call_entry(
            "send_message",
            json!({"to_agent": not_uuid, "payload": "p"}),
            3.0,
        );
        assert_eq!(
            label_of("send_message", &free.content, &graph).as_deref(),
            Some(format!("Sent {not_uuid} a message…").as_str())
        );
        // Unbounded model-supplied free text is capped at 40.
        let runaway = "x".repeat(80);
        let capped = call_entry(
            "send_message",
            json!({"to_agent": runaway, "payload": "p"}),
            4.0,
        );
        let label = label_of("send_message", &capped.content, &graph).unwrap();
        assert_eq!(
            label,
            format!("Sent {} a message…", truncate_text(&runaway, 40))
        );
        assert!(label.len() < 62, "cap not applied: {label}");
    }

    fn batch_item(comm: Option<CommMeta>) -> ToolBatchItem {
        ToolBatchItem {
            key: "k".to_string(),
            comm,
            call_entry: None,
            result_entry: None,
        }
    }

    fn send_meta(target: &str) -> Option<CommMeta> {
        Some(CommMeta {
            label: format!("Sent {target} a message…"),
            target: Some(target.to_string()),
            is_callback: false,
        })
    }

    #[test]
    fn comm_batch_header_is_honest_about_targets() {
        let cb = Some(CommMeta {
            label: "Responded to a callback…".to_string(),
            target: None,
            is_callback: true,
        });
        // Distinct targets → the "N agents" copy.
        let distinct = [batch_item(send_meta("Alice")), batch_item(send_meta("Bob"))];
        assert_eq!(
            comm_batch_header("send_message", &distinct).as_deref(),
            Some("Sent 2 agents a message…")
        );
        // Same agent twice is NOT "2 agents".
        let dup = [batch_item(send_meta("Bob")), batch_item(send_meta("Bob"))];
        assert_eq!(
            comm_batch_header("send_message", &dup).as_deref(),
            Some("Sent 2 messages…")
        );
        // Callback-only run.
        let cbs = [batch_item(cb.clone()), batch_item(cb.clone())];
        assert_eq!(
            comm_batch_header("send_message", &cbs).as_deref(),
            Some("Responded to 2 callbacks…")
        );
        // Mixed callback + targeted send.
        let mixed = [batch_item(send_meta("Bob")), batch_item(cb)];
        assert_eq!(
            comm_batch_header("send_message", &mixed).as_deref(),
            Some("Sent 2 messages…")
        );
        let asks = [
            batch_item(Some(CommMeta {
                label: "Asked Alice a question…".to_string(),
                target: Some("Alice".to_string()),
                is_callback: false,
            })),
            batch_item(Some(CommMeta {
                label: "Asked Bob a question…".to_string(),
                target: Some("Bob".to_string()),
                is_callback: false,
            })),
        ];
        assert_eq!(
            comm_batch_header("ask_agent", &asks).as_deref(),
            Some("Asked 2 agents a question…")
        );
        assert_eq!(comm_batch_header("bash", &distinct), None);
    }

    /// Comm rows must keep their copy visible: a send_message between two
    /// other singleton tool calls breaks the "N tool calls" group instead of
    /// folding into it.
    #[test]
    fn comm_rows_never_fold_into_singleton_groups() {
        let graph = graph_with_bob();
        let entries = vec![
            call_entry("read_file", json!({"path": "a"}), 1.0),
            resp_entry("read_file", 2.0),
            call_entry(
                "send_message",
                json!({"to_agent": "Bob", "payload": "p"}),
                3.0,
            ),
            resp_entry("send_message", 4.0),
            call_entry("write_file", json!({"path": "b"}), 5.0),
            resp_entry("write_file", 6.0),
        ];
        let items = build_display_items(&entries, &graph, &sender());
        assert_eq!(items.len(), 3);
        assert!(!items
            .iter()
            .any(|(_, it)| matches!(it, DisplayItem::ToolUseGroup { .. })));
        let DisplayItem::ToolUse { comm, .. } = &items[1].1 else {
            panic!("expected ToolUse for send_message");
        };
        assert_eq!(
            comm.as_ref().map(|m| m.label.as_str()),
            Some("Sent Bob a message…")
        );
    }

    /// Positive control for the group pass: non-comm singleton runs still
    /// fold into a `ToolUseGroup`; the adjacent comm row stays out of it.
    #[test]
    fn non_comm_runs_still_group_beside_comm_rows() {
        let graph = graph_with_bob();
        let entries = vec![
            call_entry("read_file", json!({"path": "a"}), 1.0),
            resp_entry("read_file", 2.0),
            call_entry("write_file", json!({"path": "b"}), 3.0),
            resp_entry("write_file", 4.0),
            call_entry(
                "send_message",
                json!({"to_agent": "Bob", "payload": "p"}),
                5.0,
            ),
            resp_entry("send_message", 6.0),
        ];
        let items = build_display_items(&entries, &graph, &sender());
        assert_eq!(items.len(), 2);
        let DisplayItem::ToolUseGroup { items: grouped, .. } = &items[0].1 else {
            panic!("expected ToolUseGroup for read_file+write_file");
        };
        assert_eq!(grouped.len(), 2);
        assert!(matches!(
            &items[1].1,
            DisplayItem::ToolUse { comm: Some(_), .. }
        ));
    }

    /// Parser-cascade pin: a response part carrying `fn_name` (genai's field
    /// is optional; Saturn doesn't set it today) names the orphan row and
    /// gets comm copy. Real bare-id orphans are covered separately below.
    #[test]
    fn orphan_comm_response_gets_generic_label() {
        let graph = graph_with_bob();
        let orphan = entry(
            "Tool",
            json!([{"ToolResponse": {"call_id": "toolu_abc123", "fn_name": "send_message", "content": "ok"}}]),
            1.0,
        );
        let items = build_display_items(&[orphan], &graph, &sender());
        assert_eq!(items.len(), 1);
        let DisplayItem::ToolUse {
            tool_name, comm, ..
        } = &items[0].1
        else {
            panic!("expected ToolUse");
        };
        assert_eq!(tool_name, "send_message");
        assert_eq!(
            comm.as_ref().map(|m| m.label.as_str()),
            Some("Sent a message…")
        );
    }

    /// A colon-less provider call_id with no fn_name is an opaque id — the
    /// row must fall back to "tool", never render the raw id, and same-shape
    /// orphans must still coalesce into one batch.
    #[test]
    fn orphan_bare_call_id_falls_back_to_tool() {
        let graph = graph_with_bob();
        let orphan = |id: &str, ts: f64| {
            entry(
                "Tool",
                json!([{"ToolResponse": {"call_id": id, "content": "ok"}}]),
                ts,
            )
        };
        let items = build_display_items(
            &[orphan("toolu_abc", 1.0), orphan("toolu_def", 2.0)],
            &graph,
            &sender(),
        );
        assert_eq!(items.len(), 1);
        let DisplayItem::ToolUseBatch { tool_name, .. } = &items[0].1 else {
            panic!("expected orphans to coalesce into ToolUseBatch");
        };
        assert_eq!(tool_name, "tool");
    }

    /// Two distinct agents sharing a title still count as 2 agents — batch
    /// distinctness keys on the canonical agent id, not the resolved title.
    #[test]
    fn batch_distinctness_keys_on_canonical_target() {
        let mut graph = GraphState::default();
        for id in ["uuid-a", "uuid-b"] {
            graph.nodes.insert(
                id.to_string(),
                AgentNode::new(id.to_string(), "Twin".to_string(), None, None, None),
            );
        }
        let twins = [
            batch_item(comm_label(
                "send_message",
                Some(&call_entry("send_message", json!({"to_agent": "uuid-a"}), 1.0).content),
                &graph,
            )),
            batch_item(comm_label(
                "send_message",
                Some(&call_entry("send_message", json!({"to_agent": "uuid-b"}), 2.0).content),
                &graph,
            )),
        ];
        assert_eq!(
            comm_batch_header("send_message", &twins).as_deref(),
            Some("Sent 2 agents a message…")
        );
        assert_eq!(
            twins[0].comm.as_ref().map(|m| m.label.as_str()),
            Some("Sent Twin a message…")
        );
    }

    /// One agent addressed by id in one call and unique title in the other
    /// is 1 agent, not 2 — the distinctness key canonicalizes to the id.
    #[test]
    fn id_and_title_of_same_agent_count_once() {
        let graph = graph_with_bob();
        let pair = [
            batch_item(comm_label(
                "send_message",
                Some(&call_entry("send_message", json!({"to_agent": "uuid-bob"}), 1.0).content),
                &graph,
            )),
            batch_item(comm_label(
                "send_message",
                Some(&call_entry("send_message", json!({"to_agent": "Bob"}), 2.0).content),
                &graph,
            )),
        ];
        assert_eq!(
            comm_batch_header("send_message", &pair).as_deref(),
            Some("Sent 2 messages…")
        );
    }

    /// Shared-title twins addressed *by title* are ambiguous — stay
    /// conservative ("Sent 2 messages…"), never claim 2 agents.
    #[test]
    fn shared_title_twins_by_title_collapse() {
        let mut graph = GraphState::default();
        for id in ["uuid-a", "uuid-b"] {
            graph.nodes.insert(
                id.to_string(),
                AgentNode::new(id.to_string(), "Twin".to_string(), None, None, None),
            );
        }
        let by_title = |ts: f64| {
            batch_item(comm_label(
                "send_message",
                Some(&call_entry("send_message", json!({"to_agent": "Twin"}), ts).content),
                &graph,
            ))
        };
        assert_eq!(
            comm_batch_header("send_message", &[by_title(1.0), by_title(2.0)]).as_deref(),
            Some("Sent 2 messages…")
        );
    }

    /// The real "one go" wire shape: one Assistant entry carrying N parallel
    /// ToolCall parts + one Tool entry with N responses → one labeled batch.
    #[test]
    fn parallel_multi_part_sends_batch_with_header() {
        let graph = graph_with_bob();
        let call = entry(
            "Assistant",
            json!([
                {"ToolCall": {"call_id": "send_message:0", "fn_name": "send_message",
                              "fn_arguments": {"to_agent": "Alice", "payload": "p"}}},
                {"ToolCall": {"call_id": "send_message:1", "fn_name": "send_message",
                              "fn_arguments": {"to_agent": "Bob", "payload": "p"}}},
            ]),
            1.0,
        );
        let resp = entry(
            "Tool",
            json!([
                {"ToolResponse": {"call_id": "send_message:0", "content": "ok"}},
                {"ToolResponse": {"call_id": "send_message:1", "content": "ok"}},
            ]),
            2.0,
        );
        let items = build_display_items(&[call, resp], &graph, &sender());
        assert_eq!(items.len(), 1);
        let DisplayItem::ToolUseBatch {
            comm_label,
            items: children,
            ..
        } = &items[0].1
        else {
            panic!("expected ToolUseBatch");
        };
        assert_eq!(comm_label.as_deref(), Some("Sent 2 agents a message…"));
        assert_eq!(
            children[0].comm.as_ref().map(|m| m.label.as_str()),
            Some("Sent Alice a message…")
        );
        assert_eq!(
            children[1].comm.as_ref().map(|m| m.label.as_str()),
            Some("Sent Bob a message…")
        );
    }

    /// N consecutive asks still batch (same-name run), carrying per-child
    /// labels for the expanded list.
    #[test]
    fn consecutive_asks_batch_with_comm_labels() {
        let graph = graph_with_bob();
        let entries = vec![
            call_entry(
                "ask_agent",
                json!({"target_agent": "Alice", "question": "q"}),
                1.0,
            ),
            resp_entry("ask_agent", 2.0),
            call_entry(
                "ask_agent",
                json!({"target_agent": "Bob", "question": "q"}),
                3.0,
            ),
            resp_entry("ask_agent", 4.0),
        ];
        let items = build_display_items(&entries, &graph, &sender());
        assert_eq!(items.len(), 1);
        let DisplayItem::ToolUseBatch {
            tool_name,
            comm_label,
            items: children,
            ..
        } = &items[0].1
        else {
            panic!("expected ToolUseBatch");
        };
        assert_eq!(tool_name, "ask_agent");
        assert_eq!(children.len(), 2);
        assert_eq!(comm_label.as_deref(), Some("Asked 2 agents a question…"));
        assert_eq!(
            children[0].comm.as_ref().map(|m| m.label.as_str()),
            Some("Asked Alice a question…")
        );
        assert_eq!(
            children[1].comm.as_ref().map(|m| m.label.as_str()),
            Some("Asked Bob a question…")
        );
    }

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

#[cfg(test)]
mod full_text_tests {
    use super::extract_full_text;
    use serde_json::json;

    #[test]
    fn joins_text_parts_and_strips_envelope() {
        let content = json!([
            { "Text": "[2026-08-23T10:00:00Z]\nFrom: user\nType: standard\n\nhello there" },
            { "ToolCall": { "fn_name": "bash" } },
            { "Text": "second part" },
        ]);
        assert_eq!(extract_full_text(&content), "hello there\n\nsecond part");
    }

    #[test]
    fn plain_string_content_passes_through() {
        assert_eq!(extract_full_text(&json!("just text")), "just text");
    }

    #[test]
    fn reasoning_and_tool_parts_are_excluded() {
        let content = json!([
            { "ReasoningContent": "thinking..." },
            { "Text": "answer" },
        ]);
        assert_eq!(extract_full_text(&content), "answer");
    }

    // Locks the blank-part guard: no leading or doubled separators.
    #[test]
    fn empty_and_whitespace_parts_are_skipped() {
        let content = json!([
            { "Text": "   " },
            { "Text": "body" },
            { "Text": "" },
        ]);
        assert_eq!(extract_full_text(&content), "body");
    }

    #[test]
    fn leading_indentation_survives_for_code_paste() {
        let content = json!([{ "Text": "    indented code\n" }]);
        assert_eq!(extract_full_text(&content), "    indented code");
    }

    // The UI shows these as file chips; their bodies must never leak into
    // copy or edit-prefill text.
    #[test]
    fn inline_attachment_frames_are_skipped() {
        let frame = "\n--- File: notes.md ---\nfile body\n--- End file ---";
        let content = json!([{ "Text": frame }, { "Text": "hello" }]);
        assert_eq!(extract_full_text(&content), "hello");
    }
}

#[cfg(test)]
mod can_edit_tests {
    use super::*;
    use serde_json::json;

    fn entry(from: Option<&str>, seq: Option<i64>) -> HistoryEntry {
        HistoryEntry {
            integration_ids: Vec::new(),
            origin: None,
            msg_type: None,
            message_id: None,
            role: "user".to_string(),
            content: json!("hi"),
            created_at: 1.0,
            seq,
            from: from.map(String::from),
        }
    }

    fn user_msg(from: Option<&str>, seq: Option<i64>, is_me: bool) -> DisplayItem {
        DisplayItem::UserMsg {
            entry: entry(from, seq),
            sender_name: "n".to_string(),
            sender_color: "#fff".to_string(),
            is_me,
        }
    }

    // Only verified own rows with a seq anchor unlock the destructive edit —
    // never the assume-self bootstrap fallback, other users, or seq-less rows.
    #[test]
    fn edit_requires_verified_self_and_seq() {
        let me = Some("u1");
        assert!(bubble_can_edit(
            &user_msg(Some("user:u1:Ada"), Some(3), true),
            me
        ));
        assert!(!bubble_can_edit(&user_msg(None, Some(3), true), me));
        assert!(!bubble_can_edit(
            &user_msg(Some("user:u1:Ada"), Some(3), true),
            None
        ));
        assert!(!bubble_can_edit(
            &user_msg(Some("user:u2:Bob"), Some(3), true),
            me
        ));
        assert!(!bubble_can_edit(
            &user_msg(Some("user:u1:Ada"), Some(3), false),
            me
        ));
        assert!(!bubble_can_edit(
            &user_msg(Some("user:u1:Ada"), None, true),
            me
        ));
        assert!(!bubble_can_edit(
            &DisplayItem::AssistantMsg(entry(None, Some(3))),
            me
        ));
    }

    #[test]
    fn fork_cut_is_before_user_after_agent() {
        assert_eq!(fork_up_to_seq(5, true), 4);
        assert_eq!(fork_up_to_seq(5, false), 5);
        assert!(bubble_is_user(&user_msg(None, Some(1), true)));
        assert!(!bubble_is_user(&DisplayItem::AssistantMsg(entry(
            None,
            Some(1)
        ))));
    }
}
