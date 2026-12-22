use std::cell::RefCell;
use std::rc::Rc;

use dioxus::prelude::*;

use crate::components::agent_panel::{effective_panel_width, viewport_height, viewport_width};
use crate::components::canvas::camera_centered_on;
use crate::components::shell::corner_brackets;
use crate::helpers::camera_anim::animate_camera_to;
use crate::helpers::format::{relative_time, truncate_text};
use crate::models::{
    AgentPanelWidth, CameraState, FileRef, FilesState, GraphState, NodePositions, UiState,
};
use crate::net::api::BASE_URL;
use saturn_app_client::dom::{add_listener, by_id, on_next_frame, set_popover, Listener};

const PANEL_ID: &str = "files-panel";

/// Global Files panel: all `[File: ...]` markers seen across agent history,
/// with download + jump-to-message.
#[component]
pub fn FilesPanel() -> Element {
    let mut ui = use_context::<Signal<UiState>>();
    let files_state = use_context::<Signal<FilesState>>();

    // Hiding only an open popover avoids the SVG canvas-click dismiss race.
    use_effect(move || {
        let open = ui.read().files_panel_open;
        set_popover(PANEL_ID, open);
    });

    // Mirror browser-driven dismiss (light-dismiss/Esc) back into the Signal.
    let listener = use_hook(|| Rc::new(RefCell::new(None::<Listener>)));
    use_hook(move || {
        on_next_frame(move || {
            let Some(elem) = by_id(PANEL_ID) else {
                return;
            };
            let handle = add_listener(&elem.into(), "toggle", move |evt| {
                let new_state = js_sys::Reflect::get(&evt, &"newState".into())
                    .ok()
                    .and_then(|v| v.as_string())
                    .unwrap_or_default();
                if new_state == "closed" && ui.peek().files_panel_open {
                    ui.write().files_panel_open = false;
                }
            });
            *listener.borrow_mut() = Some(handle);
        });
    });

    // Newest first.
    let mut files: Vec<FileRef> = files_state.read().files.clone();
    files.sort_by(|a, b| {
        b.created_at
            .partial_cmp(&a.created_at)
            .unwrap_or(std::cmp::Ordering::Equal)
    });

    rsx! {
        div {
            id: PANEL_ID,
            popover: "auto",
            // No `flex` here: it would beat UA `[popover]{display:none}`.
            class: "fixed top-14 right-4 shadow-2xl m-0 overflow-hidden",
            // `bottom/left:auto` clears the popover UA `inset:0`.
            style: "width: 400px; max-width: calc(100vw - 2rem); max-height: calc(100vh - 6rem); z-index: 50; bottom: auto; left: auto; background-color: rgba(20,26,36,0.85); backdrop-filter: blur(8px); border: 1px solid rgba(212,168,87,0.55); border-radius: 2px;",

            {corner_brackets()}

            div {
                class: "flex flex-col h-full max-h-[inherit]",

                div {
                    class: "flex items-center justify-between px-3 py-2 border-b border-gray-700/50",
                    div {
                        class: "flex items-center gap-2",
                        span { class: "w-1.5 h-1.5 bg-gold", style: "border-radius: 1px;" }
                        span {
                            class: "font-mono text-[10px] text-mute font-bold",
                            style: "letter-spacing: 0.22em;",
                            "FILES"
                        }
                    }
                    span {
                        class: "font-mono text-[10px] text-cream",
                        style: "letter-spacing: 0.08em;",
                        "{files.len()} TOTAL"
                    }
                }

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
}

#[component]
fn FileRow(file: FileRef) -> Element {
    let mut ui = use_context::<Signal<UiState>>();
    let cam = use_context::<Signal<CameraState>>();
    let graph = use_context::<Signal<GraphState>>();
    let positions = use_context::<Signal<NodePositions>>();
    let panel_width = use_context::<Signal<AgentPanelWidth>>();

    let url = format!("{}/files/{}", BASE_URL, file.filename);
    let is_image = file.mime_type.starts_with("image/");
    let ext = file
        .filename
        .rsplit_once('.')
        .map(|(_, e)| e.to_uppercase())
        .unwrap_or_default();
    let display_name = truncate_text(&file.filename, 36).to_string();
    let time_str = relative_time(file.created_at);

    let agent_title = graph
        .read()
        .nodes
        .get(&file.agent_id)
        .map(|n| n.title.clone())
        .unwrap_or_else(|| truncate_text(&file.agent_id, 12).to_string());

    let jump_agent_id = file.agent_id.clone();
    let jump_created_at = file.created_at;
    let on_jump = move |_| {
        let Some(node) = positions.read().xy(&jump_agent_id) else {
            return;
        };
        let vw = viewport_width();
        // Center in the strip the opening drawer leaves uncovered.
        let panel_w = effective_panel_width(panel_width.read().0, vw);
        let target = {
            let mut ui_w = ui.write();
            let zoom = cam.peek().camera.zoom.max(1.0);
            let target = camera_centered_on((vw - panel_w, viewport_height()), node, zoom);
            // The scroll-to-message effect needs tab="chat".
            ui_w.agent_panel_open = true;
            ui_w.selected_node = Some(jump_agent_id.clone());
            ui_w.card_mut(&jump_agent_id).tab = Some("chat".to_string());
            ui_w.scroll_target = Some((jump_agent_id.clone(), jump_created_at));
            ui_w.files_panel_open = false;
            target
        };
        animate_camera_to(cam, target, 250.0);
    };

    rsx! {
        div {
            class: "flex items-start gap-2 p-2 bg-gray-800/40 border border-gray-700/40 rounded hover:bg-gray-800/70 transition-colors",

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
                        class: "text-[10px] px-2 py-0.5 rounded text-cream transition-colors",
                        style: "background-color: rgba(212,168,87,0.12); border: 1px solid rgba(212,168,87,0.4);",
                        onclick: on_jump,
                        "Jump to message"
                    }
                }
            }
        }
    }
}
