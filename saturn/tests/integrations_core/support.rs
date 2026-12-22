//! Integration-row fixtures for this binary.

use saturn::db;
use serde_json::Value;
use sqlx::SqlitePool;

/// Lets wiremock on loopback past the SSRF guard. Process-global: only
/// binaries with no guard-rejection test may call it.
pub fn allow_loopback() {
    // SAFETY: this binary only ever sets the bypass, never unsets it.
    unsafe { std::env::set_var(saturn::tools::ssrf_guard::TEST_BYPASS_ENV, "1") };
}

/// `kind` row created by and attached to `agent`.
pub async fn seed_attached(
    pool: &SqlitePool,
    kind: &str,
    agent: &str,
    title: &str,
    config: Value,
) -> db::Integration {
    let config = config.to_string();
    let new = db::NewAttachedIntegration::by_agent(kind, title, &config, agent);
    db::create_attached_integration(pool, &new).await.unwrap()
}

pub async fn config_of(pool: &SqlitePool, id: &str) -> Value {
    db::get_integration(pool, id).await.unwrap().unwrap().config
}

/// The row's `config.status`, or `""` when it has none.
pub async fn status_of(pool: &SqlitePool, id: &str) -> String {
    let config = config_of(pool, id).await;
    config["status"].as_str().unwrap_or_default().to_string()
}
