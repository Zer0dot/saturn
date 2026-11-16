//! Work wait map (#466): a stable, selection-independent layout of one wait
//! group plus a small pan/zoom camera. Pure geometry lives here; graph
//! semantics (wait groups, cycles) come from `crate::work_graph`.

mod camera;
mod layout;
mod view;

pub use camera::*;
pub use layout::*;
pub use view::{edge_rank, WorkMap, WorkMapModel};

#[cfg(test)]
mod tests;
