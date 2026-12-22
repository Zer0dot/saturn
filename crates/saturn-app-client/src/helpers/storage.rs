//! Thin localStorage wrappers. `get_json` returns `None` on any failure
//! (missing key, storage disabled, parse error) — callers fall back to defaults.

use saturn_app_client::dom::{store, stored};
use serde::{de::DeserializeOwned, Serialize};

pub fn get_json<T: DeserializeOwned>(key: &str) -> Option<T> {
    serde_json::from_str(&stored(key)?).ok()
}

pub fn set_json<T: Serialize>(key: &str, value: &T) {
    if let Ok(json) = serde_json::to_string(value) {
        store(key, &json);
    }
}
