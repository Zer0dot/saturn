pub mod api;
pub mod backup;
pub mod config;
pub mod context;
pub mod credentials;
pub mod db;
pub mod dispatcher;
pub mod env_scrub;
pub mod events;
pub mod executor;
pub mod fork_guidance;
pub mod github_app;
pub mod interrupt;
pub mod lifecycle;
pub mod mcp;
pub mod provider_keys;
pub mod scheduler;
pub mod skills;
pub mod tools;
pub mod util;
pub mod watcher;
pub mod workspace;

pub use config::Config;
pub use db::{create_pool, run_migrations};

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tokio::sync::watch;

/// Per-agent interrupt signaling. Maps agent_id → watch sender. Entry exists
/// only while the agent is executing. The value type carries the cause so the
/// executor can write distinct history framing per source (priority message vs
/// operator stop) instead of a single generic "interrupted" string.
pub type InterruptMap =
    Arc<Mutex<HashMap<String, watch::Sender<Option<interrupt::InterruptCause>>>>>;
