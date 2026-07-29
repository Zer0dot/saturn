use super::{api_call, api_call_unit, delete, get, post, BASE_URL};
use crate::models::WebSearchStatus;

pub async fn fetch_web_search() -> Result<WebSearchStatus, String> {
    api_call(
        get(&format!("{BASE_URL}/web-search")),
        None,
        "fetch_web_search",
        false,
    )
    .await
}

pub async fn set_web_search_key(provider: &str, value: &str) -> Result<(), String> {
    let body = serde_json::json!({ "provider": provider, "value": value });
    api_call_unit(
        post(&format!("{BASE_URL}/web-search/keys")),
        Some(&body),
        "set_web_search_key",
        true,
    )
    .await
}

pub async fn delete_web_search_key(provider: &str) -> Result<(), String> {
    api_call_unit(
        delete(&format!("{BASE_URL}/web-search/keys/{provider}")),
        None,
        "delete_web_search_key",
        false,
    )
    .await
}

pub async fn select_web_search_provider(provider: &str) -> Result<(), String> {
    let body = serde_json::json!({ "provider": provider });
    api_call_unit(
        post(&format!("{BASE_URL}/web-search/provider")),
        Some(&body),
        "select_web_search_provider",
        true,
    )
    .await
}
