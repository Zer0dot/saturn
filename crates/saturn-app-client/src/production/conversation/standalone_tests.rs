//! No Cargo/build-directory dependency. `rustc --test standalone_tests.rs`.
#[path = "flow.rs"]
mod flow;

#[path = "queue.rs"]
mod queue;

#[path = "dispatch.rs"]
mod dispatch;

#[path = "timeline.rs"]
mod timeline;

#[path = "reconciliation.rs"]
mod reconciliation;

#[path = "handoff.rs"]
mod handoff;
