use dioxus::prelude::*;

use crate::models::{NodeTypeEntry, UiState};

#[component]
pub fn SidebarNodeItem(entry: NodeTypeEntry) -> Element {
    let mut ui = use_context::<Signal<UiState>>();

    rsx! {
        div {
            class: "flex items-center gap-3 px-3 py-2.5 rounded-lg border border-gray-700 \
                    bg-gray-800/50 hover:bg-gray-700/50 hover:border-gray-500 \
                    cursor-grab active:cursor-grabbing select-none transition-colors",
            onmousedown: move |evt| {
                evt.stop_propagation();
                ui.write().creating_node = Some(entry.id);
            },
            // Category-colored circle icon
            div {
                class: "w-5 h-5 rounded-full border-2 border-blue-400 bg-blue-400/20 flex-shrink-0",
            }
            div {
                class: "flex flex-col min-w-0",
                span {
                    class: "text-sm font-medium text-gray-200",
                    "{entry.label}"
                }
                span {
                    class: "text-xs text-gray-500 truncate",
                    "{entry.description}"
                }
            }
        }
    }
}
