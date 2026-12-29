pub mod agent_processes;
pub mod api;
pub mod approval;
pub mod approval_requests;
mod ask_snapshot;
pub(crate) mod authorization;
pub mod backup;
pub mod callback_answer;
mod callback_delivery;
pub mod codex_oauth;
pub mod config;
pub mod context;
pub mod credentials;
pub mod db;
pub mod dispatcher;
pub mod env_scrub;
pub mod events;
pub mod executor;
pub mod fork_guidance;
#[cfg(feature = "fuzzing")]
#[doc(hidden)]
pub mod fuzz_api;
pub mod github_app;
pub mod github_reconcile;
pub mod history_projection;
pub mod interrupt;
pub mod lifecycle;
pub mod mcp;
pub mod media_capabilities;
pub mod model_discovery;
pub mod prefix;
pub mod provider_keys;
pub(crate) mod reasoning;
pub mod scheduler;
pub mod skills;
#[cfg(test)]
mod test_support;
pub mod tool_catalog;
pub mod tools;
mod transport_error;
pub mod trigger_fork;
pub mod user_store_sync;
pub mod util;
pub mod watcher;
pub mod workspace;

pub use config::Config;
pub use db::{create_pool, run_migrations};

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
/// Per-agent interrupt signaling, present only while an agent executes.
pub type InterruptMap = Arc<Mutex<HashMap<String, interrupt::InterruptEntry>>>;
