use super::{ActionButton, ButtonTone, Feedback, FeedbackState};
use dioxus::prelude::*;

#[derive(Clone, Default, PartialEq)]
pub enum EditorState {
    #[default]
    Ready,
    Saving,
    Saved,
    Failed(String),
    Conflict,
}

impl EditorState {
    pub fn is_busy(&self) -> bool {
        matches!(self, Self::Saving)
    }

    pub(crate) fn feedback(&self) -> FeedbackState {
        match self {
            Self::Ready => FeedbackState::Idle,
            Self::Saving => FeedbackState::Saving,
            Self::Saved => FeedbackState::Saved,
            Self::Failed(error) => FeedbackState::Error(error.clone()),
            Self::Conflict => FeedbackState::Error("Changed elsewhere. Draft kept.".into()),
        }
    }
}

#[component]
pub fn StagedTextEditor(
    id: String,
    label: String,
    description: String,
    value: String,
    dirty: bool,
    state: EditorState,
    #[props(default)] readonly: bool,
    on_input: EventHandler<String>,
    on_apply: EventHandler<()>,
    on_reset: EventHandler<()>,
) -> Element {
    let description_id = format!("{id}-description");
    let blocked = state.is_busy() || readonly;
    rsx! {
        section { class: "ui-editor",
            label { class: "ui-field-label", r#for: id.clone(), "{label}" }
            p { id: description_id.clone(), class: "ui-secondary", "{description}" }
            textarea {
                id,
                class: "ui-textarea",
                aria_describedby: description_id,
                value,
                readonly,
                disabled: state.is_busy(),
                oninput: move |event| on_input.call(event.value()),
            }
            div { class: "ui-editor-footer",
                Feedback { state: state.feedback() }
                div { class: "ui-actions",
                    ActionButton {
                        label: "Reset",
                        disabled: (!dirty && state != EditorState::Conflict) || blocked,
                        onclick: move |_| on_reset.call(()),
                    }
                    ActionButton {
                        label: if state.is_busy() { "Applying…" } else { "Apply" },
                        tone: ButtonTone::Primary,
                        busy: state.is_busy(),
                        disabled: !dirty || readonly || state == EditorState::Conflict,
                        onclick: move |_| on_apply.call(()),
                    }
                }
            }
        }
    }
}
