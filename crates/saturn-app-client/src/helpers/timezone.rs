//! Browser IANA timezone detection; syncs Saturn's stored timezone at
//! login + bootstrap so the `get_timezone` agent tool resolves local times.

use wasm_bindgen::JsCast;

/// Browser's IANA timezone name (e.g. `"America/New_York"`) via Intl;
/// `None` if `Intl` is unavailable — server value stays as-is.
pub fn browser_timezone() -> Option<String> {
    let result = js_sys::eval("Intl.DateTimeFormat().resolvedOptions().timeZone").ok()?;
    let s = result.dyn_into::<js_sys::JsString>().ok()?;
    let tz: String = s.into();
    if tz.is_empty() {
        None
    } else {
        Some(tz)
    }
}
