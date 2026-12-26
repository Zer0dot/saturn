use dioxus::prelude::*;

use super::text::{render_content, render_text_with_files};
use super::tool::toggle_unless_selecting;
use crate::components::card::history::items::{extract_full_text, extract_reasoning};
use crate::helpers::format::{relative_time, truncate_text, untagged};
use crate::models::HistoryEntry;

/// Chat bubble chrome: `mine` right-aligns it in the self-sent tone; `accent`
/// is an inline style, `dim` fades it.
#[component]
pub(in crate::components::card::history) fn BubbleShell(
    mine: bool,
    #[props(default)] accent: Option<String>,
    #[props(default)] dim: bool,
    children: Element,
) -> Element {
    let (justify, rounded, bg) = if mine {
        (
            "flex justify-end",
            "rounded-tr-sm",
            "bg-blue-900/40 border border-blue-800/50",
        )
    } else {
        (
            "flex justify-start",
            "rounded-tl-sm",
            "bg-gray-800/50 border border-gray-700/50",
        )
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
            BubbleShell { mine: false,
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
                        {render_text_with_files(&text, None)}
                    }
                }
            }
            // Matches the finalized row's action-row height so the swap doesn't shift.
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

    let (border_side, time_align) = if is_me {
        ("border-right", "text-right")
    } else {
        ("border-left", "text-left")
    };
    rsx! {
        BubbleShell {
            mine: is_me,
            accent: format!("{border_side}: 3px solid {sender_color};"),
            div {
                class: "text-[10px] font-medium mb-0.5",
                style: "color: {sender_color};",
                "{sender_name}"
            }
            div {
                class: "text-gray-200 break-words",
                {render_content(&entry.content, entry.seq)}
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
        BubbleShell { mine: false,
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
                {render_content(&entry.content, entry.seq)}
            }
            div {
                class: "mt-1",
                span { class: "text-gray-500 text-[10px]", "{time_str}" }
            }
        }
    }
}

const NOTICE_PREVIEW_CHARS: usize = 240;

/// A runtime notice; click expands one that is longer than its preview.
#[component]
pub(in crate::components::card::history) fn SystemDivider(
    entry: HistoryEntry,
    expanded: bool,
    on_toggle: EventHandler<()>,
) -> Element {
    let full = extract_full_text(&entry.content);
    let full = untagged(&full);
    let preview = truncate_text(full, NOTICE_PREVIEW_CHARS);
    let long = preview != full;
    let body = if expanded { full } else { &preview };
    let shape = match (long, expanded) {
        (false, _) => "rounded-full",
        (true, false) => "rounded-full cursor-pointer",
        (true, true) => "rounded-lg cursor-pointer whitespace-pre-wrap",
    };
    rsx! {
        div {
            class: "flex justify-center my-1",
            div {
                class: "px-3 py-1.5 bg-gray-800/40 border border-gray-700/40 max-w-[90%] {shape}",
                onclick: move |_| {
                    if long {
                        toggle_unless_selecting(on_toggle);
                    }
                },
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
/// matching the sent-comm rows; click expands the body.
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
                onclick: move |_| toggle_unless_selecting(on_toggle),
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
                        {render_content(&entry.content, entry.seq)}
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

    #[component]
    fn Notice(text: String, expanded: bool) -> Element {
        let entry = serde_json::json!({
            "role": "System", "from": "system", "seq": 1, "created_at": 1.0,
            "content": [{ "Text": text }],
        });
        rsx! {
            SystemDivider {
                entry: serde_json::from_value::<HistoryEntry>(entry).unwrap(),
                expanded,
                on_toggle: |_| {},
            }
        }
    }

    #[test]
    fn a_notice_loses_its_tag_and_expands_to_its_end() {
        let tail = "x".repeat(300) + " THE END";
        for tag in ["", "[runtime] ", "[SYSTEM NOTICE] "] {
            let html = |body: &str, expanded| {
                let text = format!("{tag}{body}");
                let mut dom = VirtualDom::new_with_props(Notice, NoticeProps { text, expanded });
                dom.rebuild_in_place();
                dioxus_ssr::render(&dom)
            };
            let short = html("You were renamed.", false);
            assert!(short.contains(">You were renamed.<"), "{short}");
            assert!(!short.contains("cursor-pointer"), "{short}");
            let cut = html(&tail, false);
            assert!(!cut.contains("THE END"), "{cut}");
            assert!(cut.contains("cursor-pointer"), "{cut}");
            let whole = html(&tail, true);
            assert!(whole.contains(&tail), "{whole}");
        }
    }
}
