//! Controlled conversation views; submission and authority belong to adapters.
mod asks;
#[cfg(any(target_arch = "wasm32", test))]
mod caret;
mod commands;
mod content;
mod focus;
mod model;
mod questions;
pub use questions::QuestionNavigation;
mod model_picker;
mod scene;
mod scroll;
mod sizing;
mod views;

pub use asks::InlineAsk;
pub use model::*;
pub use model_picker::{
    ModelPicker, ModelPickerDisplay, ModelPickerGroup, ModelPickerIntent, ModelPickerRow,
};
pub use scene::{ScenePublication, SceneRow};
pub use views::{
    ActivityView, AgentErrorNotice, AttachmentPreview, Composer, Conversation, MinimizedRequestTab,
    RequestView,
};

#[cfg(feature = "ui-gallery")]
pub mod preview;

#[cfg(test)]
mod tests;

#[cfg(test)]
mod request_markdown_tests;
