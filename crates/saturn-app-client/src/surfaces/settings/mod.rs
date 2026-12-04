//! Controlled Settings presentation and intent-only shared-editor entry points.
pub mod connections;
pub mod jev_thresholds;
mod model;
pub mod providers;
pub mod split;
pub mod tool_approval;
mod view;

pub use model::*;
pub use view::{InventoryView, InventoryViewProps, SettingsView, SettingsViewProps};

#[cfg(feature = "ui-gallery")]
pub mod preview;

#[cfg(test)]
mod tests;
