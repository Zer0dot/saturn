//! Controlled agent configuration and shared capability editors.

mod editor;
mod fields;
mod model;
mod panel;
mod sections;

pub use editor::SharedEditor;
pub use model::*;
pub use panel::LoadoutView;
pub use sections::*;

#[cfg(feature = "ui-gallery")]
pub mod preview;

#[cfg(test)]
mod tests;
