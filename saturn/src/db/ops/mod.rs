//! Database operations for agents, messages, and callbacks. SQLite is the
//! single source of truth; all state changes go through these functions.
//!
//! `clippy::too_many_arguments`/`clippy::type_complexity` allowed module-wide:
//! multi-field constructors mirror table columns 1:1, and one-off SELECT
//! tuples beat single-use `#[derive(FromRow)]` structs.

#![allow(clippy::too_many_arguments, clippy::type_complexity)]

mod agents;
mod ask_exchanges;
mod callbacks;
mod canvases;
mod codex_auth;
mod communication_reply;
mod credentials;
mod custom_providers;
mod file_reads;
mod github;
mod graph;
mod history;
mod host_grants;
mod integration_runtime;
mod integrations;
#[cfg(test)]
mod managed_auth_tests;
mod mcp_oauth;
mod media_blobs;
mod messages;
mod notices;
mod prefix;
mod provider_keys;
mod rtk;
mod scenes;
mod scout_receipts;
#[cfg(feature = "hosted")]
mod sessions;
mod settings;
mod skills;
mod system_credentials;
mod thinking_exclusions;
mod users;
mod web_search_keys;
mod workstreams;

pub use agents::*;
pub use ask_exchanges::*;
pub use callbacks::*;
pub use canvases::*;
pub use codex_auth::*;
pub(crate) use communication_reply::*;
pub use credentials::*;
pub use custom_providers::*;
pub use file_reads::*;
pub use github::*;
pub use graph::*;
pub use history::*;
pub use host_grants::*;
pub use integration_runtime::*;
pub use integrations::*;
pub use mcp_oauth::*;
pub use media_blobs::*;
pub use messages::*;
pub use notices::*;
pub use prefix::*;
pub use provider_keys::*;
pub use rtk::*;
pub(crate) use scenes::*;
pub use scout_receipts::*;
#[cfg(feature = "hosted")]
pub use sessions::*;
pub use settings::*;
pub use skills::*;
pub use thinking_exclusions::*;
pub use users::*;
pub use web_search_keys::*;
pub use workstreams::*;

use uuid::Uuid;

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

fn new_id() -> String {
    Uuid::new_v4().to_string()
}
