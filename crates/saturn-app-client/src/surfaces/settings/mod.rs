//! Controlled Settings presentation and intent-only shared-editor entry points.
mod model;
mod view;

pub use model::*;
pub use view::{SettingsView, SettingsViewProps};

#[cfg(feature = "ui-gallery")]
pub mod preview;

#[cfg(test)]
mod tests;
