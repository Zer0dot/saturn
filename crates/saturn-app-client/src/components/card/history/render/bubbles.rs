use dioxus::prelude::*;

use super::text::{extract_text_preview, render_content, render_text_with_files};
use super::tool::click_during_text_selection;
use crate::components::card::history::items::extract_reasoning;
use crate::helpers::format::relative_time;
use crate::models::HistoryEntry;

#[derive(Clone, Copy, PartialEq)]
pub(in crate::components::card::history) enum BubbleAlign {
    Start,
    End,
}

#[derive(Clone, Copy, PartialEq)]
pub(in crate::components::card::history) enum BubbleTone {
    Mine,
    Other,
}

/// Aligned chat bubble chrome; `accent` is an inline style, `dim` fades it.
#[component]
pub(in crate::components::card::history) fn BubbleShell(
    align: BubbleAlign,
    tone: BubbleTone,
    #[props(default)] accent: Option<String>,
    #[props(default)] dim: bool,
    children: Element,
) -> Element {
    let justify = match align {
        BubbleAlign::Start => "flex justify-start",
        BubbleAlign::End => "flex justify-end",
    };
    let (rounded, bg) = match tone {
        BubbleTone::Mine => ("rounded-tr-sm", "bg-blue-900/40 border border-blue-800/50"),
        BubbleTone::Other => ("rounded-tl-sm", "bg-gray-800/50 border border-gray-700/50"),
    };
    let dim = if dim { " opacity-60" } else { "" };
    rsx! {
        div {
            class: "{justify}",
            div {
                class: "max-w-[85%] px-3 py-2 rounded-2xl {rounded} {bg} text-xs{dim}",
                style: accent,
                {children}
            }
        }
    }
}

#[component]
fn ThinkingDisclosure(text: String, open: bool) -> Element {
    rsx! {
        details {
            open,
            class: "mb-1.5",
            summary {
                class: "cursor-pointer select-none text-[10px] font-semibold uppercase tracking-wider text-gray-500 hover:text-gray-300",
                "Thinking"
            }
            div {
                class: "mt-1 pl-2 border-l-2 border-gray-700 text-[11px] text-gray-400 whitespace-pre-wrap break-words",
                "{text}"
            }
        }
    }
}

/// Live LLM streaming preview bubble. `reasoning` carries the separate
/// `agent.reasoning_chunk` stream, shown auto-expanded until finalize hands
/// off to `ChatBubbleAssistant`'s collapsed disclosure.
#[component]
pub(in crate::components::card::history) fn StreamingPreview(
    text: String,
    reasoning: Option<String>,
) -> Element {
    let has_text = !text.is_empty();
    let reasoning = reasoning.filter(|r| !r.trim().is_empty());
    rsx! {
        div {
            BubbleShell { align: BubbleAlign::Start, tone: BubbleTone::Other,
                div {
                    class: "flex items-center gap-2 mb-1",
                    span { class: "text-good animate-pulse text-xs", "●" }
                }
                if let Some(r) = reasoning {
                    ThinkingDisclosure { text: r, open: !has_text }
                }
                if has_text {
                    div {
                        class: "text-gray-300 break-words",
                        {render_text_with_files(&text, "Assistant", None)}
                    }
                }
            }
        // Matches the finalized row's reserved action-row height so the
        // streaming→finalized swap doesn't shift the list.
        div { class: "h-4" }
        }
    }
}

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

    let (align, tone, border_side, time_align) = if is_me {
        (
            BubbleAlign::End,
            BubbleTone::Mine,
            "border-right",
            "text-right",
        )
    } else {
        (
            BubbleAlign::Start,
            BubbleTone::Other,
            "border-left",
            "text-left",
        )
    };

    rsx! {
        BubbleShell {
            align,
            tone,
            accent: format!("{border_side}: 3px solid {sender_color};"),
            div {
                class: "text-[10px] font-medium mb-0.5",
                style: "color: {sender_color};",
                "{sender_name}"
            }
            div {
                class: "text-gray-200 break-words",
                {render_content(&entry.content, "User", entry.seq)}
            }
            div {
                class: "{time_align} mt-1",
                span { class: "text-gray-500 text-[10px]", "{time_str}" }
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
        BubbleShell { align: BubbleAlign::Start, tone: BubbleTone::Other,
            if !agent_title.is_empty() {
                div {
                    class: "text-[10px] font-semibold text-sky mb-0.5",
                    "{agent_title}"
                }
            }
            if let Some(reasoning) = extract_reasoning(&entry.content) {
                ThinkingDisclosure { text: reasoning, open: false }
            }
            div {
                class: "text-gray-300 break-words",
                {render_content(&entry.content, "Assistant", entry.seq)}
            }
            div {
                class: "mt-1",
                span { class: "text-gray-500 text-[10px]", "{time_str}" }
            }
        }
    }
}

#[component]
pub(in crate::components::card::history) fn SystemDivider(entry: HistoryEntry) -> Element {
    // Strip "[SYSTEM NOTICE]" — already labeled visually as system.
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

/// Agent-to-agent incoming line ("Received a message from X…"), chat voice
/// matching the sent-comm rows; click expands the body. Conditional
/// rendering is safe — expand is a discrete click, not a re-render cascade.
#[component]
pub(in crate::components::card::history) fn AgentMessageChip(
    entry: HistoryEntry,
    agent_name: String,
    expanded: bool,
    tick: u64,
    on_toggle: EventHandler<()>,
) -> Element {
    let _ = tick; // prop change forces re-render so relative_time recomputes
    let time_str = relative_time(entry.created_at);
    rsx! {
        div {
            class: "flex justify-start",
            div {
                class: "max-w-[90%] px-1.5 py-1 rounded text-[12px] cursor-pointer hover:bg-white/5 transition-colors",
                onclick: move |_| {
                    if click_during_text_selection() { return; }
                    on_toggle.call(());
                },
                div {
                    class: "flex items-center gap-2",
                    span {
                        class: "inline-block w-1.5 h-1.5 bg-mute flex-shrink-0",
                        style: "border-radius: 50%;",
                    }
                    span { class: "text-gray-300", "Received a message from {agent_name}\u{2026}" }
                    span { class: "text-gray-600 text-[10px] ml-auto flex-shrink-0", "{time_str}" }
                }
                if expanded {
                    div {
                        class: "mt-1 border-t border-gray-700/40 pt-2 text-gray-300 text-xs break-words",
                        {render_content(&entry.content, "User", entry.seq)}
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Pins the reserved h-4 spacer: finalized assistant rows carry an action
    // row of that height, so without it the streaming→finalized swap shifts.
    #[test]
    fn streaming_preview_reserves_action_row_height() {
        let mut dom = VirtualDom::new_with_props(
            StreamingPreview,
            StreamingPreviewProps {
                text: "hi".to_string(),
                reasoning: None,
            },
        );
        dom.rebuild_in_place();
        let html = dioxus_ssr::render(&dom);
        assert!(html.contains("class=\"h-4\""), "{html}");
    }
}
