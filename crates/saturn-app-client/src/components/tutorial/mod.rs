//! First-run tutorial engine. Renders the current step from the declarative
//! `script::STEPS` as a `Spotlight`, dispatches its actions, auto-launches on
//! login, and drives auto-advance (node-count watch + fallback timer).
//!
//! Everything user-facing — copy, prompts, chips, ordering, anchors, timings —
//! lives in `script.rs`; changing the flow shouldn't need edits here.

mod goal_picker;
pub mod script;

use std::cell::RefCell;
use std::rc::Rc;

use dioxus::prelude::*;
use gloo_timers::callback::Timeout;

use crate::components::shell::spotlight::{Spotlight, SpotlightAction};
use crate::helpers::errors::report_api_error;
use crate::helpers::hooks::set_if_mounted;
use crate::models::{
    CurrentUserState, GraphState, TierName, ToastKind, ToastState, TutorialState, UiState,
};
use crate::net::api;
use goal_picker::{GoalPicker, SpawnRequest};
use script::{ActionKind, Advance, Body, StepAction, STEPS};

#[component]
pub fn TutorialOverlay() -> Element {
    let current_user = use_context::<Signal<CurrentUserState>>();
    let graph = use_context::<Signal<GraphState>>();
    let mut tutorial = use_context::<Signal<TutorialState>>();
    let mut ui = use_context::<Signal<UiState>>();
    let mut toasts = use_context::<Signal<ToastState>>();
    // Guards against a double-spawn during the create_agent round-trip.
    let mut spawning = use_signal(|| false);

    // Auto-launch once /me resolves to a logged-in user and the gate is open.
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

    // Index of the live step; None while the tutorial is closed.
    let active = use_memo(move || {
        let t = tutorial.read();
        (t.launched && !t.completed).then_some(t.step_index)
    });
    let advance = move || active().and_then(|idx| STEPS.get(idx)).map(|s| &s.advance);

    // Re-runs on graph change; advances an Auto step once its team assembled.
    use_effect(move || {
        if let Some(auto @ Advance::Auto { .. }) = advance() {
            if auto.auto_due(graph.read().nodes.len()) {
                tutorial.write().next();
            }
        }
    });

    // Graduation: arming creation completes the tutorial and hands off to
    // native placement; the toast covers name + Enter.
    use_effect(move || {
        let graduates = matches!(advance(), Some(Advance::GraduateOnCreate(_)));
        if graduates && ui.read().creating_node.is_some() {
            toasts.write().push(
                ToastKind::Info,
                "Drop it anywhere, then name it and hit Enter to spawn.".to_string(),
            );
            tutorial.write().complete();
        }
    });

    // Fallback timer, re-armed per step so Auto never stalls; dropping cancels.
    let timer = use_hook(|| Rc::new(RefCell::new(None::<Timeout>)));
    use_effect({
        let timer = timer.clone();
        move || {
            let fallback = active().and_then(|idx| match STEPS.get(idx).map(|s| &s.advance) {
                Some(Advance::Auto { fallback_ms, .. }) => Some((idx, *fallback_ms)),
                _ => None,
            });
            *timer.borrow_mut() = fallback.map(|(idx, ms)| {
                Timeout::new(ms, move || {
                    // Only advance if the user is still parked on this step.
                    if tutorial.try_read().map(|t| t.step_index) == Ok(idx) {
                        if let Ok(mut t) = tutorial.try_write() {
                            t.next();
                        }
                    }
                })
            });
        }
    });
    use_drop(move || {
        timer.borrow_mut().take();
    });

    let Some(step) = active().and_then(|idx| STEPS.get(idx)) else {
        return rsx! {};
    };

    let actions: Vec<SpotlightAction> = match &step.advance {
        Advance::Manual(acts) | Advance::GraduateOnCreate(acts) => {
            acts.iter().map(|a| make_action(a, tutorial)).collect()
        }
        Advance::Auto { .. } | Advance::Spawn => vec![],
    };

    let body = match &step.body {
        Body::Text(copy) => rsx! {
            div { style: "white-space: pre-line;", "{copy}" }
        },
        Body::GoalPicker { chips } => {
            // Selects + opens the new orchestrator's panel, so the next step
            // has something to point at.
            let on_spawn = move |SpawnRequest { prompt, model }: SpawnRequest| {
                if spawning() {
                    return;
                }
                spawning.set(true);
                let title = unique_orchestrator_title(&graph.read());
                wasm_bindgen_futures::spawn_local(async move {
                    let spawned = spawn_orchestrator(&title, &prompt, model.as_deref(), toasts);
                    if let Some(id) = spawned.await {
                        tutorial.write().next();
                        let mut u = ui.write();
                        u.selected_node = Some(id);
                        u.agent_panel_open = true;
                    }
                    set_if_mounted(spawning, false);
                });
            };
            rsx! {
                GoalPicker {
                    chips: *chips,
                    on_spawn,
                    on_skip: move |_| tutorial.write().complete(),
                }
            }
        }
    };

    rsx! {
        Spotlight {
            kind: step.placement.clone(),
            backdrop: step.backdrop,
            dismiss: step.dismiss,
            on_dismiss: Callback::new(move |_| tutorial.write().complete()),
            actions,
            {body}
        }
    }
}

/// Pin every tier to the picked model, create the orchestrator and hand it the
/// goal; the new agent's id on success, every failure toasted.
async fn spawn_orchestrator(
    title: &str,
    prompt: &str,
    model: Option<&str>,
    mut toasts: Signal<ToastState>,
) -> Option<String> {
    // Pinned first so tier-default sub-agents resolve to it; best-effort.
    if let Some(m) = model {
        if let Err(e) = api::set_tier_models(TierName::ALL.map(|tier| (tier, m))).await {
            report_api_error(&mut toasts, "Set model", e);
        }
    }
    let system_prompt = Some(script::ORCHESTRATOR_SYSTEM_PROMPT);
    let id = match api::create_agent(title, system_prompt, model, None, None).await {
        Ok(resp) => resp.id,
        Err(e) => {
            report_api_error(&mut toasts, "Spawn agent", e);
            return None;
        }
    };
    // Priority, not inbox: a fresh agent won't process a plain inbox message
    // until dispatched; priority interrupts it to run now.
    match api::send_priority_message(&id, prompt, &[], None).await {
        Ok(()) => Some(id),
        Err(e) => {
            report_api_error(&mut toasts, "Send prompt", e);
            None
        }
    }
}

/// First "Tutorial orchestrator[ N]" title not held by an active node.
/// Terminated agents free their title — the graph only carries active nodes.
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
fn make_action(a: &'static StepAction, mut tutorial: Signal<TutorialState>) -> SpotlightAction {
    let kind = a.kind;
    SpotlightAction {
        label: a.label,
        style: a.style,
        on_click: Callback::new(move |_| match kind {
            ActionKind::Next => tutorial.write().next(),
            ActionKind::Complete => tutorial.write().complete(),
            ActionKind::Url(url) => {
                if let Some(w) = web_sys::window() {
                    let _ = w.open_with_url(url);
                }
            }
        }),
    }
}
