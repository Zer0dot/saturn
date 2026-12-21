//! Production-shell rail reads: `GET /me/recent` and `GET /work`.

use serde::Deserialize;

use super::get;
use saturn_app_client::work_graph::WorkSnapshot;

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct RecentSend {
    pub agent_id: String,
}

/// The signed-in user's agents by last send, newest first.
pub async fn fetch_recent_sends(limit: u32) -> Result<Vec<RecentSend>, String> {
    get(format!("me/recent?limit={limit}"))
        .json("fetch_recent_sends")
        .await
}

/// Open agent→agent waits across the canvas.
pub async fn fetch_work() -> Result<WorkSnapshot, String> {
    get("work").json("fetch_work").await
}
