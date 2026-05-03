mod dev_panel;
pub mod inputs;
mod modal_backdrop;
pub mod questions_panel;
pub mod settings_modal;
mod status_bar;
mod toasts;
mod toolbar;

pub use dev_panel::*;
pub use inputs::{LabeledInput, LabeledTextarea};
pub use modal_backdrop::ModalBackdrop;
pub use status_bar::*;
pub use toasts::*;
pub use toolbar::*;

/// DOM ids shared between `questions_panel.rs` (the popover) and
/// `toolbar.rs` (the trigger button). Used by the popover's window-level
/// outside-click guard, which walks `evt.target.closest(...)` to ignore
/// clicks landing on either element.
///
/// Why constants: synthetic `stop_propagation` doesn't shield native
/// window listeners in Dioxus 0.7 (it only halts vdom dispatch). The
/// outside-click guard relies on these ids being literal — keep them
/// in sync between both call sites by importing instead of typing the
/// string twice. See `(private notes)`.
pub const QUESTIONS_PANEL_ROOT_ID: &str = "questions-panel-root";
pub const QUESTIONS_PANEL_ANCHOR_ID: &str = "questions-panel-anchor";
pub const QUESTIONS_PANEL_OUTSIDE_SELECTOR: &str =
    "#questions-panel-root, #questions-panel-anchor";
