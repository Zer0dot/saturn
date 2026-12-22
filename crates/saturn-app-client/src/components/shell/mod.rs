mod add_provider_modal;
pub(crate) mod authorization;
mod dev_panel;
pub mod inputs;
mod modal_backdrop;
pub mod question_answer;
pub mod questions_panel;
pub mod settings_modal;
pub mod spotlight;
mod toasts;
pub(crate) mod tool_approval;
mod toolbar;

use dioxus::prelude::*;

pub use add_provider_modal::AddProviderModal;
pub use dev_panel::*;
pub use inputs::{LabeledInput, LabeledTextarea};
pub use modal_backdrop::{ConfirmModal, ModalBackdrop};
pub use toasts::*;
pub use toolbar::*;

/// DOM id of the toolbar's questions-panel trigger button; used to restore
/// focus to the anchor on close and as the `popovertarget` for native toggle.
pub const QUESTIONS_PANEL_ANCHOR_ID: &str = "questions-panel-anchor";

/// The four gold corner marks of a glass panel.
pub fn corner_brackets() -> Element {
    rsx! {
        span { class: "brk tl" }
        span { class: "brk tr" }
        span { class: "brk bl" }
        span { class: "brk br" }
    }
}
