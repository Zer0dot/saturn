//! Production-shell rail reads: `GET /me/recent` and `GET /work`.

use serde::Deserialize;

use super::{api_call, get, BASE_URL};
use saturn_app_client::work_graph::WorkSnapshot;

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct RecentSend {
    pub agent_id: String,
    #[allow(dead_code)]
    pub last_sent_at: String,
}

/// The signed-in user's agents by last send, newest first.
pub async fn fetch_recent_sends(limit: u32) -> Result<Vec<RecentSend>, String> {
    api_call(
        get(&format!("{BASE_URL}/me/recent?limit={limit}")),
        None,
        "fetch_recent_sends",
        false,
    )
    .await
}

/// Open agent→agent waits across the canvas.
pub async fn fetch_work() -> Result<WorkSnapshot, String> {
    api_call(get(&format!("{BASE_URL}/work")), None, "fetch_work", false).await
}
