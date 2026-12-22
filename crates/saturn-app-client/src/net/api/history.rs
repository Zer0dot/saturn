use super::get;

/// One raw stored-history page, newest first, for the read-only transcript viewer.
/// Rows are returned exactly as the server stamps them (no `HistoryEntry` projection).
pub async fn fetch_stored_history_page(
    agent_id: &str,
    limit: u32,
    before_seq: Option<i64>,
) -> Result<Vec<serde_json::Value>, String> {
    let agent = String::from(js_sys::encode_uri_component(agent_id));
    let page = before_seq.map_or_else(String::new, |seq| format!("&before_seq={seq}"));
    get(format!(
        "agents/{agent}/history?limit={limit}&order=desc{page}"
    ))
    .verbose()
    .json("fetch_stored_history_page")
    .await
}
