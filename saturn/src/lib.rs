pub mod api;
pub mod backup;
pub mod callback_answer;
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
pub mod github_app;
pub mod github_reconcile;
pub mod interrupt;
pub mod lifecycle;
pub mod mcp;
pub mod model_discovery;
pub mod provider_keys;
pub mod scheduler;
pub mod skills;
pub mod tools;
pub mod trigger_fork;
pub mod util;
pub mod watcher;
pub mod workspace;

pub use config::Config;
pub use db::{create_pool, run_migrations};

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tokio::sync::watch;

/// Per-agent interrupt signaling: agent_id → watch sender, entry exists only
/// while executing. Value carries the cause so history framing differs by
/// source (priority message vs operator stop).
pub type InterruptMap =
    Arc<Mutex<HashMap<String, watch::Sender<Option<interrupt::InterruptCause>>>>>;
