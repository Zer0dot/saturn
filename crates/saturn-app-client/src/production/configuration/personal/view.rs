use dioxus::prelude::*;
use saturn_app_client::ui::{ActionButton, ButtonTone};
use wasm_bindgen::JsCast;

use super::{model_id, Controller, Scout, CAP, IMPORT, NAME, PAUSE, SKILL, TOOL};
use crate::{
    helpers::format::{connection_status_label, last_event_label},
    models::{ConnectionState, GraphState},
};

pub(super) fn account(mut controller: Controller) -> Element {
    let state = controller.state.read().clone();
    let user = controller.user.read().user.clone();
    let save = controller.clone();
    let enter_save = controller.clone();
    let sign_out = controller.on_sign_out;
    let signing_out = controller.signing_out;
    rsx! {
        section { class: "settings-section", id: "settings-display-name",
            h3 { "Display name" }
            p { class: "ui-secondary", "What other users and agents on this canvas see." }
            label { r#for: "production-display-name", "Display name" }
            input { id: "production-display-name", class: "settings-input", maxlength: "64", autocomplete: "off", value: state.name.clone(), disabled: state.pending.contains(NAME),
                oninput: move |event| { if controller.live() { controller.state.write().name = event.value(); } },
                onkeydown: move |event| { if event.key() == Key::Enter { event.prevent_default(); enter_save.clone().save_name(); } } }
            div { class: "ui-actions",
                ActionButton { label: "Save display name", busy: state.pending.contains(NAME), disabled: state.name == state.saved_name,
                    onclick: move |_| save.clone().save_name() }
            }
            if let Some(error) = state.errors.get(NAME) { p { class: "ui-error", role: "alert", "{error}" } }
        }
        section { class: "settings-section", id: "settings-identity",
            h3 { "Identity" }
            if let Some(user) = user {
                p { "User ID: {user.id}" }
                p { "Timezone: {user.timezone.as_deref().unwrap_or(\"Browser timezone (not synced yet)\")}" }
            }
        }
        section { class: "settings-section", id: "settings-sign-out",
            h3 { "Current session" }
            ActionButton { label: "Sign out", busy: signing_out, onclick: move |_| sign_out.call(()) }
        }
        if let Some(notice) = state.notice { p { role: "status", "{notice}" } }
    }
}

pub(super) fn runtime(mut controller: Controller) -> Element {
    let state = controller.state.read().clone();
    let dispatcher = controller.dispatcher.read().clone();
    let save = controller.clone();
    let reset = controller.clone();
    let toggle = controller.clone();
    let refresh = controller.clone();
    let import = controller.clone();
    let import_confirm = controller.clone();
    let cap_pending = state.pending.contains(CAP);
    let scout_controller = controller.clone();
    let models = consume_context::<Signal<crate::models::ModelsState>>();
    let registry = models.read();
    let tiers = [
        ("cheap", "Cheap tier"),
        ("normal", "Normal tier"),
        ("powerful", "Powerful tier"),
    ];
    let api_base = crate::net::api::BASE_URL;
    rsx! {
        section { class: "settings-section", id: "settings-execution",
            h3 { "Execution" }
            p { class: "ui-secondary", "Pause affects dispatch, not an agent already running. The cap applies on the next dispatcher tick." }
            p { role: "status", if dispatcher.paused { "Dispatcher paused" } else { "Dispatcher running" } }
            ActionButton { label: if dispatcher.paused { "Resume dispatcher" } else { "Pause dispatcher" }, busy: state.pending.contains(PAUSE), disabled: state.unknown.contains(PAUSE),
                onclick: move |_| toggle.clone().toggle_dispatcher() }
            label { r#for: "production-concurrency-cap", "Concurrency cap" }
            input { id: "production-concurrency-cap", class: "settings-input", r#type: "number", min: "1", step: "1", value: state.cap_input.clone(), disabled: cap_pending || state.cap.is_none(),
                oninput: move |event| { if controller.live() { controller.state.write().cap_input = event.value(); } } }
            if let Some(cap) = &state.cap { p { class: "ui-secondary", "Configuration default: {cap.config_default}" } }
            div { class: "ui-actions",
                ActionButton { label: "Save concurrency cap", busy: cap_pending, disabled: state.cap.is_none() || state.unknown.contains(CAP), onclick: move |_| save.clone().save_cap(false) }
                ActionButton { label: "Reset concurrency cap", disabled: cap_pending || state.cap.is_none() || state.unknown.contains(CAP), onclick: move |_| reset.clone().save_cap(true) }
                ActionButton { label: "Refresh runtime", disabled: state.loading || cap_pending || state.pending.contains(PAUSE), onclick: move |_| refresh.clone().load() }
            }
            for id in [CAP, PAUSE] {
                if let Some(error) = state.errors.get(id) { p { class: "ui-error", role: "alert", "{error}" } }
            }
        }
        section { class: "settings-section", id: "settings-scout-models",
            h3 { "Scout models" }
            if let Some(error) = &state.scout_error { p { class: "ui-error", role: "alert", "{error}" } }
            for kind in Scout::ALL {
                {
                    let id = model_id(kind);
                    let mut edit = scout_controller.clone();
                    let save = scout_controller.clone();
                    let pending = state.pending.contains(id);
                    let value = state.model_inputs[kind].as_deref().unwrap_or_default();
                    let is_tier = |id: &str| tiers.iter().any(|(tier, _)| *tier == id);
                    let unknown = !value.is_empty() && !is_tier(value) && !registry.models.iter().any(|m| m.dispatchable && m.id == value);
                    rsx! {
                        label { r#for: id, "{kind.label()}" }
                        select { id, class: "ui-select", value, disabled: pending || state.scouts.is_none(),
                            onchange: move |event| {
                                if edit.live() {
                                    let value = event.value();
                                    edit.state.write().model_inputs[kind] = (!value.is_empty()).then_some(value);
                                }
                            },
                            option { value: "", selected: value.is_empty(), "Identical to chat" }
                            if unknown { option { value, selected: true, disabled: true, "{value} · current override" } }
                            optgroup { label: "Tiers",
                                for (tier, label) in tiers { option { value: tier, selected: value == tier, "{label}" } }
                            }
                            optgroup { label: "Models",
                                for model in registry.models.iter().filter(|m| m.dispatchable && m.id != "@chat" && !is_tier(&m.id)) {
                                    option { value: model.id.clone(), selected: value == model.id, "{model.picker_label()}" }
                                }
                            }
                        }
                        ActionButton { label: format!("Save {} model", kind.label()), busy: pending,
                            disabled: state.scouts.is_none() || state.unknown.contains(id) || state.scout_models[kind] == state.model_inputs[kind],
                            onclick: move |_| save.clone().save_scout_model(kind) }
                        if let Some(error) = state.errors.get(id) { p { class: "ui-error", role: "alert", "{error}" } }
                    }
                }
            }
        }
        section { class: "settings-section", id: "settings-scouts",
            h3 { "Scout review intervals" }
            p { class: "ui-secondary", "Completed turns per agent between reviews. At least one turn must use a tool. Set 0 to disable." }
            for (id, label, value, skill) in [(SKILL, "Skill Scout", state.skill_input.clone(), true), (TOOL, "Tool Scout", state.tool_input.clone(), false)] {
                {
                    let mut edit = scout_controller.clone();
                    let save = scout_controller.clone();
                    let pending = state.pending.contains(id);
                    let disabled = state.scouts.is_none() || skill && state.scouts.is_some_and(|s| !s.skill_enabled);
                    rsx! {
                        label { r#for: id, "{label} turns" }
                        input { id, class: "settings-input", r#type: "number", min: "0", step: "1", value, disabled: pending || disabled,
                            oninput: move |event| { if edit.live() { let mut state = edit.state.write(); if skill {state.skill_input = event.value()} else {state.tool_input = event.value()} } } }
                        ActionButton { label: format!("Save {label} turns"), busy: pending, disabled: disabled || state.unknown.contains(id), onclick: move |_| save.clone().save_scout(skill) }
                        if skill && state.scouts.is_some_and(|s| !s.skill_enabled) { p { class: "ui-secondary", "Skill Scout is disabled in runtime configuration." } }
                        if let Some(error) = state.errors.get(id) { p { class: "ui-error", role: "alert", "{error}" } }
                    }
                }
            }
        }
        section { class: "settings-section", id: "settings-backup",
            h3 { "Canvas backup" }
            p { class: "ui-secondary", "Exports contain agents, history, integrations and saved API keys. Keep them private. GitHub and webhook tokens are stripped; reconnect after import." }
            p { class: "ui-error", "Import replaces the whole canvas and restarts Saturn. This cannot be undone." }
            div { class: "ui-actions",
                a { class: "ui-button", href: "{api_base}/canvas/export", download: "saturn-canvas.tar.gz", "Export canvas" }
                ActionButton { label: "Import canvas", tone: ButtonTone::Danger, busy: state.pending.contains(IMPORT), onclick: move |_| {
                    if !import.live() { return; }
                    if let Some(input) = backup_input() { input.click(); }
                } }
            }
            input { id: "production-canvas-import", class: "settings-sr-only", r#type: "file", accept: ".gz,.tgz,application/gzip,application/x-gzip", tabindex: "-1",
                onchange: move |_| {
                    let Some(input) = backup_input() else { return; };
                    let file = input.files().and_then(|files| files.get(0)); input.set_value("");
                    if !import_confirm.live() { return; }
                    let confirmed = web_sys::window().and_then(|window| window.confirm_with_message("Import this canvas? This REPLACES all current agents, messages, integrations and history, then restarts Saturn. This cannot be undone.").ok()).unwrap_or(false);
                    if confirmed { if let Some(file) = file { import_confirm.clone().import(file); } }
                }
            }
            if let Some(error) = state.errors.get(IMPORT) { p { class: "ui-error", role: "alert", "{error}" } }
        }
        Diagnostics { stats: state.stats.clone() }
        if let Some(notice) = state.notice { p { role: "status", "{notice}" } }
    }
}

fn backup_input() -> Option<web_sys::HtmlInputElement> {
    web_sys::window()?
        .document()?
        .get_element_by_id("production-canvas-import")?
        .dyn_into()
        .ok()
}

#[component]
fn Diagnostics(stats: Option<crate::net::api::CanvasRtkSavings>) -> Element {
    let connection = use_context::<Signal<ConnectionState>>();
    let graph = use_context::<Signal<GraphState>>();
    let state = connection.read();
    let status = connection_status_label(state.sse_connected, state.reconnecting);
    let last = last_event_label(state.last_event_at);
    rsx! {
        section { class: "settings-section", id: "settings-diagnostics",
            h3 { "Live updates" }
            p { "{status} · last event {last}" }
            if state.reconnecting { p { "Reconnect attempt: {state.reconnect_attempts}" } }
            p { "Agents: {graph.read().agent_count()}" }
            if crate::render_health::desktop::active() {
                button { id: "saturn-copy-live", class: "ui-button", r#type: "button", "Copy diagnostics" }
            }
            if let Some(stats) = stats {
                p { "Estimated RTK savings: {stats.estimated_saved_tokens} tokens · {stats.observations} observations" }
                p { class: "ui-secondary", "Input {stats.input_bytes} bytes · output {stats.output_bytes} bytes. Estimate, not billed usage." }
            } else { p { class: "ui-secondary", "RTK savings unavailable. Refresh runtime to retry." } }
        }
    }
}
