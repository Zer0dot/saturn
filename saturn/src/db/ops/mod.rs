//! Database operations for agents, messages, and callbacks.
//!
//! All state changes go through these functions. SQLite is the single source of truth.
//!
//! `clippy::too_many_arguments` is allowed module-wide: `create_agent`,
//! `create_message`, `create_callback`, `create_integration` mirror their
//! tables' columns 1:1. Grouping into a struct just relocates the same N
//! field assignments to the call site without clarity — the alternative
//! ("bind N values to a row") is the actual operation.
//!
//! `clippy::type_complexity` similarly: a one-off SELECT tuple here is
//! shorter and clearer than a fresh `#[derive(FromRow)]` struct used once.

#![allow(clippy::too_many_arguments, clippy::type_complexity)]

mod agents;
mod callbacks;
mod credentials;
mod custom_providers;
mod file_reads;
mod github;
mod graph;
mod history;
mod integration_runtime;
mod integrations;
mod legacy_compat;
mod messages;
mod provider_keys;
mod settings;
mod skills;
mod users;
mod workstreams;

pub use agents::*;
pub use callbacks::*;
pub use credentials::*;
pub use custom_providers::*;
pub use file_reads::*;
pub use github::*;
pub use graph::*;
pub use history::*;
pub use integration_runtime::*;
pub use integrations::*;
pub use legacy_compat::*;
pub use messages::*;
pub use provider_keys::*;
pub use settings::*;
pub use skills::*;
pub use users::*;
pub use workstreams::*;

use uuid::Uuid;

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

fn new_id() -> String {
    Uuid::new_v4().to_string()
}
