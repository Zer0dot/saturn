use std::cell::RefCell;
use std::rc::Rc;

use dioxus::prelude::*;
use wasm_bindgen::closure::Closure;
use wasm_bindgen::JsCast;

use crate::helpers::camera_anim::animate_camera_to;
use crate::helpers::dom::{add_listener, ListenerHandle};
use crate::helpers::format::{relative_time, truncate_text};
use crate::models::{
    AgentPanelWidth, Camera, FileRef, FilesState, GraphState, NodePositions, UiState,
};
use crate::net::api::BASE_URL;

const PANEL_ID: &str = "files-panel";

/// Global Files panel. Aggregates all `[File: ...]` markers observed in agent
/// history across all agents and renders them with download + jump-to-message.
///
/// Uses the native HTML Popover API (`popover="auto"`) for outside-click +
/// Esc dismissal. Toolbar button toggles via `ui.files_panel_open`; we
/// drive the popover imperatively via `showPopover/hidePopover` and sync the
/// browser-driven close back to the Signal via the `toggle` event.
#[component]
pub fn FilesPanel() -> Element {
    let mut ui = use_context::<Signal<UiState>>();
    let files_state = use_context::<Signal<FilesState>>();

    // Imperative show/hide sync. The toolbar button mutates the Signal —
    // unlike the questions panel, we can't use a popovertarget shortcut
    // because the panel mounts/unmounts conditionally (no stable id at
    // toolbar-render time). Same hide-only-when-Signal-says-closed
    // discipline avoids the canvas-click race that bit questions_panel.
    use_effect(move || {
        let open = ui.read().files_panel_open;
        let Some(doc) = web_sys::window().and_then(|w| w.document()) else {
            return;
        };
        let Some(elem) = doc.get_element_by_id(PANEL_ID) else {
            return;
        };
        let Ok(html) = elem.clone().dyn_into::<web_sys::HtmlElement>() else {
            return;
        };
        let popover_open = elem.matches(":popover-open").unwrap_or(false);
        let fn_name = if open && !popover_open {
            "showPopover"
        } else if !open && popover_open {
            "hidePopover"
        } else {
            return;
        };
        let _ = js_sys::Reflect::get(&html, &fn_name.into())
            .and_then(|f| f.dyn_into::<js_sys::Function>())
            .and_then(|f| f.call0(&html));
    });

    // Mirror browser-driven dismiss (light-dismiss / Esc) back into the
    // Signal so the toolbar button stays in sync.
    let listeners: Rc<RefCell<Vec<ListenerHandle>>> =
        use_hook(|| Rc::new(RefCell::new(Vec::new())));
    let listeners_for_drop = listeners.clone();
    use_hook(move || {
        let Some(window) = web_sys::window() else {
            return;
        };
        let listeners_clone = listeners.clone();
        let cb = Closure::wrap(Box::new(move || {
            let Some(doc) = web_sys::window().and_then(|w| w.document()) else {
                return;
            };
            let Some(elem) = doc.get_element_by_id(PANEL_ID) else {
                return;
            };
            let target: web_sys::EventTarget = elem.into();
            let handle = add_listener(&target, "toggle", move |evt| {
                let new_state = js_sys::Reflect::get(&evt, &"newState".into())
                    .ok()
                    .and_then(|v| v.as_string())
                    .unwrap_or_default();
                if new_state == "closed" {
                    let mut u = ui.write();
                    if u.files_panel_open {
                        u.files_panel_open = false;
                    }
                }
            });
            listeners_clone.borrow_mut().push(handle);
        }) as Box<dyn FnMut()>);
        let _ = window.request_animation_frame(cb.as_ref().unchecked_ref());
        cb.forget();
    });
    use_drop(move || {
        listeners_for_drop.borrow_mut().clear();
    });

    // Clone to avoid holding the guard across the rsx! block
    let mut files: Vec<FileRef> = files_state.read().files.clone();
    // Newest first
    files.sort_by(|a, b| {
        b.created_at
            .partial_cmp(&a.created_at)
            .unwrap_or(std::cmp::Ordering::Equal)
    });

    rsx! {
        div {
            id: PANEL_ID,
            popover: "auto",
            // **No `flex` on the popover root.** Tailwind's `flex` class
            // would override the UA stylesheet's `[popover] { display: none }`
            // default (same specificity, later wins), making the popover
            // permanently visible regardless of show/hidePopover calls.
            // Flex layout lives on the inner wrapper below.
            class: "fixed top-14 right-4 shadow-2xl m-0 overflow-hidden",
            // Saturn glass + hot-gold border + brackets. `bottom/left`
            // cleared — popover UA stylesheet's `inset: 0` pins the box
            // top-left otherwise. `overflow-hidden` on the root suppresses
            // unwanted scrollbars; the inner body has its own overflow-y-auto.
            style: "width: 400px; max-width: calc(100vw - 2rem); max-height: calc(100vh - 6rem); z-index: 50; bottom: auto; left: auto; background-color: rgba(20,26,36,0.85); backdrop-filter: blur(8px); border: 1px solid rgba(212,168,87,0.55); border-radius: 2px;",

            // Corner brackets — gold L-shapes anchoring the active panel.
            span { class: "brk tl" }
            span { class: "brk tr" }
            span { class: "brk bl" }
            span { class: "brk br" }

            div {
                class: "flex flex-col h-full max-h-[inherit]",

                // Header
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
}

#[component]
fn FileRow(file: FileRef) -> Element {
    let mut ui = use_context::<Signal<UiState>>();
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

    // Resolve agent title for display
    let agent_title = graph
        .read()
        .nodes
        .get(&file.agent_id)
        .map(|n| n.title.clone())
        .unwrap_or_else(|| truncate_text(&file.agent_id, 12).to_string());

    let jump_agent_id = file.agent_id.clone();
    let jump_created_at = file.created_at;
    let on_jump = move |_| {
        let Some((nx, ny)) = positions.read().xy(&jump_agent_id) else {
            return;
        };
        let vw = web_sys::window()
            .and_then(|w| w.inner_width().ok())
            .and_then(|v| v.as_f64())
            .unwrap_or(1200.0);
        let vh = web_sys::window()
            .and_then(|w| w.inner_height().ok())
            .and_then(|v| v.as_f64())
            .unwrap_or(700.0);
        // Center on the *visible* canvas area after the right panel opens —
        // otherwise the node lands behind the panel. Same vw/3 default the
        // drawer falls back to before any resize.
        let panel_w = panel_width.read().0.unwrap_or(vw / 3.0);
        let target = {
            let mut ui_w = ui.write();
            // Don't zoom out further than the current view.
            let zoom = ui_w.camera.zoom.max(1.0);
            let target = Camera {
                x: (vw - panel_w) / 2.0 - nx * zoom,
                y: vh / 2.0 - ny * zoom,
                zoom,
            };
            // Open (slide in) the panel and select the agent so the jumped-to
            // chat is visible; the scroll-target effect in history.rs then runs
            // in the mounted AgentPanel. Tab slug must be "chat".
            ui_w.agent_panel_open = true;
            ui_w.selected_node = Some(jump_agent_id.clone());
            ui_w.card_mut(&jump_agent_id).tab = Some("chat".to_string());
            ui_w.scroll_target = Some((jump_agent_id.clone(), jump_created_at));
            ui_w.files_panel_open = false;
            target
        };
        // Guard dropped above so the helper can take its own write guard.
        animate_camera_to(ui, target, 250.0);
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
                    // Download is the passive secondary action — sky/neutral
                    // wash. Jump-to-message is the active navigation —
                    // explicit Saturn gold so the two adjacent chips read as
                    // distinct affordances (Phase 8 purple→sky remap had
                    // collapsed them onto the same blue chip).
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
