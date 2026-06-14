use dioxus::prelude::*;

use super::bubbles::{AgentMessageChip, ChatBubbleAssistant, ChatBubbleHuman, SystemDivider};
use super::tool::{ToolUseBatchRow, ToolUseGroupRow, ToolUseRow};
use crate::components::card::history::items::DisplayItem;

/// Per-item row component for the history for-loop. Exists so the `for` loop
/// in `HistoryView` can use the canonical direct-child pattern (without a
/// wrapping block around `rsx!`), which is required for Dioxus 0.7 to extract
/// the per-iteration `key` correctly. Block-wrapped for-loop bodies silently
/// fall back to position-based diffing, which combined with conditional DOM
/// insertion triggers `HierarchyRequestError` crashes.
#[component]
pub(in crate::components::card::history) fn HistoryItemRow(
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
