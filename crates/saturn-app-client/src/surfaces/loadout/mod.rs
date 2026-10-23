//! Controlled agent configuration and shared capability editors.

mod editor;
mod fields;
mod model;
mod panel;

pub use editor::SharedEditor;
pub use model::*;
pub use panel::LoadoutView;

#[cfg(feature = "ui-gallery")]
pub mod preview;

#[cfg(test)]
mod tests;
