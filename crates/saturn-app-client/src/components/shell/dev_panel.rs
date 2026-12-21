use dioxus::prelude::*;

use super::ModalBackdrop;
use crate::components::tutorial::script::STEPS as TUTORIAL_STEPS;
use crate::models::{CurrentUserState, SimParams, SimState, TutorialState, UiState};
use crate::net::api;

type SimField = fn(&mut SimParams) -> &mut f64;

/// Label, min, max and the force-sim field each slider edits.
const SIM_SLIDERS: [(&str, f64, f64, SimField); 7] = [
    ("Repulsion", 0.0, 1000.0, |s| &mut s.repulsion_strength),
    ("Spring K", 0.0, 0.2, |s| &mut s.spring_stiffness),
    ("Rest Length", 50.0, 500.0, |s| &mut s.spring_rest_length),
    ("Damping", 0.5, 1.0, |s| &mut s.damping),
    ("WS Attraction", 0.0, 0.1, |s| &mut s.workstream_attraction),
    ("Max Velocity", 1.0, 20.0, |s| &mut s.max_velocity),
    ("Sleep Velocity", 0.001, 1.0, |s| {
        &mut s.equilibrium_threshold
    }),
];

#[component]
pub fn DevPanel() -> Element {
    let mut sim = use_context::<Signal<SimState>>();
    let mut current_user = use_context::<Signal<CurrentUserState>>();
    let mut ui = use_context::<Signal<UiState>>();
    let mut tutorial = use_context::<Signal<TutorialState>>();
    let tut_step = tutorial.read().step_index;
    let tut_total = TUTORIAL_STEPS.len();
    let (mut params, is_running) = {
        let s = sim.read();
        (s.params.clone(), s.running)
    };
    let ui_r = ui.read();
    let font_scale = ui_r.agent_panel_font_scale;
    let typewriter_enabled = ui_r.typewriter_enabled;
    let typewriter_rate = ui_r.typewriter_rate_cps;
    let typewriter_drain = ui_r.typewriter_drain_multiplier;
    drop(ui_r);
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

    let sim_sliders =
        SIM_SLIDERS.map(|(label, min, max, field)| (label, *field(&mut params), min, max, field));
    let batch = params.history_batch_size;
    let fade_mins = format!("{:.0}", params.edge_fade_duration_secs / 60.0);
    let min_pct = (params.edge_min_opacity * 100.0).round() as i32;
    let font_pct = (font_scale * 100.0).round() as i32;
    let rate_cps = typewriter_rate.round() as i32;
    let drain_tenths = (typewriter_drain * 10.0).round() as i32;

    rsx! {
        // Transparent catcher: click-out + Esc dismiss without dimming the canvas.
        ModalBackdrop {
            backdrop_class: "fixed inset-0 z-50".to_string(),
            on_close: move |_| ui.write().dev_panel_open = false,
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

            div {
                class: "flex items-center justify-between mb-3 pb-3 border-b border-gray-800",
                div {
                    class: "flex items-center gap-2",
                    span { "Tutorial: " }
                    span { class: "text-cream font-mono", "{tut_step + 1}/{tut_total}" }
                }
                div {
                    class: "flex items-center gap-1",
                    for (glyph, forward) in [("\u{25c0}", false), ("\u{25b6}", true)] {
                        button {
                            class: "px-1.5 py-0.5 rounded border border-gray-700 hover:border-gold text-cream",
                            onclick: move |_| {
                                let mut t = tutorial.write();
                                t.launched = true;
                                t.completed = false;
                                let max = TUTORIAL_STEPS.len().saturating_sub(1);
                                let next = if forward {
                                    (t.step_index < max).then(|| t.step_index + 1)
                                } else {
                                    t.step_index.checked_sub(1)
                                };
                                if let Some(i) = next {
                                    t.go_to(i);
                                }
                            },
                            "{glyph}"
                        }
                    }
                    button {
                        class: "px-2 py-0.5 rounded text-bg bg-gold hover:bg-amber font-medium",
                        onclick: move |_| tutorial.write().replay(),
                        "Replay"
                    }
                }
            }

            for (label, value, min, max, field) in sim_sliders {
                Slider {
                    key: "{label}",
                    label,
                    display: format!("{value:.3}"),
                    value: value.to_string(),
                    min,
                    max,
                    step: (max - min) / 200.0,
                    on_input: move |v: f64| {
                        let mut s = sim.write();
                        *field(&mut s.params) = v;
                        s.running = true;
                    },
                }
            }
            Slider {
                label: "History Batch",
                display: batch.to_string(),
                value: batch.to_string(),
                min: 10.0,
                max: 50.0,
                step: 10.0,
                on_input: move |v: f64| sim.write().params.history_batch_size = v as u32,
            }
            Slider {
                label: "Edge Fade",
                display: format!("{fade_mins} min"),
                value: fade_mins.clone(),
                min: 1.0,
                max: 120.0,
                step: 1.0,
                on_input: move |v: f64| sim.write().params.edge_fade_duration_secs = v * 60.0,
            }
            Slider {
                label: "Edge Min Opacity",
                display: format!("{min_pct}%"),
                value: min_pct.to_string(),
                min: 0.0,
                max: 100.0,
                step: 1.0,
                on_input: move |v: f64| {
                    sim.write().params.edge_min_opacity = (v / 100.0).clamp(0.0, 1.0);
                },
            }
            Slider {
                label: "Panel Font",
                display: format!("{font_pct}%"),
                value: font_pct.to_string(),
                min: 50.0,
                max: 200.0,
                step: 5.0,
                on_input: move |v: f64| ui.write().agent_panel_font_scale = (v / 100.0).clamp(0.5, 2.0),
            }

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
                Slider {
                    label: "Typewriter Rate",
                    display: format!("{rate_cps} cps"),
                    value: rate_cps.to_string(),
                    min: 30.0,
                    max: 1500.0,
                    step: 10.0,
                    on_input: move |v: f64| ui.write().typewriter_rate_cps = v.clamp(30.0, 1500.0),
                }
                Slider {
                    label: "Drain Speedup",
                    display: format!("{typewriter_drain:.1}x"),
                    value: drain_tenths.to_string(),
                    min: 10.0,
                    max: 100.0,
                    step: 5.0,
                    on_input: move |v: f64| {
                        ui.write().typewriter_drain_multiplier = (v / 10.0).clamp(1.0, 10.0);
                    },
                }
            }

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
fn Slider(
    label: &'static str,
    display: String,
    value: String,
    min: f64,
    max: f64,
    step: f64,
    on_input: EventHandler<f64>,
) -> Element {
    rsx! {
        div {
            class: "mb-2",
            div {
                class: "flex justify-between mb-0.5",
                span { "{label}" }
                span { class: "text-gray-500", "{display}" }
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
                        on_input.call(v);
                    }
                },
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_sim_slider_edits_only_its_labelled_field() {
        type Read = fn(&SimParams) -> f64;
        let read: [(&str, Read); 7] = [
            ("Repulsion", |p| p.repulsion_strength),
            ("Spring K", |p| p.spring_stiffness),
            ("Rest Length", |p| p.spring_rest_length),
            ("Damping", |p| p.damping),
            ("WS Attraction", |p| p.workstream_attraction),
            ("Max Velocity", |p| p.max_velocity),
            ("Sleep Velocity", |p| p.equilibrium_threshold),
        ];
        for ((label, _, _, field), (expected, get)) in SIM_SLIDERS.into_iter().zip(read) {
            assert_eq!(label, expected);
            let mut p = SimParams::default();
            *field(&mut p) = -7.0;
            assert_eq!(get(&p), -7.0, "{label}");
            *field(&mut p) = *field(&mut SimParams::default());
            assert_eq!(p, SimParams::default(), "{label} wrote another field");
        }
    }
}
