use super::get;
use saturn_app_client::work_graph::WorkSnapshot;

/// Open agent→agent waits across the canvas.
pub async fn fetch_work() -> Result<WorkSnapshot, String> {
    get("work").json("fetch_work").await
}
