//! Ctrl+E command palette for quick agent selection.
//! Fuzzy-filters agents by name, centers camera on selection.

use dioxus::prelude::*;
use wasm_bindgen::JsCast;

use crate::components::shell::ModalBackdrop;
use crate::models::{GraphState, NodePositions, UiState};

const LAUNCHER_INPUT_ID: &str = "agent-launcher-input";

/// Outer component — observes `agent_launcher_open` and conditionally renders
/// the inner launcher UI. Using a separate component for the inner UI ensures
/// the hooks (query signal, focus effect) get fresh state each time the
/// launcher is opened.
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
    let graph = use_context::<Signal<GraphState>>();
    let positions = use_context::<Signal<NodePositions>>();

    let mut query = use_signal(String::new);
    let mut selected_idx = use_signal(|| 0usize);

    // Focus the input once, after mount
    use_hook(|| {
        let cb = wasm_bindgen::closure::Closure::once(move || {
            if let Some(el) = web_sys::window()
                .and_then(|w| w.document())
                .and_then(|d| d.get_element_by_id(LAUNCHER_INPUT_ID))
            {
                if let Ok(input) = el.dyn_into::<web_sys::HtmlInputElement>() {
                    let _ = input.focus();
                }
            }
        });
        if let Some(win) = web_sys::window() {
            let _ = win.request_animation_frame(cb.as_ref().unchecked_ref());
        }
        cb.forget();
    });

    let q = query.read().to_lowercase();
    let g = graph.read();
    let mut matches: Vec<(String, String)> = g
        .nodes
        .values()
        .filter(|n| {
            q.is_empty() || n.title.to_lowercase().contains(&q)
        })
        .map(|n| (n.id.clone(), n.title.clone()))
        .collect();
    matches.sort_by(|a, b| a.1.cmp(&b.1));
    drop(g);

    let idx = selected_idx().min(matches.len().saturating_sub(1));

    let mut close = move || {
        ui.write().agent_launcher_open = false;
    };

    let mut select_agent = move |id: String| {
        let g = graph.read();
        if g.nodes.contains_key(&id) {
            drop(g);
            let (nx, ny) = positions.read().xy(&id).unwrap_or((0.0, 0.0));
            let (canvas_w, canvas_h) = web_sys::window()
                .and_then(|w| w.document())
                .and_then(|d| d.get_element_by_id("canvas"))
                .map(|el| {
                    let rect = el.get_bounding_client_rect();
                    (rect.width(), rect.height())
                })
                .unwrap_or((1000.0, 700.0));
            let mut ui_w = ui.write();
            let zoom = ui_w.camera.zoom;
            ui_w.camera.x = canvas_w / 2.0 - nx * zoom;
            ui_w.camera.y = canvas_h / 2.0 - ny * zoom;
            ui_w.parallax_pan = (ui_w.camera.x, ui_w.camera.y);
            ui_w.camera_anim_id = None;
            ui_w.selected_node = Some(id);
            ui_w.agent_panel_open = true;
            ui_w.agent_launcher_open = false;
        } else {
            drop(g);
            let mut ui_w = ui.write();
            ui_w.selected_node = Some(id);
            ui_w.agent_panel_open = true;
            ui_w.agent_launcher_open = false;
        }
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
                            // Saturn voice: selected row gets a faint gold wash
                            // matching the Saturn primary accent; hover stays
                            // neutral so the active state stays dominant.
                            let row_class = if is_selected {
                                "px-4 py-2 flex items-center gap-3 cursor-pointer bg-gold/10 border-l-2 border-gold"
                            } else {
                                "px-4 py-2 flex items-center gap-3 cursor-pointer hover:bg-gray-800 border-l-2 border-transparent"
                            };
                            let id_clone = id.clone();
                            let short_id = &id[..8.min(id.len())];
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
