use dioxus::prelude::*;
use std::cell::RefCell;
use std::rc::Rc;
use wasm_bindgen::prelude::*;

use crate::models::{GraphState, ParticleState, SimState, UiState};
use crate::sim;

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

    // Run the rAF loop
    use_effect(move || {
        let cb: RafCallback = Rc::new(RefCell::new(None));
        let cb_clone = cb.clone();

        *cb.borrow_mut() = Some(Closure::new(move || {
            // Tick particles regardless of sim running state
            let has_particles = !particles.read().particles.is_empty();
            if has_particles {
                let mut p = particles.write();
                // Advance all particles and remove completed ones
                p.particles.retain_mut(|particle| particle.tick());
            }

            let is_running = sim_state.read().running;
            if !is_running && !has_particles {
                schedule_next_frame(&cb_clone);
                return;
            }

            if is_running {
                let params = sim_state.read().params.clone();
                let dragging = ui.read().dragging_node.is_some();

                let mut graph_w = graph.write();
                let edges = std::mem::take(&mut graph_w.edges);
                let max_speed = sim::tick(
                    &mut graph_w.nodes,
                    &edges,
                    &params,
                );
                graph_w.edges = edges;
                drop(graph_w);

                if max_speed < params.equilibrium_threshold && !dragging {
                    sim_state.write().running = false;
                }
            }

            schedule_next_frame(&cb_clone);
        }));

        // Start the loop
        let window = web_sys::window().unwrap();
        let cb_ref = cb.borrow();
        if let Some(ref closure) = *cb_ref {
            let _ = window.request_animation_frame(closure.as_ref().unchecked_ref());
        }
    });

    rsx! {}
}

fn schedule_next_frame(cb: &RafCallback) {
    let window = web_sys::window().unwrap();
    let cb_ref = cb.borrow();
    if let Some(ref closure) = *cb_ref {
        let _ = window.request_animation_frame(closure.as_ref().unchecked_ref());
    }
}
