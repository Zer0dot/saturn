use dioxus::prelude::*;

use super::ModalBackdrop;
use crate::components::tutorial::script::STEPS as TUTORIAL_STEPS;
use crate::models::{CurrentUserState, SimState, TutorialState, UiState};
use crate::net::api;

#[component]
pub fn DevPanel() -> Element {
    let mut sim = use_context::<Signal<SimState>>();
    let mut current_user = use_context::<Signal<CurrentUserState>>();
    let mut ui = use_context::<Signal<UiState>>();
    let mut tutorial = use_context::<Signal<TutorialState>>();
    let tut_step = tutorial.read().step_index;
    let tut_total = TUTORIAL_STEPS.len();
    let params = sim.read().params.clone();
    let is_running = sim.read().running;
    let font_scale = ui.read().agent_panel_font_scale;
    let typewriter_enabled = ui.read().typewriter_enabled;
    let typewriter_rate = ui.read().typewriter_rate_cps;
    let typewriter_drain = ui.read().typewriter_drain_multiplier;
    let logged_in_as = current_user
        .read()
        .user
        .as_ref()
        .map(|u| u.display_name.clone());

    let status_text = if is_running { "running" } else { "sleeping" };
    let status_class = if is_running {
        "text-green-400"
    } else {
        "text-yellow-400"
    };
    let btn_text = if is_running { "Pause" } else { "Wake" };

    rsx! {
        // Transparent full-screen catcher: click-out + Esc dismiss the panel,
        // matching the other overlays, without dimming the canvas behind it.
        ModalBackdrop {
            backdrop_class: "fixed inset-0 z-50".to_string(),
            on_close: move |_| {
                let mut ui = ui;
                ui.write().dev_panel_open = false;
            },
            div {
            class: "fixed top-16 right-4 w-72 p-4 text-xs text-gray-300 z-50 shadow-2xl",
            style: "background-color: rgba(20,26,36,0.85); backdrop-filter: blur(8px); border: 1px solid rgba(139,168,200,0.16); border-radius: 2px;",
            span { class: "brk tl" }
            span { class: "brk tr" }
            span { class: "brk bl" }
            span { class: "brk br" }
            div {
                class: "flex items-center gap-2 mb-3",
                span { class: "w-1.5 h-1.5 bg-gold", style: "border-radius: 1px;" }
                h3 {
                    class: "font-mono text-[11px] text-cream font-bold",
                    style: "letter-spacing: 0.22em;",
                    "DEV · FORCE SIM"
                }
            }

            div {
                class: "flex items-center justify-between mb-3",
                div {
                    class: "flex items-center gap-1",
                    span { "Simulation: " }
                    span { class: "{status_class}", "{status_text}" }
                }
                button {
                    class: "px-2 py-0.5 rounded text-bg bg-gold hover:bg-amber font-medium",
                    onclick: move |_| {
                        let mut s = sim.write();
                        s.running = !s.running;
                    },
                    "{btn_text}"
                }
            }

            // Tutorial walk-through — replay from step 0 or step manually
            // through the flow (works without Saturn; advance conditions are
            // wired but inert until the swarm exists).
            div {
                class: "flex items-center justify-between mb-3 pb-3 border-b border-gray-800",
                div {
                    class: "flex items-center gap-2",
                    span { "Tutorial: " }
                    span { class: "text-cream font-mono", "{tut_step + 1}/{tut_total}" }
                }
                div {
                    class: "flex items-center gap-1",
                    button {
                        class: "px-1.5 py-0.5 rounded border border-gray-700 hover:border-gold text-cream",
                        onclick: move |_| {
                            let mut t = tutorial.write();
                            t.launched = true;
                            t.completed = false;
                            if t.step_index > 0 {
                                let i = t.step_index - 1;
                                t.go_to(i);
                            }
                        },
                        "\u{25c0}"
                    }
                    button {
                        class: "px-1.5 py-0.5 rounded border border-gray-700 hover:border-gold text-cream",
                        onclick: move |_| {
                            let mut t = tutorial.write();
                            t.launched = true;
                            t.completed = false;
                            let max = TUTORIAL_STEPS.len().saturating_sub(1);
                            if t.step_index < max {
                                let i = t.step_index + 1;
                                t.go_to(i);
                            }
                        },
                        "\u{25b6}"
                    }
                    button {
                        class: "px-2 py-0.5 rounded text-bg bg-gold hover:bg-amber font-medium",
                        onclick: move |_| tutorial.write().replay(),
                        "Replay"
                    }
                }
            }

            ParamSlider { label: "Repulsion", value: params.repulsion_strength, min: 0.0, max: 1000.0, field: "repulsion_strength" }
            ParamSlider { label: "Spring K", value: params.spring_stiffness, min: 0.0, max: 0.2, field: "spring_stiffness" }
            ParamSlider { label: "Rest Length", value: params.spring_rest_length, min: 50.0, max: 500.0, field: "spring_rest_length" }
            ParamSlider { label: "Damping", value: params.damping, min: 0.5, max: 1.0, field: "damping" }
            ParamSlider { label: "WS Attraction", value: params.workstream_attraction, min: 0.0, max: 0.1, field: "workstream_attraction" }

            ParamSlider { label: "Max Velocity", value: params.max_velocity, min: 1.0, max: 20.0, field: "max_velocity" }
            ParamSlider { label: "Sleep Velocity", value: params.equilibrium_threshold, min: 0.001, max: 1.0, field: "equilibrium_threshold" }

            // History batch size (integer slider)
            div {
                class: "mb-2",
                div {
                    class: "flex justify-between mb-0.5",
                    span { "History Batch" }
                    span { class: "text-gray-500", "{params.history_batch_size}" }
                }
                input {
                    r#type: "range",
                    class: "w-full h-1 accent-blue-500",
                    min: "50",
                    max: "500",
                    step: "50",
                    value: "{params.history_batch_size}",
                    oninput: move |evt| {
                        if let Ok(v) = evt.value().parse::<u32>() {
                            sim.write().params.history_batch_size = v;
                        }
                    },
                }
            }

            // Edge fade duration (minutes, stored as seconds)
            {
                let fade_mins = params.edge_fade_duration_secs / 60.0;
                let mut sim_inner = sim;
                rsx! {
                    div {
                        class: "mb-2",
                        div {
                            class: "flex justify-between mb-0.5",
                            span { "Edge Fade" }
                            span { class: "text-gray-500", "{fade_mins:.0} min" }
                        }
                        input {
                            r#type: "range",
                            class: "w-full h-1 accent-blue-500",
                            min: "1",
                            max: "120",
                            step: "1",
                            value: "{fade_mins:.0}",
                            oninput: move |evt| {
                                if let Ok(v) = evt.value().parse::<f64>() {
                                    sim_inner.write().params.edge_fade_duration_secs = v * 60.0;
                                }
                            },
                        }
                    }
                }
            }

            // Edge min opacity (displayed as percent)
            {
                let min_pct = (params.edge_min_opacity * 100.0).round() as i32;
                let mut sim_inner = sim;
                rsx! {
                    div {
                        class: "mb-2",
                        div {
                            class: "flex justify-between mb-0.5",
                            span { "Edge Min Opacity" }
                            span { class: "text-gray-500", "{min_pct}%" }
                        }
                        input {
                            r#type: "range",
                            class: "w-full h-1 accent-blue-500",
                            min: "0",
                            max: "100",
                            step: "1",
                            value: "{min_pct}",
                            oninput: move |evt| {
                                if let Ok(v) = evt.value().parse::<f64>() {
                                    sim_inner.write().params.edge_min_opacity = (v / 100.0).clamp(0.0, 1.0);
                                }
                            },
                        }
                    }
                }
            }

            // Panel font scale
            {
                let pct = (font_scale * 100.0).round() as i32;
                rsx! {
                    div {
                        class: "mb-2",
                        div {
                            class: "flex justify-between mb-0.5",
                            span { "Panel Font" }
                            span { class: "text-gray-500", "{pct}%" }
                        }
                        input {
                            r#type: "range",
                            class: "w-full h-1 accent-blue-500",
                            min: "50",
                            max: "200",
                            step: "5",
                            value: "{pct}",
                            oninput: move |evt| {
                                if let Ok(v) = evt.value().parse::<f64>() {
                                    ui.write().agent_panel_font_scale = (v / 100.0).clamp(0.5, 2.0);
                                }
                            },
                        }
                    }
                }
            }

            // Streaming preview (typewriter)
            div {
                class: "mt-3 pt-3 border-t border-gray-700",
                div {
                    class: "flex items-center justify-between mb-2",
                    label {
                        class: "flex items-center gap-2 cursor-pointer select-none",
                        input {
                            r#type: "checkbox",
                            checked: typewriter_enabled,
                            onchange: move |evt| {
                                ui.write().typewriter_enabled = evt.value() == "true";
                            },
                        }
                        span { "Typewriter streaming" }
                    }
                }

                // Rate slider (gated visually by enabled state but still operable)
                {
                    let rate_pct = typewriter_rate.round() as i32;
                    rsx! {
                        div {
                            class: "mb-2",
                            div {
                                class: "flex justify-between mb-0.5",
                                span { "Typewriter Rate" }
                                span { class: "text-gray-500", "{rate_pct} cps" }
                            }
                            input {
                                r#type: "range",
                                class: "w-full h-1 accent-blue-500",
                                min: "30",
                                max: "1500",
                                step: "10",
                                value: "{rate_pct}",
                                oninput: move |evt| {
                                    if let Ok(v) = evt.value().parse::<f64>() {
                                        ui.write().typewriter_rate_cps = v.clamp(30.0, 1500.0);
                                    }
                                },
                            }
                        }
                    }
                }

                // Drain speedup (post-stream_end multiplier)
                {
                    let drain_tenths = (typewriter_drain * 10.0).round() as i32;
                    let drain_display = format!("{:.1}x", typewriter_drain);
                    rsx! {
                        div {
                            class: "mb-2",
                            div {
                                class: "flex justify-between mb-0.5",
                                span { "Drain Speedup" }
                                span { class: "text-gray-500", "{drain_display}" }
                            }
                            input {
                                r#type: "range",
                                class: "w-full h-1 accent-blue-500",
                                min: "10",
                                max: "100",
                                step: "5",
                                value: "{drain_tenths}",
                                oninput: move |evt| {
                                    if let Ok(v) = evt.value().parse::<f64>() {
                                        ui.write().typewriter_drain_multiplier = (v / 10.0).clamp(1.0, 10.0);
                                    }
                                },
                            }
                        }
                    }
                }
            }

            // Auth section
            div {
                class: "mt-4 pt-3 border-t border-gray-700 flex items-center justify-between",
                div {
                    class: "text-gray-400",
                    if let Some(name) = logged_in_as {
                        "Logged in as @{name}"
                    } else {
                        "Not logged in"
                    }
                }
                button {
                    class: "px-2 py-0.5 bg-red-700 hover:bg-red-600 rounded text-white text-xs",
                    onclick: move |_| {
                        wasm_bindgen_futures::spawn_local(async move {
                            // Best-effort: clear local state regardless of network outcome.
                            let _ = api::logout().await;
                            let mut cu = current_user.write();
                            cu.user = None;
                            cu.error = None;
                        });
                    },
                    "Logout"
                }
            }
        }
        }
    }
}

#[component]
fn ParamSlider(label: String, value: f64, min: f64, max: f64, field: String) -> Element {
    let mut sim = use_context::<Signal<SimState>>();
    let step = (max - min) / 200.0;
    let display_val = format!("{value:.3}");

    rsx! {
        div {
            class: "mb-2",
            div {
                class: "flex justify-between mb-0.5",
                span { "{label}" }
                span { class: "text-gray-500", "{display_val}" }
            }
            input {
                r#type: "range",
                class: "w-full h-1 accent-blue-500",
                min: "{min}",
                max: "{max}",
                step: "{step}",
                value: "{value}",
                oninput: move |evt| {
                    if let Ok(v) = evt.value().parse::<f64>() {
                        let mut s = sim.write();
                        match field.as_str() {
                            "repulsion_strength" => s.params.repulsion_strength = v,
                            "spring_stiffness" => s.params.spring_stiffness = v,
                            "spring_rest_length" => s.params.spring_rest_length = v,
                            "damping" => s.params.damping = v,
                            "workstream_attraction" => s.params.workstream_attraction = v,

                            "max_velocity" => s.params.max_velocity = v,
                            "equilibrium_threshold" => s.params.equilibrium_threshold = v,
                            _ => {}
                        }
                        s.running = true;
                    }
                },
            }
        }
    }
}
