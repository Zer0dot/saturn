use super::{delete, get, post};
use crate::models::WebSearchStatus;

pub async fn fetch_web_search() -> Result<WebSearchStatus, String> {
    get("web-search").json("fetch_web_search").await
}

pub async fn set_web_search_key(provider: &str, value: &str) -> Result<(), String> {
    post("web-search/keys")
        .body(serde_json::json!({ "provider": provider, "value": value }))
        .verbose()
        .unit("set_web_search_key")
        .await
}

pub async fn delete_web_search_key(provider: &str) -> Result<(), String> {
    delete(format!("web-search/keys/{provider}"))
        .unit("delete_web_search_key")
        .await
}

pub async fn select_web_search_provider(provider: &str) -> Result<(), String> {
    post("web-search/provider")
        .body(serde_json::json!({ "provider": provider }))
        .verbose()
        .unit("select_web_search_provider")
        .await
}
