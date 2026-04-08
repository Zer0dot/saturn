use dioxus::prelude::*;
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use wasm_bindgen::prelude::*;

use crate::models::{GraphState, ParticleState, SimState, UiState};
use crate::sim;

use crate::models::{PARTICLE_FRAME_HIGH, PARTICLE_FRAME_LOW};

type RafCallback = Rc<RefCell<Option<Closure<dyn FnMut()>>>>;

/// Invisible component that drives the force simulation via requestAnimationFrame.
#[component]
pub fn SimLoop() -> Element {
    let mut graph = use_context::<Signal<GraphState>>();
    let mut sim_state = use_context::<Signal<SimState>>();
    let ui = use_context::<Signal<UiState>>();
    let mut particles = use_context::<Signal<ParticleState>>();

    // Start sim on mount
    use_effect(move || {
        sim_state.write().running = true;
    });

    // Hoisted so use_drop can access them for cleanup
    let cb: RafCallback = use_hook(|| Rc::new(RefCell::new(None)));
    let raf_id = use_hook(|| Rc::new(Cell::new(0i32)));

    // Cancel pending frame and break Rc cycle on unmount
    use_drop({
        let cb = cb.clone();
        let raf_id = raf_id.clone();
        move || {
            if let Some(window) = web_sys::window() {
                let _ = window.cancel_animation_frame(raf_id.get());
            }
            *cb.borrow_mut() = None;
        }
    });

    // Run the rAF loop
    use_effect({
        let cb = cb.clone();
        let raf_id = raf_id.clone();
        move || {
            let cb_clone = cb.clone();
            let raf_id_clone = raf_id.clone();

            *cb.borrow_mut() = Some(Closure::new(move || {
                // Belt-and-suspenders for browsers that throttle rAF to ~1fps
                // instead of fully suppressing it — skip stale work
                if let Some(doc) = web_sys::window().and_then(|w| w.document()) {
                    if doc.hidden() {
                        schedule_next_frame(&cb_clone, &raf_id_clone);
                        return;
                    }
                }

                // Tick particles regardless of sim running state
                let has_particles = !particles.read().particles.is_empty();
                if has_particles {
                    let mut p = particles.write();
                    // Cap particles to prevent frame spikes after tab refocus
                    let len = p.particles.len();
                    if len > PARTICLE_FRAME_HIGH {
                        p.particles.drain(..len - PARTICLE_FRAME_LOW);
                    }
                    p.particles.retain_mut(|particle| particle.tick());
                }

                let is_running = sim_state.read().running;
                if !is_running && !has_particles {
                    schedule_next_frame(&cb_clone, &raf_id_clone);
                    return;
                }

                if is_running {
                    let params = sim_state.read().params.clone();
                    let dragging = ui.read().dragging_node.is_some();

                    let mut graph_w = graph.write();
                    // mem::take + move-back: avoids borrow conflict between nodes and edges
                    let edges = std::mem::take(&mut graph_w.edges);
                    let max_speed = sim::tick(&mut graph_w.nodes, &edges, &params);
                    graph_w.edges = edges;

                    if max_speed < params.equilibrium_threshold && !dragging {
                        // Persist the settled layout so refresh restores it.
                        // Skip when the graph has no non-user nodes — this
                        // prevents the initial mount-time settle (empty graph,
                        // pre-REST-fetch) from clobbering stored state.
                        let has_real_nodes = graph_w.nodes.iter()
                            .any(|(id, _)| id != "user");
                        if has_real_nodes {
                            crate::helpers::storage::save_layout(&graph_w);
                        }
                        drop(graph_w);
                        sim_state.write().running = false;
                    }
                }

                schedule_next_frame(&cb_clone, &raf_id_clone);
            }));

            // Start the loop
            if let Some(window) = web_sys::window() {
                let cb_ref = cb.borrow();
                if let Some(ref closure) = *cb_ref {
                    if let Ok(id) =
                        window.request_animation_frame(closure.as_ref().unchecked_ref())
                    {
                        raf_id.set(id);
                    }
                }
            }
        }
    });

    rsx! {}
}

fn schedule_next_frame(cb: &RafCallback, raf_id: &Rc<Cell<i32>>) {
    if let Some(window) = web_sys::window() {
        let cb_ref = cb.borrow();
        if let Some(ref closure) = *cb_ref {
            if let Ok(id) = window.request_animation_frame(closure.as_ref().unchecked_ref()) {
                raf_id.set(id);
            }
        }
    }
}
