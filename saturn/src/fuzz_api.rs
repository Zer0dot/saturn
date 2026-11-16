//! Entry points into crate-private parsers/guards for `fuzz/` targets.

use axum::http::{HeaderMap, HeaderName, HeaderValue};
use std::path::{Path, PathBuf};

/// Inbound webhook body rendering; pairs that aren't valid HTTP headers are skipped.
pub fn render_webhook_payload(headers: &[(String, Vec<u8>)], body: &[u8]) -> String {
    let mut map = HeaderMap::new();
    for (name, value) in headers {
        if let (Ok(n), Ok(v)) = (
            HeaderName::from_bytes(name.as_bytes()),
            HeaderValue::from_bytes(value),
        ) {
            map.append(n, v);
        }
    }
    crate::api::webhooks::render_payload("fuzz", None, &map, body)
}

pub fn safe_canonicalize(path: &Path) -> Option<PathBuf> {
    crate::tools::sandbox::safe_canonicalize(path).ok()
}

pub fn validate_tool_name(name: &str) -> bool {
    crate::tools::dispatch::validate_tool_name(name).is_ok()
}

pub fn repair_stringified_args(args: &serde_json::Value) -> Option<serde_json::Value> {
    crate::tools::dispatch::repair_stringified_args(args)
}
