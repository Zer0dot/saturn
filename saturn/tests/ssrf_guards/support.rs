//! Host-grant fixtures. This binary must never set the loopback SSRF bypass.

use saturn::tools::ssrf_guard::{agent_host_grants, validate_url_for_ssrf};
use sqlx::SqlitePool;

pub async fn grant(pool: &SqlitePool, agent_id: &str, host: &str, ips: &[&str]) {
    let ips: Vec<String> = ips.iter().map(|ip| ip.to_string()).collect();
    saturn::db::add_agent_host_grant(pool, agent_id, host, &ips)
        .await
        .unwrap();
}

/// The guard as `agent_id` sees it, with its grants loaded from the DB.
pub async fn guard_for(pool: &SqlitePool, agent_id: &str, url: &str) -> Result<(), String> {
    validate_url_for_ssrf(url, &agent_host_grants(pool, agent_id).await)
}
