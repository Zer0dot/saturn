//! Ctrl+E palette: filters agents by name and centers the camera on a pick.

use dioxus::prelude::*;
use wasm_bindgen::JsCast;

use crate::components::canvas::{camera_centered_on, canvas_size};
use crate::components::shell::ModalBackdrop;
use crate::models::{CameraState, GraphState, NodePositions, UiState};

const LAUNCHER_INPUT_ID: &str = "agent-launcher-input";

/// First 8 bytes of an id (ids are ASCII UUIDs).
pub(crate) fn short_id(id: &str) -> &str {
    &id[..8.min(id.len())]
}

/// Mounts `LauncherInner` only while open so its hooks reset on each open.
#[component]
pub fn AgentLauncher() -> Element {
    let ui = use_context::<Signal<UiState>>();
    let open = ui.read().agent_launcher_open;

    rsx! {
        if open {
            LauncherInner {}
        }
    }
}

#[component]
fn LauncherInner() -> Element {
    let mut ui = use_context::<Signal<UiState>>();
    let mut cam = use_context::<Signal<CameraState>>();
    let graph = use_context::<Signal<GraphState>>();
    let positions = use_context::<Signal<NodePositions>>();

    let mut query = use_signal(String::new);
    let mut selected_idx = use_signal(|| 0usize);

    use_hook(|| {
        crate::helpers::dom::next_frame(|| {
            if let Some(el) = web_sys::window()
                .and_then(|w| w.document())
                .and_then(|d| d.get_element_by_id(LAUNCHER_INPUT_ID))
            {
                if let Ok(input) = el.dyn_into::<web_sys::HtmlInputElement>() {
                    let _ = input.focus();
                }
            }
        });
    });

    let q = query.read().to_lowercase();
    let g = graph.read();
    let mut matches: Vec<(String, String)> = g
        .nodes
        .values()
        .filter(|n| q.is_empty() || n.title.to_lowercase().contains(&q))
        .map(|n| (n.id.clone(), n.title.clone()))
        .collect();
    matches.sort_by(|a, b| a.1.cmp(&b.1));
    drop(g);

    let idx = selected_idx().min(matches.len().saturating_sub(1));

    let mut close = move || {
        ui.write().agent_launcher_open = false;
    };

    let mut select_agent = move |id: String| {
        if graph.read().nodes.contains_key(&id) {
            let node = positions.read().xy(&id).unwrap_or((0.0, 0.0));
            let mut cam_w = cam.write();
            let target = camera_centered_on(canvas_size(), node, cam_w.camera.zoom);
            cam_w.jump_to(target);
        }
        let mut ui_w = ui.write();
        ui_w.selected_node = Some(id);
        ui_w.agent_panel_open = true;
        ui_w.agent_launcher_open = false;
    };

    rsx! {
        ModalBackdrop {
            on_close: move |_| close(),
            backdrop_class: "fixed inset-0 bg-black/50 z-[10000] flex items-start justify-center pt-[20vh]".to_string(),
            div {
                class: "relative shadow-2xl w-[400px] max-h-[60vh] flex flex-col overflow-hidden",
                style: "background-color: rgba(20,26,36,0.85); backdrop-filter: blur(8px); border: 1px solid rgba(212,168,87,0.55); border-radius: 2px;",
                span { class: "brk tl" }
                span { class: "brk tr" }
                span { class: "brk bl" }
                span { class: "brk br" }

                input {
                    id: LAUNCHER_INPUT_ID,
                    class: "w-full px-4 py-3 bg-transparent text-cream text-sm border-b border-gray-700 focus:outline-none placeholder:text-mute",
                    placeholder: "Search agents...",
                    value: "{query}",
                    oninput: move |evt| {
                        query.set(evt.value());
                        selected_idx.set(0);
                    },
                    onkeydown: move |evt| {
                        match evt.key() {
                            Key::Escape => close(),
                            Key::ArrowDown => {
                                evt.prevent_default();
                                let max = matches.len().saturating_sub(1);
                                selected_idx.set((idx + 1).min(max));
                            }
                            Key::ArrowUp => {
                                evt.prevent_default();
                                selected_idx.set(idx.saturating_sub(1));
                            }
                            Key::Enter => {
                                if let Some((id, _)) = matches.get(idx) {
                                    select_agent(id.clone());
                                }
                            }
                            _ => {}
                        }
                    },
                }

                div {
                    class: "overflow-y-auto",
                    if matches.is_empty() {
                        div {
                            class: "px-4 py-6 text-center text-gray-500 text-xs",
                            "No agents found"
                        }
                    }
                    for (i, (id, title)) in matches.iter().enumerate() {
                        {
                            let is_selected = i == idx;
                            let row_class = if is_selected {
                                "px-4 py-2 flex items-center gap-3 cursor-pointer bg-gold/10 border-l-2 border-gold"
                            } else {
                                "px-4 py-2 flex items-center gap-3 cursor-pointer hover:bg-gray-800 border-l-2 border-transparent"
                            };
                            let id_clone = id.clone();
                            let short_id = short_id(id);
                            rsx! {
                                div {
                                    key: "{id}",
                                    class: "{row_class}",
                                    onclick: move |_| select_agent(id_clone.clone()),
                                    span {
                                        class: "text-sm text-gray-200",
                                        "{title}"
                                    }
                                    span {
                                        class: "text-[10px] text-gray-500 ml-auto",
                                        "{short_id}"
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}
