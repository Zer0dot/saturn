use dioxus::prelude::*;
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use wasm_bindgen::prelude::*;

use crate::models::{GraphState, NodePositions, ParticleState, SimState, UiState};
use crate::sim;

use crate::models::{PARTICLE_FRAME_HIGH, PARTICLE_FRAME_LOW};

type RafCallback = Rc<RefCell<Option<Closure<dyn FnMut()>>>>;

/// Invisible component that drives the force simulation via requestAnimationFrame.
#[component]
pub fn SimLoop() -> Element {
    let graph = use_context::<Signal<GraphState>>();
    let mut positions = use_context::<Signal<NodePositions>>();
    let mut sim_state = use_context::<Signal<SimState>>();
    let ui = use_context::<Signal<UiState>>();
    let mut particles = use_context::<Signal<ParticleState>>();
    let ws_socket = use_context::<Signal<Option<web_sys::WebSocket>>>();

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

                let (is_running, has_ephemerals) = {
                    let s = sim_state.read();
                    (s.running, !s.ephemeral_ids.is_empty())
                };
                if !is_running && !has_particles && !has_ephemerals {
                    schedule_next_frame(&cb_clone, &raf_id_clone);
                    return;
                }

                // Force-sim tick. Scoped in its own block so all signal write
                // guards are released before the orbit step below acquires
                // its own — avoids the double-borrow trap that would
                // otherwise rely on hand-managed drop() ordering.
                if is_running {
                    let dragging = ui.read().dragging_node.is_some();

                    // Positions live in their own signal so drag + sim writes
                    // at 60Hz don't invalidate subscribers of the topology-only
                    // `GraphState`. Read graph immutably for nodes + edges,
                    // mutate positions only.
                    let (max_speed, params_threshold) = {
                        let graph_r = graph.read();
                        let mut sim_w = sim_state.write();
                        sim_w.sync_agent_ids(&graph_r.nodes);
                        let mut pos_w = positions.write();
                        let ms = sim::tick(
                            &sim_w.agent_ids,
                            &graph_r.nodes,
                            &graph_r.edges,
                            &mut pos_w.positions,
                            &sim_w.params,
                        );
                        (ms, sim_w.params.equilibrium_threshold)
                    };

                    if max_speed < params_threshold && !dragging {
                        sim_state.write().running = false;
                        // Broadcast PositionUpdate for every node that moved
                        // past SETTLE_EPSILON during the drag → settle window.
                        // No-op outside of a drag (guarded by the
                        // `pending_settle_broadcast` flag).
                        crate::helpers::drag_settle::broadcast_settle_diff(
                            ui, positions, ws_socket,
                        );
                    }
                }

                // Always advance ephemeral orbits while forks exist, even if
                // the force sim is asleep. Orbits are visual animation, not
                // physics — they need to keep rotating so the eye reads
                // "in-flight ephemeral probe" rather than "stuck dot." Scoped
                // so guards drop at block end without manual ordering.
                if has_ephemerals {
                    let graph_r = graph.read();
                    let mut sim_w = sim_state.write();
                    sim_w.sync_agent_ids(&graph_r.nodes);
                    let mut pos_w = positions.write();
                    sim::forces::update_orbits(&mut sim_w, &graph_r.nodes, &mut pos_w.positions);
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
