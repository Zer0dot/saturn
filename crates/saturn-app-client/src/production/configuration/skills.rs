use super::transport::Context;
use crate::net::api;
use dioxus::prelude::*;
use saturn_app_client::{
    surfaces::{
        settings::{InventoryView, SettingsData, SettingsIntent},
        EditorRequest,
    },
    ui::{ActionButton, ButtonTone, DialogFrame},
};

const FORK_NAME_INPUT: &str = "production-skill-fork-name";

#[component]
pub(super) fn InventoryActions(
    context: Context,
    data: SettingsData,
    session: u64,
    on_intent: EventHandler<SettingsIntent>,
    on_editor_request: EventHandler<EditorRequest>,
) -> Element {
    rsx! {
        InventoryView { data, on_intent, on_editor_request,
            header_actions: move |id: String| rsx! {
                ActionButton { label: "Fork", tone: ButtonTone::Primary,
                    onclick: move |_| { if context.in_session(session) { context.open_skill_fork(id.clone()); } } }
            },
        }
    }
}

#[component]
pub(super) fn ForkDialog(context: Context, session: u64) -> Element {
    let state = context.state.read();
    let Some(fork) = state.skill_fork.clone() else {
        return rsx! {};
    };
    let busy = state
        .life
        .busy(&super::transport::fork_target(&fork.source));
    drop(state);
    let valid = api::valid_skill_name(&fork.name);
    let taken = fork.error == Some(api::ForkSkillError::NameTaken);
    let submittable = fork.submittable();
    let error = fork.error.map(|error| match error {
        api::ForkSkillError::NameTaken => "That name is taken.",
        api::ForkSkillError::Failed => "Could not fork this skill. Try again.",
    });
    rsx! {
        document::Stylesheet { href: asset!("/assets/ui-loadout.css") }
        DialogFrame { id: "production-skill-fork", title: "Fork {fork.source}", class: "loadout-dialog",
            on_close: move |_| { if context.in_session(session) { context.close_skill_fork(); } },
            form {
                onsubmit: move |event: FormEvent| {
                    event.prevent_default();
                    if context.in_session(session) { context.fork_skill(); }
                },
                div { class: "loadout-editor-body",
                    div { class: "loadout-field",
                        label { r#for: FORK_NAME_INPUT, "Name" }
                        input { id: FORK_NAME_INPUT, class: "loadout-input", r#type: "text", name: "skill-name",
                            autocomplete: "off", spellcheck: "false", maxlength: "64",
                            value: fork.name.clone(), disabled: busy, aria_invalid: (!valid || taken).to_string(),
                            onmounted: move |_| select_name(),
                            oninput: move |event: FormEvent| context.edit_skill_fork(event.value()),
                        }
                    }
                    if let Some(error) = error { p { class: "ui-error", role: "alert", "{error}" } }
                }
                footer { class: "loadout-editor-footer",
                    div { class: "ui-actions",
                        ActionButton { label: "Cancel", disabled: busy,
                            onclick: move |_| { if context.in_session(session) { context.close_skill_fork(); } } }
                        ActionButton { label: "Fork", tone: ButtonTone::Primary,
                            disabled: !submittable, busy,
                            onclick: move |_| { if context.in_session(session) { context.fork_skill(); } } }
                    }
                }
            }
        }
    }
}

/// Focus the name and select it, after the dialog has taken focus.
fn select_name() {
    use saturn_app_client::dom::{element, on_next_frame};
    on_next_frame(|| {
        if let Some(input) = element::<web_sys::HtmlInputElement>(FORK_NAME_INPUT) {
            let _ = input.focus();
            input.select();
        }
    });
}
