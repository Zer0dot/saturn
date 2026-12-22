//! Only built-in adapters can attest a reply scope from an authenticated poll.
mod telegram;

use crate::api::integrations::{HttpPollConfig, WatcherConfig};
use crate::db::Integration;

pub(super) use telegram::{is_catalog_poll as is_typed, parse, valid_request};

fn matches_catalog_get(
    watcher: &Integration,
    cfg: &WatcherConfig,
    hp: &HttpPollConfig,
    slug: &str,
    url: &str,
    key: &str,
) -> bool {
    watcher.kind == "watcher"
        && watcher.created_by_kind == "agent"
        && watcher.config["catalog_origin"]["slug"] == slug
        && watcher.config["catalog_origin"]["watcher_delivery_version"] == 1
        && hp.request.url == url
        && hp.request.method == "GET"
        && hp.request.headers.is_empty()
        && hp.request.body.is_none()
        && matches!(cfg.credential_refs.as_slice(), [r]
            if r.name == key
            && r.source_credential_name == format!("watcher:{}:{key}", watcher.id))
}

pub(crate) fn poll_operation(watcher: &Integration) -> Option<&'static str> {
    let cfg: WatcherConfig = serde_json::from_value(watcher.config.clone()).ok()?;
    let hp = cfg.http_poll.as_deref()?;
    #[cfg(test)]
    if matches_catalog_get(
        watcher,
        &cfg,
        hp,
        "fixture",
        "https://inbox.example.invalid/{{$credential}}/poll",
        "FIXTURE_KEY",
    ) {
        return Some("fixture.post.v1");
    }
    is_typed(watcher, &cfg, hp).then_some(telegram::OPERATION)
}

pub(crate) fn newer(operation: &str, candidate: &str, current: &str) -> Option<bool> {
    if operation != telegram::OPERATION {
        return None;
    }
    telegram::newer(candidate, current)
}

#[cfg(test)]
pub(crate) const TEST_OPERATION: &str = telegram::OPERATION;

pub(super) async fn read_response(
    mut response: reqwest::Response,
) -> Result<(u16, String), String> {
    const MAX_RESPONSE_BYTES: usize = 2 * 1024 * 1024;
    let status = response.status().as_u16();
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| "Failed to read catalog poll response")?
    {
        if bytes.len().saturating_add(chunk.len()) > MAX_RESPONSE_BYTES {
            return Err("catalog poll response exceeds size limit".into());
        }
        bytes.extend_from_slice(&chunk);
    }
    let body = String::from_utf8(bytes).map_err(|_| "catalog poll response is not UTF-8")?;
    Ok((status, body))
}
