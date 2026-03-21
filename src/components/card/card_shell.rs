use std::cell::RefCell;
use std::rc::Rc;

use dioxus::prelude::*;
use wasm_bindgen::JsCast;

use crate::helpers::dom;
use crate::helpers::dom::ListenerHandle;
use crate::models::{GraphState, UiState};

const MIN_WIDTH: f64 = 280.0;
const MIN_HEIGHT: f64 = 200.0;
const DEFAULT_WIDTH: f64 = 480.0;
const DEFAULT_HEIGHT: f64 = 600.0;
// World-unit offset from node center to card top-left (right edge of node + small gap)
const CARD_OFFSET_WX: f64 = 22.0;
const CARD_OFFSET_WY: f64 = 0.0;

/// Shared card shell: positioning, z-index, pinning, dragging, resize.
/// Wraps card-specific content passed as children.
#[component]
pub fn CardShell(
    card_id: String,
    node_x: f64,
    node_y: f64,
    #[props(default = DEFAULT_WIDTH)] default_width: f64,
    #[props(default = DEFAULT_HEIGHT)] default_height: f64,
    #[props(default = "border-gray-700".to_string())] border_class: String,
    children: Element,
) -> Element {
    let mut ui = use_context::<Signal<UiState>>();
    let graph = use_context::<Signal<GraphState>>();

    // Positioning
    let ui_r = ui.read();
    let is_pinned = ui_r.pinned_cards.contains(&card_id);
    let z_index = ui_r.card_z_indices.get(&card_id).copied().unwrap_or(0);
    let zoom = ui_r.camera.zoom;
    // SVG element's page offset — needed because world_to_screen returns SVG-local
    // coordinates, but cards are absolutely positioned in the viewport.
    let svg_offset = web_sys::window()
        .and_then(|w| w.document())
        .and_then(|d| d.get_element_by_id("canvas"))
        .map(|el| {
            let rect = el.get_bounding_client_rect();
            (rect.left(), rect.top())
        })
        .unwrap_or((0.0, 0.0));

    let (card_left, card_top) = if let Some(&(px, py)) = ui_r.card_positions.get(&card_id) {
        (px, py)
    } else {
        let (sx, sy) = ui_r.camera.world_to_screen(node_x + CARD_OFFSET_WX, node_y + CARD_OFFSET_WY);
        (sx + svg_offset.0, sy + svg_offset.1)
    };
    let pass_through = ui_r.panning
        || ui_r.dragging_node.is_some()
        || ui_r.creating_node.is_some()
        || ui_r.connecting_from.is_some();
    drop(ui_r);

    let card_pointer = if pass_through { "none" } else { "auto" };

    // Shell state — read persisted size from UiState, fall back to defaults
    let (init_w, init_h) = ui
        .read()
        .card_sizes
        .get(&card_id)
        .copied()
        .unwrap_or((default_width, default_height));
    let mut card_width = use_signal(move || init_w);
    let mut card_height = use_signal(move || init_h);
    let mut resizing = use_signal(|| false);
    let mut resize_start = use_signal(|| None::<(f64, f64, f64, f64)>); // (mouse_x, mouse_y, width, height)
    let mut dragging_card = use_signal(|| false);
    let mut drag_start = use_signal(|| None::<(f64, f64, f64, f64)>);

    let w = card_width();
    let h = card_height();

    let card_container_id = format!("card-{}", card_id);

    // Window-level mousemove/mouseup for resize + card dragging
    let listener_handles: Rc<RefCell<Vec<ListenerHandle>>> =
        use_hook(|| Rc::new(RefCell::new(Vec::new())));
    let handles_effect = listener_handles.clone();
    let handles_drop = listener_handles.clone();

    let current_card_id = use_signal(|| card_id.clone());

    use_effect(move || {
        handles_effect.borrow_mut().clear();
        let window: web_sys::EventTarget = web_sys::window().unwrap().into();

        let mm_handle = dom::add_listener(&window, "mousemove", move |evt: web_sys::Event| {
            let evt: web_sys::MouseEvent = evt.dyn_into().unwrap();
            if resizing() {
                if let Some((mx0, my0, w0, h0)) = resize_start() {
                    let ui_r = ui.read();
                    let scale = if ui_r.pinned_cards.contains(&*current_card_id.read()) {
                        1.0
                    } else {
                        ui_r.camera.zoom
                    };
                    drop(ui_r);
                    // Mouse delta in screen pixels, divided by scale for CSS units
                    let dx = (evt.client_x() as f64 - mx0) / scale;
                    let dy = (evt.client_y() as f64 - my0) / scale;
                    let new_w = (w0 + dx).max(MIN_WIDTH);
                    let new_h = (h0 + dy).max(MIN_HEIGHT);
                    card_width.set(new_w);
                    card_height.set(new_h);
                    ui.write()
                        .card_sizes
                        .insert(current_card_id.read().clone(), (new_w, new_h));
                }
            } else if dragging_card() {
                if let Some((mx0, my0, cx0, cy0)) = drag_start() {
                    let dx = evt.client_x() as f64 - mx0;
                    let dy = evt.client_y() as f64 - my0;
                    ui.write()
                        .card_positions
                        .insert(current_card_id.read().clone(), (cx0 + dx, cy0 + dy));
                }
            }
        });

        let mut resizing_up = resizing;
        let mut dragging_up = dragging_card;
        let mut resize_start_up = resize_start;
        let mu_handle = dom::add_listener(&window, "mouseup", move |_evt: web_sys::Event| {
            if resizing_up() {
                resizing_up.set(false);
                resize_start_up.set(None);
            }
            if dragging_up() {
                dragging_up.set(false);
            }
        });

        handles_effect.borrow_mut().extend([mm_handle, mu_handle]);
    });

    use_drop(move || {
        handles_drop.borrow_mut().clear();
    });

    // Pin toggle
    let pin_card_id = card_id.clone();
    let mut on_pin_toggle = move |_: ()| {
        let currently_pinned = ui.read().pinned_cards.contains(&pin_card_id);
        if currently_pinned {
            let mut ui_w = ui.write();
            ui_w.pinned_cards.remove(&pin_card_id);
            ui_w.card_positions.remove(&pin_card_id);
            ui_w.selected_node = Some(pin_card_id.clone());
        } else {
            // Find node position from agents or effects
            let g = graph.read();
            let node_pos = g
                .nodes
                .get(&pin_card_id)
                .map(|n| (n.x, n.y))
                .or_else(|| g.effects.get(&pin_card_id).map(|e| (e.x, e.y)));
            drop(g);
            let mut ui_w = ui.write();
            if let Some((nx, ny)) = node_pos {
                let (sx, sy) = ui_w.camera.world_to_screen(
                    nx + CARD_OFFSET_WX,
                    ny + CARD_OFFSET_WY,
                );
                let svg_off = web_sys::window()
                    .and_then(|w| w.document())
                    .and_then(|d| d.get_element_by_id("canvas"))
                    .map(|el| {
                        let rect = el.get_bounding_client_rect();
                        (rect.left(), rect.top())
                    })
                    .unwrap_or((0.0, 0.0));
                ui_w.card_positions.insert(pin_card_id.clone(), (sx + svg_off.0, sy + svg_off.1));
            }
            ui_w.pinned_cards.insert(pin_card_id.clone());
            if ui_w.selected_node.as_deref() == Some(pin_card_id.as_str()) {
                ui_w.selected_node = None;
            }
        }
    };

    // Drag start (pinned cards only)
    let drag_card_id = card_id.clone();
    let mut on_drag_start = move |coords: (f64, f64)| {
        let ui_r = ui.read();
        if let Some(&(cx, cy)) = ui_r.card_positions.get(&drag_card_id) {
            drop(ui_r);
            drag_start.set(Some((coords.0, coords.1, cx, cy)));
            dragging_card.set(true);
        }
    };

    let cursor = if is_pinned { "cursor-move" } else { "" };
    let focus_id = card_id.clone();
    let pin_label = if is_pinned { "Unpin" } else { "Pin" };
    let pin_class = if is_pinned {
        "text-xs px-1.5 py-0.5 rounded bg-blue-600 text-white"
    } else {
        "text-xs px-1.5 py-0.5 rounded bg-gray-700 text-gray-400 hover:bg-gray-600 hover:text-white transition-colors"
    };

    rsx! {
        div {
            class: "agent-card",
            style: if is_pinned {
                format!("left: {card_left}px; top: {card_top}px; z-index: {z_index}; pointer-events: {card_pointer};")
            } else {
                format!("left: {card_left}px; top: {card_top}px; z-index: {z_index}; pointer-events: {card_pointer}; transform: scale({zoom}); transform-origin: top left;")
            },
            onmousedown: move |evt| {
                evt.stop_propagation();
                // Z-index
                let mut ui_w = ui.write();
                let z = ui_w.next_z_index;
                ui_w.card_z_indices.insert(focus_id.clone(), z);
                ui_w.next_z_index = z + 1;
            },
            div {
                id: "{card_container_id}",
                class: "bg-gray-900 {border_class} border rounded-lg shadow-2xl overflow-hidden flex flex-col relative",
                style: "width: {w}px; height: {h}px;",

                // Title bar (drag handle)
                div {
                    class: "flex items-center justify-end px-2 py-1 bg-gray-800/50 border-b border-gray-700/50 select-none {cursor}",
                    onmousedown: move |evt| {
                        if is_pinned {
                            evt.stop_propagation();
                            let coords = evt.page_coordinates();
                            on_drag_start((coords.x, coords.y));
                        }
                    },
                    button {
                        class: "{pin_class}",
                        onmousedown: |evt| evt.stop_propagation(),
                        onclick: move |_| on_pin_toggle(()),
                        "{pin_label}"
                    }
                }

                // Card-specific content
                {children}

                // Resize handle
                div {
                    class: "absolute bottom-0 right-0 w-4 h-4 cursor-nwse-resize",
                    onmousedown: move |evt| {
                        evt.stop_propagation();
                        let coords = evt.page_coordinates();
                        resize_start.set(Some((coords.x, coords.y, card_width(), card_height())));
                        resizing.set(true);
                    },
                    svg {
                        class: "w-4 h-4 text-gray-500",
                        view_box: "0 0 16 16",
                        line { x1: "14", y1: "6", x2: "6", y2: "14", stroke: "currentColor", stroke_width: "1.5" }
                        line { x1: "14", y1: "10", x2: "10", y2: "14", stroke: "currentColor", stroke_width: "1.5" }
                        line { x1: "14", y1: "14", x2: "14", y2: "14", stroke: "currentColor", stroke_width: "1.5" }
                    }
                }
            }
        }
    }
}
