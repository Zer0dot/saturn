mod add_provider_modal;
mod dev_panel;
pub mod inputs;
mod modal_backdrop;
pub mod question_answer;
pub mod questions_panel;
pub mod settings_modal;
pub mod spotlight;
pub mod spotlight_demo;
mod status_bar;
mod toasts;
mod toolbar;

pub use add_provider_modal::AddProviderModal;
pub use dev_panel::*;
pub use inputs::{LabeledInput, LabeledTextarea};
pub use modal_backdrop::ModalBackdrop;
pub use spotlight_demo::{demo_enabled, SpotlightDemo};
pub use status_bar::*;
pub use toasts::*;
pub use toolbar::*;

/// DOM id of the toolbar's questions-panel trigger button. Used by
/// `questions_panel.rs` to restore focus to the anchor on close. The
/// panel itself uses the matching constant `PANEL_ID` (private to
/// `questions_panel.rs`) and `popovertarget` for native toggle.
pub const QUESTIONS_PANEL_ANCHOR_ID: &str = "questions-panel-anchor";
