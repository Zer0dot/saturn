//! Thin localStorage wrappers. `get_json` returns `None` on any failure
//! (missing key, storage disabled, parse error) — callers fall back to defaults.

use serde::{de::DeserializeOwned, Serialize};

fn storage() -> Option<web_sys::Storage> {
    #[cfg(not(target_arch = "wasm32"))]
    return None;
    #[cfg(target_arch = "wasm32")]
    web_sys::window().and_then(|w| w.local_storage().ok().flatten())
}

pub fn get_json<T: DeserializeOwned>(key: &str) -> Option<T> {
    let raw = storage()?.get_item(key).ok().flatten()?;
    serde_json::from_str(&raw).ok()
}

pub fn set_json<T: Serialize>(key: &str, value: &T) {
    let Some(s) = storage() else { return };
    if let Ok(json) = serde_json::to_string(value) {
        let _ = s.set_item(key, &json);
    }
}
