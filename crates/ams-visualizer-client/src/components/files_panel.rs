use dioxus::prelude::*;

use crate::helpers::format::{relative_time, truncate_text};
use crate::models::{FileRef, FilesState, GraphState, NodePositions, UiState};
use crate::net::api::BASE_URL;

/// Global Files panel. Aggregates all `[File: ...]` markers observed in agent
/// history across all agents and renders them with download + jump-to-message.
/// Toggled from the toolbar via `ui.files_panel_open`.
#[component]
pub fn FilesPanel() -> Element {
    let ui = use_context::<Signal<UiState>>();
    if !ui.read().files_panel_open {
        return rsx! {};
    }

    let files_state = use_context::<Signal<FilesState>>();
    // Clone to avoid holding the guard across the rsx! block
    let mut files: Vec<FileRef> = files_state.read().files.clone();
    // Newest first
    files.sort_by(|a, b| b.created_at.partial_cmp(&a.created_at).unwrap_or(std::cmp::Ordering::Equal));

    rsx! {
        div {
            class: "fixed top-16 right-4 bg-gray-900/95 border border-gray-700 rounded-lg shadow-2xl backdrop-blur-sm flex flex-col",
            style: "width: 400px; max-width: calc(100vw - 2rem); max-height: calc(100vh - 6rem); z-index: 50;",

            // Header
            div {
                class: "flex items-center justify-between px-3 py-2 border-b border-gray-700/50",
                span { class: "text-xs font-medium text-gray-200 uppercase tracking-wider", "Files" }
                span { class: "text-xs text-gray-500", "{files.len()} total" }
            }

            // Body — scrollable list
            div {
                class: "flex-1 min-h-0 overflow-y-auto p-2 flex flex-col gap-2",
                if files.is_empty() {
                    p {
                        class: "text-xs text-gray-500 text-center py-6",
                        "No files received yet"
                    }
                }
                for file in files.iter() {
                    FileRow {
                        key: "{file.agent_id}-{file.created_at as i64}-{file.filename}",
                        file: file.clone(),
                    }
                }
            }
        }
    }
}

#[component]
fn FileRow(file: FileRef) -> Element {
    let mut ui = use_context::<Signal<UiState>>();
    let graph = use_context::<Signal<GraphState>>();
    let positions = use_context::<Signal<NodePositions>>();

    let url = format!("{}/files/{}", BASE_URL, file.filename);
    let is_image = file.mime_type.starts_with("image/");
    let ext = file.filename
        .rsplit_once('.')
        .map(|(_, e)| e.to_uppercase())
        .unwrap_or_default();
    let display_name = truncate_text(&file.filename, 36).to_string();
    let time_str = relative_time(file.created_at);

    // Resolve agent title for display
    let agent_title = graph.read().nodes.get(&file.agent_id)
        .map(|n| n.title.clone())
        .unwrap_or_else(|| truncate_text(&file.agent_id, 12).to_string());

    let jump_agent_id = file.agent_id.clone();
    let jump_created_at = file.created_at;
    let on_jump = move |_| {
        // Focus camera on the agent node (centered at current zoom)
        let node_pos = positions.read().xy(&jump_agent_id);
        if let Some((nx, ny)) = node_pos {
            // Read viewport size from the #canvas element (same as fit_to_viewport)
            let (vw, vh) = web_sys::window()
                .and_then(|w| w.document())
                .and_then(|d| d.get_element_by_id("canvas"))
                .map(|el| {
                    let rect = el.get_bounding_client_rect();
                    (rect.width(), rect.height())
                })
                .unwrap_or((1200.0, 700.0));
            let mut ui_w = ui.write();
            let zoom = ui_w.camera.zoom.max(1.0); // don't zoom out further
            ui_w.camera.zoom = zoom;
            ui_w.camera.x = vw / 2.0 - nx * zoom;
            ui_w.camera.y = vh / 2.0 - ny * zoom;
            // Open the agent's card on the History tab
            ui_w.selected_node = Some(jump_agent_id.clone());
            ui_w.card_tabs.insert(jump_agent_id.clone(), "history".to_string());
            // Request scroll to this specific entry
            ui_w.scroll_target = Some((jump_agent_id.clone(), jump_created_at));
            // Close the panel so the user sees the chat
            ui_w.files_panel_open = false;
        }
    };

    rsx! {
        div {
            class: "flex items-start gap-2 p-2 bg-gray-800/40 border border-gray-700/40 rounded hover:bg-gray-800/70 transition-colors",

            // Thumbnail or extension badge
            if is_image {
                img {
                    src: "{url}",
                    class: "w-12 h-12 rounded object-cover flex-shrink-0 bg-gray-900",
                    alt: "{display_name}",
                }
            } else {
                div {
                    class: "w-12 h-12 rounded bg-gray-700 border border-gray-600 flex items-center justify-center flex-shrink-0",
                    span { class: "text-[10px] text-gray-400 font-mono font-bold", "{ext}" }
                }
            }

            // Metadata + actions
            div {
                class: "flex-1 min-w-0 flex flex-col gap-0.5",
                div {
                    class: "text-xs text-gray-200 truncate",
                    "{display_name}"
                }
                div {
                    class: "text-[10px] text-gray-500",
                    "{agent_title} · {time_str}"
                }
                div {
                    class: "flex items-center gap-2 mt-1",
                    a {
                        href: "{url}",
                        download: "{file.filename}",
                        target: "_blank",
                        class: "text-[10px] px-2 py-0.5 rounded bg-blue-900/40 hover:bg-blue-900/60 border border-blue-800/40 text-blue-200 transition-colors no-underline",
                        "Download"
                    }
                    button {
                        class: "text-[10px] px-2 py-0.5 rounded bg-purple-900/40 hover:bg-purple-900/60 border border-purple-800/40 text-purple-200 transition-colors",
                        onclick: on_jump,
                        "Jump to message"
                    }
                }
            }
        }
    }
}
