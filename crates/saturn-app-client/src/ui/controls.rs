use dioxus::prelude::*;

#[component]
pub fn UiTheme(children: Element) -> Element {
    rsx! {
        document::Stylesheet { href: asset!("/assets/ui.css") }
        div { class: "saturn-ui", {children} }
    }
}

#[derive(Clone, Copy, Default, PartialEq)]
pub enum ButtonTone {
    Primary,
    #[default]
    Quiet,
    Danger,
}

impl ButtonTone {
    pub(crate) fn class(self) -> &'static str {
        match self {
            Self::Primary => "ui-button ui-button-primary",
            Self::Quiet => "ui-button",
            Self::Danger => "ui-button ui-button-danger",
        }
    }
}

#[component]
pub fn ActionButton(
    label: String,
    #[props(default)] tone: ButtonTone,
    #[props(default)] disabled: bool,
    #[props(default)] busy: bool,
    /// Accessible name when it differs from the short visible label.
    #[props(default)]
    aria_label: Option<String>,
    onclick: EventHandler<MouseEvent>,
) -> Element {
    rsx! {
        button {
            r#type: "button",
            class: tone.class(),
            disabled: disabled || busy,
            aria_busy: busy.to_string(),
            aria_label,
            onclick,
            "{label}"
        }
    }
}

#[derive(Clone, PartialEq)]
pub enum FeedbackState {
    Idle,
    Saving,
    Saved,
    Error(String),
}

#[component]
pub fn Feedback(state: FeedbackState) -> Element {
    let (message, failed) = match state {
        FeedbackState::Idle => (String::new(), false),
        FeedbackState::Saving => ("Saving…".into(), false),
        FeedbackState::Saved => ("Saved".into(), false),
        FeedbackState::Error(message) => (message, true),
    };
    rsx! {
        div {
            class: if failed { "ui-feedback ui-error" } else { "ui-feedback" },
            role: "status",
            aria_live: "polite",
            aria_atomic: "true",
            "{message}"
        }
    }
}

#[component]
pub fn ToggleField(
    id: String,
    label: String,
    checked: bool,
    #[props(default)] disabled: bool,
    onchange: EventHandler<bool>,
) -> Element {
    rsx! {
        div { class: "ui-setting-row",
            label { r#for: id.clone(), "{label}" }
            input {
                id,
                class: "ui-toggle",
                r#type: "checkbox",
                checked,
                disabled,
                onchange: move |event| onchange.call(event.checked()),
            }
        }
    }
}
