//! Controlled application views. Runtime adapters stay outside this module.

mod cassini;
mod compacting;
pub mod conversation;
pub mod loadout;
pub mod settings;
pub mod shell;
mod types;
pub mod work;

pub use types::{EditorKind, EditorRequest};
