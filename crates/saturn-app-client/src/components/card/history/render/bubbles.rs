use dioxus::prelude::*;

use super::text::{extract_text_preview, render_content, render_text_with_files};
use super::tool::click_during_text_selection;
use crate::components::card::history::items::extract_reasoning;
use crate::helpers::format::relative_time;
use crate::models::HistoryEntry;

/// Dedicated component for the live LLM streaming preview bubble. `reasoning`
/// carries the live thinking stream (separate `agent.reasoning_chunk` channel),
/// shown auto-expanded above the answer; on finalize the `ChatBubbleAssistant`
/// collapsed disclosure takes over.
#[component]
pub(in crate::components::card::history) fn StreamingPreview(
    text: String,
    reasoning: Option<String>,
) -> Element {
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

// ── Chat bubble components ──────────────────────────────────────────────

#[component]
pub(in crate::components::card::history) fn ChatBubbleHuman(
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
pub(in crate::components::card::history) fn ChatBubbleAssistant(
    entry: HistoryEntry,
    agent_title: String,
    tick: u64,
) -> Element {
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

#[component]
pub(in crate::components::card::history) fn SystemDivider(entry: HistoryEntry) -> Element {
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
pub(in crate::components::card::history) fn AgentMessageChip(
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
