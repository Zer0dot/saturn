use dioxus::prelude::*;
use serde_json::Value;

use super::text::{extract_tool_result_text, render_tool_call_args, tool_result_error};
use crate::components::card::history::items::{DisplayItem, ToolBatchItem};
use crate::helpers::format::truncate_text;

/// Tool call + response row: collapsed preview, expanded args and result.
/// `compact` is the tighter child row under `ToolUseBatchRow`.
///
/// GOTCHA: keep `if expanded` conditional rendering — toggling display:none
/// on stashed Elements breaks Dioxus 0.7 diffing (data vanishes on expand).
#[component]
pub(in crate::components::card::history) fn ToolUseRow(
    tool_name: String,
    comm_label: Option<String>,
    call_content: Option<Value>,
    result_content: Option<Value>,
    expanded: bool,
    on_toggle: EventHandler<()>,
    #[props(default)] compact: bool,
) -> Element {
    let is_comm = comm_label.is_some();
    let arrow = if expanded { "\u{25BC}" } else { "\u{25B6}" };
    let preview_limit = if compact { 80 } else { 60 };
    let preview = preview_for(is_comm, result_content.as_ref(), preview_limit);
    let is_error = preview.as_ref().is_some_and(|(_, e)| *e);
    let result_preview = preview.map(|(text, _)| text);
    // min-w-0: truncate can't ellipsize an unshrinkable flex item.
    let preview_class = if is_error {
        "text-red-400/90 truncate min-w-0"
    } else {
        "text-gray-500 truncate min-w-0"
    };
    let header_gap = if compact { "gap-1.5" } else { "gap-2" };
    let name_class = if compact {
        "font-mono text-blue-300/90"
    } else {
        "font-mono text-blue-300"
    };
    let details_class = if compact {
        "mt-1 ml-3 text-gray-400 text-[10px]"
    } else if is_comm {
        "mt-1 border-t border-gray-700/40 pt-2 text-gray-400 text-xs"
    } else {
        "mt-2 border-t border-blue-700/30 pt-2 text-gray-400"
    };
    let args_wrapper_class = if compact { "mb-1" } else { "mb-2" };
    // Comm expanded zones stay chat-voiced — no blue tool chrome on labels.
    let result_label_class = match (is_comm, compact) {
        (true, _) => "text-gray-500 font-mono text-[9px]",
        (false, true) => "text-blue-300/70 font-mono text-[9px]",
        (false, false) => "text-blue-300/70 font-mono text-[10px]",
    };
    let result_pre_class = if compact {
        "mt-0.5 whitespace-pre-wrap break-words max-h-32 overflow-y-auto text-gray-400"
    } else {
        "mt-1 whitespace-pre-wrap break-words max-h-48 overflow-y-auto text-gray-400"
    };

    // Comm copy is prose, not a tool identifier — chat voice, no mono. The
    // standalone (non-compact) comm row also drops the arrow: it reads as a
    // chat line, with hover highlight as the expand affordance.
    let comm_class = if compact {
        "text-blue-300/90"
    } else {
        "text-gray-300"
    };
    let body = rsx! {
        div {
            class: "flex items-center {header_gap}",
            if compact || !is_comm {
                span { class: "text-blue-300/70", "{arrow}" }
            } else {
                // Bullet marks comm narration apart from plain chat bubbles.
                span {
                    class: "inline-block w-1.5 h-1.5 bg-mute flex-shrink-0",
                    style: "border-radius: 50%;",
                }
            }
            if let Some(ref label) = comm_label {
                span { class: comm_class, "{label}" }
            } else {
                span { class: name_class, "{tool_name}" }
            }
            if let Some(ref preview) = result_preview {
                if !expanded {
                    span { class: preview_class, "{preview}" }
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
                class: "text-[11px] text-blue-300/70 cursor-pointer hover:bg-blue-900/40 rounded px-1 py-0.5 transition-colors",
                onclick: move |_| toggle_unless_selecting(on_toggle),
                {body}
            }
        }
    } else {
        // Comm rows are chat narration: no card outline, no tool chip.
        let wrapper_class = if is_comm {
            "max-w-[90%] px-1.5 py-1 rounded text-[12px] cursor-pointer hover:bg-white/5 transition-colors"
        } else {
            "max-w-[90%] px-3 py-1.5 rounded-lg bg-blue-900/30 border border-blue-700/30 text-xs text-blue-300/70 cursor-pointer hover:bg-blue-900/50 transition-colors"
        };
        rsx! {
            div {
                class: "flex justify-start",
                div {
                    class: wrapper_class,
                    onclick: move |_| toggle_unless_selecting(on_toggle),
                    {body}
                }
            }
        }
    }
}

/// N≥2 same-named tool calls, collapsed to a `▶ Bash ×5 calls` header.
/// Two-level toggle (header = list, child rows = per-call detail); both
/// states live in `HistoryView`'s shared `expanded_set`.
#[component]
pub(in crate::components::card::history) fn ToolUseBatchRow(
    tool_name: String,
    batch_label: Option<String>,
    items: Vec<ToolBatchItem>,
    batch_expanded: bool,
    child_expanded: Vec<String>,
    on_toggle_self: EventHandler<()>,
    on_toggle_child: EventHandler<String>,
) -> Element {
    let count = items.len();
    // Comm headers claim success ("Sent N agents a message") — surface
    // failures on the collapsed row or the claim is a lie.
    let failed = items
        .iter()
        .filter(|i| {
            i.result_entry
                .as_ref()
                .is_some_and(|e| tool_result_error(&e.content).is_some())
        })
        .count();
    let arrow = if batch_expanded {
        "\u{25BC}"
    } else {
        "\u{25B6}"
    };
    // Comm batches read as chat narration, not tool chrome: no rail, no
    // arrow, no tool chip — the rail returns around the expanded detail.
    let is_comm = batch_label.is_some();
    let outer_class = if is_comm {
        "flex flex-col gap-0.5 my-1"
    } else {
        "flex flex-col gap-0.5 border-l-2 border-blue-700/40 pl-2 my-1"
    };
    let header_class = if is_comm {
        "self-start max-w-[90%] text-[12px] text-gray-300 flex items-center gap-2 cursor-pointer hover:bg-white/5 rounded px-1.5 py-1 transition-colors"
    } else {
        "text-[11px] text-blue-300 font-semibold flex items-center gap-1.5 cursor-pointer hover:bg-blue-900/40 rounded px-1 py-0.5 transition-colors"
    };
    rsx! {
        div {
            class: outer_class,
            div {
                class: header_class,
                onclick: move |_| toggle_unless_selecting(on_toggle_self),
                if let Some(ref label) = batch_label {
                    span {
                        class: "inline-block w-1.5 h-1.5 bg-mute flex-shrink-0",
                        style: "border-radius: 50%;",
                    }
                    span { "{label}" }
                    if failed > 0 {
                        span { class: "text-red-400/90 text-[10px] uppercase tracking-wider", "{failed} failed" }
                    }
                } else {
                    span { class: "text-blue-300/70", "{arrow}" }
                    span { class: "font-mono", "{tool_name}" }
                    span { class: "text-blue-300/90 text-[10px] uppercase tracking-wider", "\u{00d7}{count} calls" }
                }
            }
            if batch_expanded {
                div {
                    class: if is_comm { "flex flex-col gap-0.5 border-l-2 border-blue-700/40 pl-2 ml-2" } else { "flex flex-col gap-0.5" },
                    for item in items.iter() {
                        ToolUseRow {
                            key: "{item.key}",
                            compact: true,
                            tool_name: tool_name.clone(),
                            comm_label: item.comm.as_ref().map(|m| m.label.clone()),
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
}

/// Mute `· N tool calls · show` summary collapsing a run of N≥2
/// different-named singleton tool calls. Expanded children are normal
/// `ToolUseRow`s driven by the same shared `child_expanded` set.
#[component]
pub(in crate::components::card::history) fn ToolUseGroupRow(
    items: Vec<DisplayItem>,
    group_expanded: bool,
    child_expanded: Vec<String>,
    on_toggle_self: EventHandler<()>,
    on_toggle_child: EventHandler<String>,
) -> Element {
    let count = items.len();
    rsx! {
        div {
            class: "flex flex-col gap-0.5 my-1",
            div {
                class: "flex items-center gap-2 cursor-pointer text-mute hover:text-cream transition-colors px-1 py-0.5 rounded",
                style: "opacity: 0.6;",
                onclick: move |_| toggle_unless_selecting(on_toggle_self),
                span {
                    class: "inline-block w-1.5 h-1.5 bg-mute",
                    style: "border-radius: 50%;",
                }
                span { class: "font-mono text-[10.5px]", "{count} tool calls" }
                span { class: "ml-auto font-mono text-[10px] text-gold", if group_expanded { "hide" } else { "show" } }
            }
            if group_expanded {
                for child in items.iter() {
                    if let DisplayItem::ToolUse { key, tool_name, comm, call_entry, result_entry } = child {
                        ToolUseRow {
                            key: "{key}",
                            tool_name: tool_name.clone(),
                            comm_label: comm.as_ref().map(|m| m.label.clone()),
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

/// Collapsed-preview decision → (text, is_error). Comm rows suppress success
/// previews but MUST keep errors — the label would otherwise claim success.
fn preview_for(
    is_comm: bool,
    result_content: Option<&Value>,
    limit: usize,
) -> Option<(String, bool)> {
    let rc = result_content?;
    let error = tool_result_error(rc);
    if is_comm && error.is_none() {
        return None;
    }
    let is_error = error.is_some();
    // Errors preview as the message alone, not the JSON wrapper.
    let text = error
        .flatten()
        .unwrap_or_else(|| extract_tool_result_text(rc));
    Some((truncate_text(&text, limit), is_error))
}

/// Toggles unless the user just drag-selected text, so copying an expanded
/// body doesn't also collapse the row.
pub(in crate::components::card::history) fn toggle_unless_selecting(toggle: EventHandler<()>) {
    let selecting = web_sys::window()
        .and_then(|w| w.get_selection().ok().flatten())
        .and_then(|s| s.to_string().as_string())
        .is_some_and(|s| !s.is_empty());
    if !selecting {
        toggle.call(());
    }
}

#[cfg(test)]
mod preview_tests {
    use super::preview_for;
    use serde_json::{json, Value};

    fn resp(content: &str) -> Value {
        json!([{"ToolResponse": {"call_id": "toolu_1", "content": content}}])
    }

    /// Pins the failure-visibility invariant: comm rows suppress success
    /// previews but never error ones.
    #[test]
    fn comm_rows_keep_error_previews_only() {
        let err = resp(r#"{"error":"Agent 'X' is terminated"}"#);
        let ok = resp(r#"{"status":"sent"}"#);
        assert_eq!(
            preview_for(true, Some(&err), 60),
            Some(("Agent 'X' is terminated".to_string(), true))
        );
        assert_eq!(preview_for(true, Some(&ok), 60), None);
        assert!(matches!(
            preview_for(false, Some(&ok), 60),
            Some((_, false))
        ));
        assert_eq!(preview_for(true, None, 60), None);
    }
}

#[cfg(test)]
mod render_tests {
    use super::*;

    fn render(app: fn() -> Element) -> String {
        let mut dom = VirtualDom::new(app);
        dom.rebuild_in_place();
        dioxus_ssr::render(&dom)
    }

    const COMPACT: &str =
        "text-[11px] text-blue-300/70 cursor-pointer hover:bg-blue-900/40 rounded px-1 py-0.5";

    #[test]
    fn batch_children_render_compact_and_standalone_rows_do_not() {
        let batch = render(|| {
            rsx! {
                ToolUseBatchRow {
                    tool_name: "Bash".to_string(),
                    batch_label: None,
                    items: vec![ToolBatchItem {
                        key: "c1".into(),
                        comm: None,
                        call_entry: None,
                        result_entry: None,
                    }],
                    batch_expanded: true,
                    child_expanded: vec!["c1".to_string()],
                    on_toggle_self: |_| {},
                    on_toggle_child: |_| {},
                }
            }
        });
        assert!(batch.contains(COMPACT), "{batch}");
        assert!(batch.contains("font-mono text-blue-300/90"), "{batch}");
        assert!(
            batch.contains("mt-1 ml-3 text-gray-400 text-[10px]"),
            "{batch}"
        );

        let row = render(|| {
            rsx! {
                ToolUseRow {
                    tool_name: "Bash".to_string(),
                    comm_label: None,
                    call_content: None,
                    result_content: None,
                    expanded: true,
                    on_toggle: |_| {},
                }
            }
        });
        assert!(!row.contains(COMPACT), "{row}");
        assert!(row.contains("rounded-lg bg-blue-900/30"), "{row}");
        assert!(row.contains("class=\"font-mono text-blue-300\""), "{row}");
        assert!(row.contains("mt-2 border-t border-blue-700/30"), "{row}");
        assert!(row.contains("\u{25BC}"), "{row}");
    }
}
