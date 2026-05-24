pub mod http_form;
pub mod mcp_form;
pub mod row_menu;
pub mod schedule_form;
pub mod watcher_form;

use dioxus::prelude::*;

use crate::components::shell::ModalBackdrop;

// Shared shell for read-only integration detail modals (schedule, MCP).
#[component]
pub fn DetailModal(
    title: String,
    badge_text: String,
    badge_class: String,
    header_truncate: bool,
    on_close: EventHandler<()>,
    on_remove: EventHandler<()>,
    children: Element,
) -> Element {
    let header_row_class = if header_truncate {
        "flex items-center gap-2 min-w-0"
    } else {
        "flex items-center gap-2"
    };
    let badge_full_class = if header_truncate {
        format!("shrink-0 px-1.5 py-0.5 rounded text-[10px] uppercase {badge_class}")
    } else {
        format!("px-1.5 py-0.5 rounded text-[10px] uppercase {badge_class}")
    };
    let title_class = if header_truncate {
        "text-sm font-medium text-gray-100 truncate"
    } else {
        "text-sm font-medium text-gray-100"
    };
    let close_class = if header_truncate {
        "shrink-0 text-gray-500 hover:text-gray-300 text-lg leading-none ml-2"
    } else {
        "text-gray-500 hover:text-gray-300 text-lg leading-none"
    };

    rsx! {
        ModalBackdrop {
            on_close: move |_| on_close.call(()),
            backdrop_class: None,
            div {
                class: "relative shadow-2xl w-[480px] max-h-[80vh] overflow-y-auto",
                style: "background-color: rgba(20,26,36,0.85); backdrop-filter: blur(8px); border: 1px solid rgba(212,168,87,0.55); border-radius: 2px;",
                onclick: move |evt| evt.stop_propagation(),
                span { class: "brk tl" }
                span { class: "brk tr" }
                span { class: "brk bl" }
                span { class: "brk br" }

                div {
                    class: "flex items-center justify-between px-4 py-3 border-b border-gray-800",
                    div {
                        class: "{header_row_class}",
                        span {
                            class: "{badge_full_class}",
                            "{badge_text}"
                        }
                        div { class: "{title_class}", "{title}" }
                    }
                    button {
                        class: "{close_class}",
                        onclick: move |_| on_close.call(()),
                        "\u{00D7}"
                    }
                }

                {children}

                div {
                    class: "flex items-center justify-end gap-2 px-4 py-3 border-t border-gray-800",
                    button {
                        class: "text-[11px] px-3 py-1 text-gray-400 hover:text-gray-200",
                        onclick: move |_| on_close.call(()),
                        "Close"
                    }
                    button {
                        class: "text-[11px] px-3 py-1 bg-red-600 hover:bg-red-500 text-white rounded",
                        onclick: move |_| on_remove.call(()),
                        "Remove"
                    }
                }
            }
        }
    }
}

#[component]
pub fn DetailField(label: String, children: Element) -> Element {
    rsx! {
        div {
            div {
                class: "text-[10px] uppercase tracking-wider text-gray-500 font-semibold mb-0.5",
                "{label}"
            }
            {children}
        }
    }
}
