//! Browser IANA timezone detection. Used at login + bootstrap to keep the
//! Saturn-side stored timezone in sync with where the user actually is, so the
//! `get_timezone` agent tool resolves "9am Monday" without an `ask_user`.

use wasm_bindgen::JsCast;

/// Read the browser's IANA timezone name (e.g. `"America/New_York"`) via
/// `Intl.DateTimeFormat().resolvedOptions().timeZone`. Returns `None` only
/// in the rare case `Intl` isn't available — server stays as-is.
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
