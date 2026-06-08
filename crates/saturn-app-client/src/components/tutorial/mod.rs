//! First-run tutorial engine. Renders the current step from the declarative
//! `script::STEPS` as a `Spotlight`, dispatches its actions, auto-launches on
//! login, and drives auto-advance (condition watch + fallback timer).
//!
//! Everything user-facing — copy, prompts, chips, ordering, anchors, timings —
//! lives in `script.rs`. This file is the generic machinery and shouldn't need
//! editing to change the flow.

mod advance;
mod goal_picker;
pub mod script;

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use dioxus::prelude::*;
use wasm_bindgen::prelude::*;
use wasm_bindgen::JsCast;

use crate::components::shell::spotlight::{Spotlight, SpotlightAction, SpotlightKind};
use crate::models::{CurrentUserState, GraphState, ToastKind, ToastState, TutorialState, UiState};
use goal_picker::{GoalPicker, SpawnRequest};
use script::{ActionKind, Advance, Body, Placement, StepAction, STEPS};

#[component]
pub fn TutorialOverlay() -> Element {
    let current_user = use_context::<Signal<CurrentUserState>>();
    let graph = use_context::<Signal<GraphState>>();
    let mut tutorial = use_context::<Signal<TutorialState>>();
    let ui = use_context::<Signal<UiState>>();
    let toasts = use_context::<Signal<ToastState>>();
    // Guards against a double-spawn during the create_agent round-trip.
    let spawning = use_signal(|| false);

    // Auto-launch once /me has resolved to a logged-in user and the gate is open.
    use_effect(move || {
        let ready = {
            let cu = current_user.read();
            cu.user.is_some() && cu.bootstrap_complete
        };
        let pending = {
            let t = tutorial.read();
            ready && !t.completed && !t.launched
        };
        if pending {
            tutorial.write().launch();
        }
    });

    // Condition watch — re-runs when the graph changes; advances an `Auto` step
    // the moment its condition is met. Reads the step's `when` fresh each time.
    use_effect(move || {
        let (active, idx) = {
            let t = tutorial.read();
            (t.launched && !t.completed, t.step_index)
        };
        if !active {
            return;
        }
        let when = match STEPS.get(idx).map(|s| &s.advance) {
            Some(Advance::Auto { when, .. }) => Some(*when),
            _ => None,
        };
        if let Some(when) = when {
            if advance::is_satisfied(when, &graph.read()) {
                tutorial.write().next();
            }
        }
    });

    // Graduation watch — on a `GraduateOnCreate` step, the moment the user arms
    // agent creation (clicks the canvas +, flipping `creating_node` to Some) we
    // finish the tutorial and hand them to the native placement flow, with a
    // one-time toast for the part the canvas tooltip doesn't cover (name +
    // Enter). Reliable user-action trigger, not a swarm-timing guess.
    use_effect(move || {
        let (active, idx) = {
            let t = tutorial.read();
            (t.launched && !t.completed, t.step_index)
        };
        if !active {
            return;
        }
        let graduates = matches!(
            STEPS.get(idx).map(|s| &s.advance),
            Some(Advance::GraduateOnCreate(_))
        );
        if graduates && ui.read().creating_node.is_some() {
            let mut toasts = toasts;
            toasts.write().push(
                ToastKind::Info,
                "Drop it anywhere, then name it and hit Enter to spawn.".to_string(),
            );
            tutorial.write().complete();
        }
    });

    // Fallback timer — re-armed whenever the step changes so an `Auto` step can
    // never stall. Cancels the prior timeout each run; cleaned up on unmount.
    let timeout_id = use_hook(|| Rc::new(Cell::new(0i32)));
    let timer_cb = use_hook(|| Rc::new(RefCell::new(None::<Closure<dyn FnMut()>>)));
    use_drop({
        let timeout_id = timeout_id.clone();
        let timer_cb = timer_cb.clone();
        move || {
            if let Some(w) = web_sys::window() {
                w.clear_timeout_with_handle(timeout_id.get());
            }
            *timer_cb.borrow_mut() = None;
        }
    });
    use_effect({
        let timeout_id = timeout_id.clone();
        let timer_cb = timer_cb.clone();
        move || {
            let (active, idx) = {
                let t = tutorial.read();
                (t.launched && !t.completed, t.step_index)
            };
            // Cancel whatever was armed for the previous step, always.
            if let Some(w) = web_sys::window() {
                w.clear_timeout_with_handle(timeout_id.get());
            }
            *timer_cb.borrow_mut() = None;
            if !active {
                return;
            }

            let fallback = match STEPS.get(idx).map(|s| &s.advance) {
                Some(Advance::Auto { fallback_ms, .. }) => Some(*fallback_ms),
                _ => None,
            };
            if let Some(ms) = fallback {
                let cb = Closure::<dyn FnMut()>::new(move || {
                    // Only advance if the user is still parked on this step.
                    let still_here = tutorial.try_read().map(|t| t.step_index) == Ok(idx);
                    if still_here {
                        if let Ok(mut t) = tutorial.try_write() {
                            t.next();
                        }
                    }
                });
                if let Some(w) = web_sys::window() {
                    if let Ok(id) = w.set_timeout_with_callback_and_timeout_and_arguments_0(
                        cb.as_ref().unchecked_ref(),
                        ms as i32,
                    ) {
                        timeout_id.set(id);
                    }
                }
                *timer_cb.borrow_mut() = Some(cb);
            }
        }
    });

    // Render gate.
    let (launched, completed, idx) = {
        let t = tutorial.read();
        (t.launched, t.completed, t.step_index)
    };
    if !launched || completed {
        return rsx! {};
    }
    let Some(step) = STEPS.get(idx) else {
        // Past the last step (shouldn't happen via normal flow — step 6 ends on
        // Complete). Render nothing; never write a signal during render.
        return rsx! {};
    };

    let kind = match &step.placement {
        Placement::Center => SpotlightKind::Modal,
        Placement::Corner { corner } => SpotlightKind::Corner { corner: *corner },
        Placement::Anchored {
            target,
            anchor,
            pad,
        } => SpotlightKind::Anchored {
            target_dom_id: target.to_string(),
            anchor: *anchor,
            pad: *pad,
        },
    };

    let on_dismiss = Callback::new(move |_| tutorial.write().complete());

    let actions: Vec<SpotlightAction> = match &step.advance {
        Advance::Manual(acts) | Advance::GraduateOnCreate(acts) => {
            acts.iter().map(|a| make_action(a, tutorial)).collect()
        }
        Advance::Auto {
            action: Some(a), ..
        } => vec![make_action(a, tutorial)],
        Advance::Auto { action: None, .. } | Advance::Spawn => vec![],
    };

    let body = match &step.body {
        Body::Text(copy) => rsx! {
            div { style: "white-space: pre-line;", "{copy}" }
        },
        Body::GoalPicker { chips } => {
            let chip_vec: Vec<(String, String)> = chips
                .iter()
                .map(|c| (c.title.to_string(), c.prompt.to_string()))
                .collect();
            // Real spawn: optionally pin the picked model across all tiers, create
            // the orchestrator with the debate directive, deliver the
            // (possibly-edited) prompt, then advance — selecting the node +
            // opening its panel so step 5 has something to anchor to.
            //
            // `model` is Some(alias) when the gate just had the user pick one;
            // None when a key already existed and we keep the default tier.
            let on_spawn = Callback::new(move |req: SpawnRequest| {
                let SpawnRequest {
                    prompt: prompt_text,
                    model,
                } = req;
                let mut spawning = spawning;
                if spawning() {
                    return;
                }
                spawning.set(true);
                // Titles are globally unique among active agents, so a replay
                // (old orchestrator still alive) can't reuse "Tutorial
                // orchestrator". Pick the first free variant from the live graph.
                let title = unique_orchestrator_title(&graph.read());
                wasm_bindgen_futures::spawn_local(async move {
                    let mut tutorial = tutorial;
                    let mut ui = ui;
                    let mut toasts = toasts;
                    let mut spawning = spawning;
                    // Pin every tier to the picked model FIRST, so by the time
                    // the orchestrator runs its turn and `spawn_agent`s the
                    // sub-agents (each at the default tier), they all resolve to
                    // a model backed by the key the user just entered. Best-effort
                    // — a hiccup here shouldn't block the spawn (the orchestrator
                    // still gets `model` directly below).
                    if let Some(ref m) = model {
                        let m = m.as_str();
                        if let Err(e) =
                            crate::net::api::set_tier_models(Some(m), Some(m), Some(m)).await
                        {
                            crate::helpers::errors::report_api_error(&mut toasts, "Set model", e);
                        }
                    }
                    match crate::net::api::create_agent(
                        &title,
                        Some(script::ORCHESTRATOR_SYSTEM_PROMPT),
                        model.as_deref(),
                        None,
                    )
                    .await
                    {
                        Ok(resp) => {
                            let oid = resp.id;
                            // Priority, not plain inbox: a freshly-spawned agent
                            // with no active turn won't process an inbox message
                            // until something dispatches it. Priority signals the
                            // interrupt channel so it runs the prompt immediately
                            // (same default as the chat composer).
                            match crate::net::api::send_priority_message(
                                &oid,
                                &prompt_text,
                                &[],
                                None,
                            )
                            .await
                            {
                                Ok(()) => {
                                    tutorial.write().next();
                                    let mut u = ui.write();
                                    u.selected_node = Some(oid);
                                    u.agent_panel_open = true;
                                }
                                Err(e) => crate::helpers::errors::report_api_error(
                                    &mut toasts,
                                    "Send prompt",
                                    e,
                                ),
                            }
                        }
                        Err(e) => {
                            crate::helpers::errors::report_api_error(&mut toasts, "Spawn agent", e)
                        }
                    }
                    let _ = spawning.try_write().map(|mut s| *s = false);
                });
            });
            let on_skip = Callback::new(move |_| tutorial.write().complete());
            rsx! {
                GoalPicker { chips: chip_vec, on_spawn, on_skip }
            }
        }
    };

    rsx! {
        Spotlight {
            kind,
            backdrop: step.backdrop,
            dismiss: step.dismiss,
            on_dismiss,
            actions,
            {body}
        }
    }
}

/// First "Tutorial orchestrator[ N]" title not currently held by an active
/// node. Terminated agents free their title (the uniqueness index is on active
/// agents), so they're correctly ignored — the graph only carries active nodes.
fn unique_orchestrator_title(graph: &GraphState) -> String {
    let base = "Tutorial orchestrator";
    let taken = |t: &str| graph.nodes.values().any(|n| n.title == t);
    if !taken(base) {
        return base.to_string();
    }
    let mut i = 2;
    loop {
        let candidate = format!("{base} {i}");
        if !taken(&candidate) {
            return candidate;
        }
        i += 1;
    }
}

/// Map a script `StepAction` onto a `SpotlightAction` with its dispatch wired.
fn make_action(a: &'static StepAction, tutorial: Signal<TutorialState>) -> SpotlightAction {
    let kind = a.kind;
    SpotlightAction {
        label: a.label,
        style: a.style,
        disabled: false,
        on_click: Callback::new(move |_| dispatch(kind, tutorial)),
    }
}

fn dispatch(kind: ActionKind, mut tutorial: Signal<TutorialState>) {
    match kind {
        ActionKind::Next => tutorial.write().next(),
        ActionKind::Complete => tutorial.write().complete(),
        ActionKind::Url(url) => {
            if let Some(w) = web_sys::window() {
                let _ = w.open_with_url(url);
            }
        }
    }
}
