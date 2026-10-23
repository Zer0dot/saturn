mod composed;
mod model;
mod registry;

use dioxus::prelude::*;
use model::{EditorFixture, SaveResult};
use saturn_app_client::ui::{
    ActionButton, ButtonTone, DialogFrame, Feedback, FeedbackState, StagedTextEditor, ToggleField,
    UiTheme,
};

pub fn requested() -> bool {
    let Some(window) = web_sys::window() else {
        return false;
    };
    let query = window
        .location()
        .search()
        .ok()
        .and_then(|search| web_sys::UrlSearchParams::new_with_str(&search).ok())
        .and_then(|params| params.get("ui-gallery"));
    let marker = window
        .document()
        .and_then(|document| document.document_element())
        .and_then(|root| root.get_attribute("data-ui-gallery"));
    selected(query.as_deref(), marker.as_deref())
}

fn selected(query: Option<&str>, marker: Option<&str>) -> bool {
    query == Some("1") || marker == Some("1")
}

#[cfg(test)]
mod tests {
    use super::selected;

    #[test]
    fn only_explicit_fixture_selectors_choose_the_gallery() {
        assert!(!selected(None, None));
        assert!(!selected(Some("0"), None));
        assert!(!selected(None, Some("true")));
        assert!(selected(Some("1"), None));
        assert!(selected(None, Some("1")));
    }
}

#[component]
pub fn Gallery() -> Element {
    let mut surface = use_signal(registry::Surface::requested);
    rsx! {
        document::Title { "Saturn · UI playground" }
        document::Stylesheet { href: asset!("/assets/tailwind.css") }
        document::Stylesheet { href: asset!("/assets/ui-gallery.css") }
        UiTheme {
            div { class: "ui-playground-frame",
                if registry::Surface::available().len() > 1 {
                    nav { class: "ui-playground-nav", aria_label: "Playground surfaces",
                        for &item in registry::Surface::available() {
                            button {
                                key: "{item.key()}", r#type: "button",
                                aria_current: if surface() == item { "page" } else { "false" },
                                onclick: move |_| surface.set(item),
                                "{item.label()}"
                            }
                        }
                    }
                }
                section { class: "ui-playground-stage", "data-ui-surface": surface().key(),
                    {surface().render()}
                }
            }
        }
    }
}

#[component]
fn FoundationPilot() -> Element {
    let mut open = use_signal(|| false);
    let mut category = use_signal(|| "General".to_string());
    let mut editor = use_signal(EditorFixture::default);
    let mut close_guard = use_signal(|| false);
    let mut outcome = use_signal(SaveResult::default);
    let mut readonly = use_signal(|| false);
    let mut load_state = use_signal(|| "ready".to_string());
    let mut reduce_motion = use_signal(|| false);
    let mut alerts = use_signal(|| false);
    let mut preference_state = use_signal(|| FeedbackState::Idle);
    // A close request is only relevant to the current unsaved draft. Reset,
    // reverting the text, or a successful save must not leave a stale warning
    // that resurfaces when the next draft is started.
    use_effect(move || {
        if !editor.read().dirty() {
            close_guard.set(false);
        }
    });
    let request_close = move |()| {
        if editor.read().dirty() {
            close_guard.set(true);
        } else {
            open.set(false);
        }
    };
    rsx! {
        UiTheme {
            main { class: "ui-gallery",
                div { class: "ui-gallery-main",
                    header { class: "ui-gallery-header",
                        div {
                            h1 { "Saturn / UI foundation" }
                            p { class: "ui-secondary", "Local fixtures · no runtime connection" }
                        }
                        ActionButton {
                            label: "Open Settings",
                            tone: ButtonTone::Primary,
                            onclick: move |_| {
                                category.set("General".into());
                                close_guard.set(false);
                                open.set(true);
                            },
                        }
                    }
                    section { class: "ui-gallery-section",
                        h2 { "Settings pilot" }
                        div { class: "ui-fixture-controls",
                            div { class: "ui-fixture-field",
                                label { r#for: "fixture-outcome", "Save result" }
                                select {
                                    id: "fixture-outcome", class: "ui-select",
                                    onchange: move |event| outcome.set(match event.value().as_str() {
                                        "failure" => SaveResult::Failure,
                                        "conflict" => SaveResult::Conflict,
                                        _ => SaveResult::Success,
                                    }),
                                    option { value: "success", "Success" }
                                    option { value: "failure", "Failure" }
                                    option { value: "conflict", "Conflict" }
                                }
                            }
                            div { class: "ui-fixture-field",
                                label { r#for: "fixture-load", "Instructions" }
                                select { id: "fixture-load", class: "ui-select",
                                    onchange: move |event| load_state.set(event.value()),
                                    option { value: "ready", "Loaded" }
                                    option { value: "loading", "Loading" }
                                    option { value: "error", "Unavailable" }
                                }
                            }
                            label { r#for: "fixture-readonly",
                                input { id: "fixture-readonly", r#type: "checkbox",
                                    checked: readonly(),
                                    onchange: move |event| readonly.set(event.checked()),
                                }
                                "Read-only member"
                            }
                        }
                        p { class: "ui-gallery-note", "General and Instructions only. Preferences, permission and save outcomes are simulated." }
                    }
                    section { class: "ui-gallery-section",
                        h2 { "Actions / feedback" }
                        div { class: "ui-samples",
                            ActionButton { label: "Primary", tone: ButtonTone::Primary, onclick: |_| {} }
                            ActionButton { label: "Quiet", onclick: |_| {} }
                            ActionButton { label: "Destructive", tone: ButtonTone::Danger, onclick: |_| {} }
                            ActionButton { label: "Disabled", disabled: true, onclick: |_| {} }
                            ActionButton { label: "Saving…", busy: true, onclick: |_| {} }
                        }
                    }
                    section { class: "ui-gallery-section",
                        h2 { "Semantic surfaces" }
                        div { class: "ui-samples",
                            div { class: "ui-swatch", style: "background:var(--ui-bg)", "Canvas" }
                            div { class: "ui-swatch", style: "background:var(--ui-panel)", "Panel" }
                            div { class: "ui-swatch", style: "background:var(--ui-surface)", "Surface" }
                            div { class: "ui-swatch", style: "background:var(--ui-raised)", "Raised" }
                        }
                    }
                }
            }
            if open() {
                DialogFrame { id: "settings-pilot", title: "Settings", class: "ui-settings-dialog", on_close: request_close,
                    div { class: "ui-settings-layout",
                        nav { class: "ui-settings-nav", aria_label: "Settings categories",
                            p { class: "ui-nav-group", "Personal" }
                            button { class: "ui-nav-button", r#type: "button",
                                aria_current: if category() == "General" { "page" } else { "false" },
                                onclick: move |_| category.set("General".into()),
                                "General"
                            }
                            p { class: "ui-nav-group", "Canvas" }
                            button { class: "ui-nav-button", r#type: "button",
                                aria_current: if category() == "Instructions" { "page" } else { "false" },
                                onclick: move |_| category.set("Instructions".into()),
                                "Instructions"
                            }
                        }
                        div { class: "ui-settings-content",
                            h2 { "{category}" }
                            if category() == "General" {
                                div { class: "ui-setting-row",
                                    span { "Appearance" }
                                    span { class: "ui-value", "Dark" }
                                }
                                ToggleField {
                                    id: "reduce-motion", label: "Reduce motion", checked: reduce_motion(),
                                    onchange: move |checked| {
                                        reduce_motion.set(checked);
                                        preference_state.set(if outcome() == SaveResult::Failure {
                                            FeedbackState::Error("Couldn't save preference.".into())
                                        } else { FeedbackState::Saved });
                                    },
                                }
                                ToggleField {
                                    id: "desktop-alerts", label: "Needs you desktop alerts", checked: alerts(),
                                    onchange: move |checked| {
                                        alerts.set(checked);
                                        preference_state.set(if outcome() == SaveResult::Failure {
                                            FeedbackState::Error("Couldn't save preference.".into())
                                        } else { FeedbackState::Saved });
                                    },
                                }
                                Feedback { state: preference_state() }
                            } else if load_state() == "loading" {
                                div { role: "status", "Loading instructions…" }
                            } else if load_state() == "error" {
                                Feedback { state: FeedbackState::Error("Instructions unavailable.".into()) }
                            } else {
                                StagedTextEditor {
                                    id: "canvas-instructions", label: "Canvas instructions",
                                    description: "Adds shared guidance to Saturn’s base instructions.",
                                    value: editor.read().draft.clone(), dirty: editor.read().dirty(),
                                    state: editor.read().state.clone(), readonly: readonly(),
                                    on_input: move |text| editor.write().edit(text),
                                    on_reset: move |_| editor.write().reset(),
                                    on_apply: move |_| {
                                        if readonly() || !editor.write().begin_apply() { return; }
                                        let result = outcome();
                                        spawn(async move {
                                            gloo_timers::future::TimeoutFuture::new(650).await;
                                            editor.write().settle(result);
                                        });
                                    },
                                }
                                details { class: "ui-base",
                                    summary { "Base instructions · read-only" }
                                    pre { "Fixture reference only. Runtime-provided base instructions appear here; this is not the full effective agent prompt." }
                                }
                            }
                        }
                    }
                    if close_guard() && editor.read().dirty() {
                        div { class: "ui-close-guard", role: "group", aria_label: "Unsaved changes",
                            span { "Unapplied changes" }
                            div { class: "ui-actions",
                                ActionButton { label: "Keep editing", onclick: move |_| close_guard.set(false) }
                                ActionButton {
                                    label: "Discard and close", tone: ButtonTone::Danger,
                                    disabled: editor.read().state.is_busy(),
                                    onclick: move |_| {
                                        editor.write().reset();
                                        open.set(false);
                                    },
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}
