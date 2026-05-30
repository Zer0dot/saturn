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
use crate::models::{CurrentUserState, GraphState, ToastState, TutorialState, UiState};
use goal_picker::GoalPicker;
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
        let (active, idx, oid) = {
            let t = tutorial.read();
            (
                t.launched && !t.completed,
                t.step_index,
                t.orchestrator_id.clone(),
            )
        };
        if !active {
            return;
        }
        let when = match STEPS.get(idx).map(|s| &s.advance) {
            Some(Advance::Auto { when, .. }) => Some(*when),
            _ => None,
        };
        if let Some(when) = when {
            if advance::is_satisfied(when, &graph.read(), oid.as_deref()) {
                tutorial.write().next();
            }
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
        Advance::Manual(acts) => acts.iter().map(|a| make_action(a, tutorial)).collect(),
        Advance::Auto {
            action: Some(a), ..
        } => vec![make_action(a, tutorial)],
        Advance::Auto { action: None, .. } | Advance::Spawn => vec![],
    };

    let body = match &step.body {
        Body::Text(copy) => rsx! {
            div { style: "white-space: pre-line;", "{copy}" }
        },
        Body::GoalPicker { prompt, chips } => {
            let prefill = prompt.to_string();
            let chip_vec: Vec<String> = chips.iter().map(|c| c.to_string()).collect();
            // Real spawn: create the orchestrator with the debate directive,
            // deliver the (possibly-edited) prompt, then advance — selecting the
            // node + opening its panel so step 5 has something to anchor to.
            let on_spawn = Callback::new(move |prompt_text: String| {
                let mut spawning = spawning;
                if spawning() {
                    return;
                }
                spawning.set(true);
                wasm_bindgen_futures::spawn_local(async move {
                    let mut tutorial = tutorial;
                    let mut ui = ui;
                    let mut toasts = toasts;
                    let mut spawning = spawning;
                    match crate::net::api::create_agent(
                        "Tutorial orchestrator",
                        Some(script::ORCHESTRATOR_SYSTEM_PROMPT),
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
                                    {
                                        let mut t = tutorial.write();
                                        t.orchestrator_id = Some(oid.clone());
                                        t.next();
                                    }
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
            rsx! {
                GoalPicker { prompt: prefill, chips: chip_vec, on_spawn }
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
