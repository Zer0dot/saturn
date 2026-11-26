use dioxus::prelude::*;
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use wasm_bindgen::prelude::*;

use crate::models::{
    AskedEdgesState, GraphState, NodePositions, ParticleState, SimCache, SimState, UiState,
    MSG_LIFETIME_MS,
};
use crate::sim;

type RafCallback = Rc<RefCell<Option<Closure<dyn FnMut()>>>>;

/// Invisible component driving the force simulation via requestAnimationFrame.
#[component]
pub fn SimLoop(graph_mounted: ReadSignal<bool>) -> Element {
    let graph = use_context::<Signal<GraphState>>();
    let asked_edges = use_context::<Signal<AskedEdgesState>>();
    let mut positions = use_context::<Signal<NodePositions>>();
    let mut sim_state = use_context::<Signal<SimState>>();
    let cache = use_hook(|| Rc::new(RefCell::new(SimCache::default())));
    let ui = use_context::<Signal<UiState>>();
    let mut particles = use_context::<Signal<ParticleState>>();
    let ws_socket = use_context::<Signal<Option<web_sys::WebSocket>>>();

    // Hoisted so use_drop can clean them up.
    let cb: RafCallback = use_hook(|| Rc::new(RefCell::new(None)));
    let raf_id = use_hook(|| Rc::new(Cell::new(0i32)));

    // Cancel pending frame and break the Rc cycle on unmount.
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

    use_effect({
        let cb = cb.clone();
        let raf_id = raf_id.clone();
        let cache_c = cache.clone();
        move || {
            let cb_clone = cb.clone();
            let raf_id_clone = raf_id.clone();
            let cache_c = cache_c.clone();

            *cb.borrow_mut() = Some(Closure::new(move || {
                // Browsers may throttle rAF to ~1fps when hidden — skip stale work.
                if let Some(doc) = web_sys::window().and_then(|w| w.document()) {
                    if doc.hidden() {
                        schedule_next_frame(&cb_clone, &raf_id_clone);
                        return;
                    }
                }

                // CSS-animated particles: per-frame is an O(1) expiry check,
                // signal written only when a sweep is needed.
                let now_ms = js_sys::Date::now();
                let (has_particles, needs_sweep) = {
                    let p = particles.read();
                    let empty = p.is_empty();
                    (!empty, !empty && p.front_expired(now_ms))
                };
                if needs_sweep {
                    particles.write().sweep_expired(now_ms);
                }

                let (is_running, has_ephemerals) = {
                    let s = sim_state.read();
                    (s.running, !cache_c.borrow().ephemeral_ids.is_empty())
                };
                if !graph_frame_active(graph_mounted(), is_running, has_particles, has_ephemerals) {
                    schedule_next_frame(&cb_clone, &raf_id_clone);
                    return;
                }

                let authoritative = positions.peek().authoritative;
                let mut positions_changed = false;
                let mut settled = false;

                // Block-scoped so signal guards drop before the orbit step
                // re-acquires them (double-borrow trap).
                if should_tick_forces(is_running, authoritative) {
                    let dragging = ui.read().dragging_node.is_some();

                    // Own signal so 60Hz writes don't invalidate topology-only
                    // `GraphState` subscribers.
                    let (max_speed, params_threshold) = {
                        let graph_r = graph.read();
                        let sim_r = sim_state.read();
                        let mut cache_w = cache_c.borrow_mut();
                        cache_w.sync_agent_ids(&graph_r.nodes);
                        let ms = with_positions_silent(positions, |pos_w| {
                            sim::tick(
                                &cache_w.agent_ids,
                                &graph_r.nodes,
                                &graph_r.edges,
                                &mut pos_w.positions,
                                &sim_r.params,
                            )
                        });
                        (ms, sim_r.params.equilibrium_threshold)
                    };
                    positions_changed = true;

                    if max_speed < params_threshold && !dragging {
                        sim_state.write().running = false;
                        settled = true;
                        // No-op outside a drag→settle window.
                        crate::helpers::drag_settle::broadcast_settle_diff(
                            ui, positions, ws_socket,
                        );
                    }
                }

                // Ephemeral orbits rotate even when the sim sleeps (visual, not
                // physics); block-scoped for guard drop.
                if has_ephemerals {
                    let graph_r = graph.read();
                    let mut cache_w = cache_c.borrow_mut();
                    cache_w.sync_agent_ids(&graph_r.nodes);
                    with_positions_silent(positions, |pos_w| {
                        sim::forces::update_orbits(
                            &mut cache_w,
                            &graph_r.nodes,
                            &mut pos_w.positions,
                        );
                    });
                    positions_changed = true;
                }

                if positions_changed {
                    if let Some(document) = web_sys::window().and_then(|window| window.document()) {
                        crate::components::graph::sync_document_positions(
                            &document,
                            &graph.peek(),
                            &positions.peek(),
                            &asked_edges.peek(),
                        );
                    }
                }
                if settled {
                    drop(positions.write());
                }

                // Keeps particle cx/cy on the edge line; bypasses Dioxus,
                // mutating the DOM via web_sys — no vdom diff/re-render.
                if has_particles {
                    if let Some(doc) = web_sys::window().and_then(|w| w.document()) {
                        let particles_read = particles.read();
                        let positions_read = positions.read();
                        for p in &particles_read.particles {
                            let from = positions_read.xy(&p.from_id);
                            let to = positions_read.xy(&p.to_id);
                            if let (Some((fx, fy)), Some((tx, ty))) = (from, to) {
                                let elapsed = now_ms - p.spawn_at;
                                let t = (elapsed / MSG_LIFETIME_MS).clamp(0.0, 1.0);
                                let x = fx + t * (tx - fx);
                                let y = fy + t * (ty - fy);
                                if let Some(elt) =
                                    doc.get_element_by_id(&format!("particle-{}", p.key))
                                {
                                    let _ = elt.set_attribute("cx", &x.to_string());
                                    let _ = elt.set_attribute("cy", &y.to_string());
                                }
                            }
                        }
                    }
                }

                schedule_next_frame(&cb_clone, &raf_id_clone);
            }));

            if let Some(window) = web_sys::window() {
                let cb_ref = cb.borrow();
                if let Some(ref closure) = *cb_ref {
                    if let Ok(id) = window.request_animation_frame(closure.as_ref().unchecked_ref())
                    {
                        raf_id.set(id);
                    }
                }
            }
        }
    });

    rsx! {}
}

#[allow(deprecated)]
fn with_positions_silent<R>(
    positions: Signal<NodePositions>,
    update: impl FnOnce(&mut NodePositions) -> R,
) -> R {
    update(&mut positions.write_silent())
}

/// Agent forces wait for the authoritative layout (Welcome or the bootstrap
/// timeout); ticking on clustered ring seeds visibly pulls nodes together
/// before the saved layout snaps in. `running` stays true while gated, so the
/// first authoritative frame ticks without a wake.
fn should_tick_forces(running: bool, authoritative: bool) -> bool {
    running && authoritative
}

fn graph_frame_active(mounted: bool, running: bool, particles: bool, ephemerals: bool) -> bool {
    mounted && (running || particles || ephemerals)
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::Position;
    use dioxus::dioxus_core::NoOpMutations;

    thread_local! {
        static POSITION_SIGNAL: RefCell<Option<Signal<NodePositions>>> = const { RefCell::new(None) };
        static POSITION_RENDERS: Cell<u32> = const { Cell::new(0) };
    }

    #[component]
    fn PositionSubscriber() -> Element {
        let positions = use_context::<Signal<NodePositions>>();
        let _ = positions.read().xy("a");
        POSITION_RENDERS.with(|count| count.set(count.get() + 1));
        rsx! {}
    }

    #[component]
    fn PositionRoot() -> Element {
        let positions = use_context_provider(|| Signal::new(NodePositions::default()));
        POSITION_SIGNAL.with(|slot| *slot.borrow_mut() = Some(positions));
        rsx! { PositionSubscriber {} }
    }

    #[test]
    fn simulation_position_write_does_not_schedule_subscriber_render() {
        POSITION_RENDERS.with(|count| count.set(0));
        let mut dom = VirtualDom::new(PositionRoot);
        dom.rebuild_in_place();

        dom.in_runtime(|| {
            let positions = POSITION_SIGNAL.with(|slot| slot.borrow().expect("position signal"));
            with_positions_silent(positions, |state| {
                state.insert("a".into(), Position::at(12.0, 34.0));
            });
        });
        dom.render_immediate(&mut NoOpMutations);

        assert_eq!(POSITION_RENDERS.with(Cell::get), 1);
        let position = dom.in_runtime(|| {
            let positions = POSITION_SIGNAL.with(|slot| slot.borrow().expect("position signal"));
            let position = positions.peek().xy("a");
            position
        });
        assert_eq!(position, Some((12.0, 34.0)));
    }

    #[test]
    fn unmounted_graph_never_runs_frame_work_and_legacy_wakes() {
        let mut graph_frames = 0;
        for running in [false, true] {
            for particles in [false, true] {
                for ephemerals in [false, true] {
                    if graph_frame_active(false, running, particles, ephemerals) {
                        graph_frames += 1;
                    }
                    assert_eq!(
                        graph_frame_active(true, running, particles, ephemerals),
                        running || particles || ephemerals,
                    );
                }
            }
        }
        assert_eq!(graph_frames, 0);
    }

    #[test]
    fn particle_expiry_does_not_depend_on_a_mounted_graph() {
        let mut particles = ParticleState::default();
        particles.particles.push(crate::models::ActiveParticle {
            key: 1,
            from_id: "a".into(),
            to_id: "b".into(),
            from_x: 0.0,
            from_y: 0.0,
            color: "gold".into(),
            spawn_at: 0.0,
        });
        assert!(particles.front_expired(MSG_LIFETIME_MS));
        particles.sweep_expired(MSG_LIFETIME_MS);
        assert!(particles.is_empty());
        assert!(!graph_frame_active(
            false,
            true,
            !particles.is_empty(),
            true
        ));
    }

    #[test]
    fn forces_gated_until_authoritative() {
        assert!(!should_tick_forces(true, false));
    }

    #[test]
    fn forces_tick_once_authoritative_via_either_path() {
        // Welcome and the bootstrap timeout both flip the same flag.
        assert!(should_tick_forces(true, true));
    }

    #[test]
    fn stopped_sim_never_ticks() {
        assert!(!should_tick_forces(false, true));
        assert!(!should_tick_forces(false, false));
    }
}
