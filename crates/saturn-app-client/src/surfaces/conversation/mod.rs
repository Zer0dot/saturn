//! Controlled conversation views; submission and authority belong to adapters.
mod content;
mod focus;
mod model;
mod scroll;
mod sizing;
mod views;

pub use model::*;
pub use views::{ActivityView, AttachmentPreview, Composer, Conversation, InlineAsk, RequestView};

#[cfg(feature = "ui-gallery")]
pub mod preview;

#[cfg(test)]
mod tests;
