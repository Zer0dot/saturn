//! Canvas runtimes over one user store and skills dir in a temp directory.

use axum::Router;
use saturn::api::AppState;
use saturn::config::Config;

pub struct Store {
    pub dir: tempfile::TempDir,
    /// Read by each runtime as it starts.
    pub config: Config,
}

impl Store {
    pub fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let mut config = crate::common::test_config();
        config.skills.dir = dir.path().join("skills").display().to_string();
        Self { dir, config }
    }

    /// A runtime serving `canvas_id`, booted the way `main.rs` boots one.
    pub async fn runtime(&self, canvas_id: &str) -> (Router, AppState) {
        let dir = self.dir.path();
        let store = dir.join("user.db");
        crate::common::test_app_on_user_store(self.config.clone(), dir, &store, canvas_id).await
    }
}
