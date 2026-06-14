use dioxus::prelude::*;
use serde_json::Value;

use super::text::{extract_tool_result_text, render_tool_call_args};
use crate::components::card::history::items::{DisplayItem, ToolBatchItem};
use crate::helpers::format::truncate_text;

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
pub(in crate::components::card::history) fn ToolUseRow(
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
pub(in crate::components::card::history) fn ToolUseBatchRow(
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
pub(in crate::components::card::history) fn ToolUseGroupRow(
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
pub(in crate::components::card::history) fn click_during_text_selection() -> bool {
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
