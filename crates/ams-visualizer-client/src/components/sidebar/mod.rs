mod node_item;

use dioxus::prelude::*;

use crate::models::{available_node_types, UiState};
use node_item::SidebarNodeItem;

#[component]
pub fn Sidebar() -> Element {
    let ui = use_context::<Signal<UiState>>();
    let open = ui.read().sidebar_open;

    rsx! {
        div {
            class: "flex-shrink-0 bg-gray-900 border-r border-gray-700 overflow-hidden \
                    transition-all duration-200 ease-in-out",
            style: if open { "width: 14rem;" } else { "width: 0; border-right-width: 0;" },

            // Inner content — fixed width so it doesn't reflow during collapse
            div {
                class: "w-56 h-full flex flex-col",

                // Header
                div {
                    class: "flex items-center justify-between px-4 py-3 border-b border-gray-700",
                    span {
                        class: "text-sm font-semibold text-gray-300 uppercase tracking-wider",
                        "Nodes"
                    }
                }

                // Node type list
                div {
                    class: "flex-1 overflow-y-auto p-3 flex flex-col gap-2",
                    for entry in available_node_types().iter().copied() {
                        SidebarNodeItem { key: "{entry.id}", entry }
                    }
                }
            }
        }
    }
}
