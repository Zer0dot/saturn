//! Browser IANA timezone, synced to Saturn so `get_timezone` resolves local time.

use wasm_bindgen::JsCast;

/// The browser's IANA timezone (e.g. `"America/New_York"`); `None` without Intl.
pub fn browser_timezone() -> Option<String> {
    let result = js_sys::eval("Intl.DateTimeFormat().resolvedOptions().timeZone").ok()?;
    let tz: String = result.dyn_into::<js_sys::JsString>().ok()?.into();
    (!tz.is_empty()).then_some(tz)
}
