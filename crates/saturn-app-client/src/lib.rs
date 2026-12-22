pub mod canvas;
pub mod dom;
pub mod scenes;
pub mod surfaces;
pub mod ui;
pub mod work_graph;

/// (Native WebKit window, native macOS window).
pub fn desktop_platform() -> (bool, bool) {
    #[cfg(target_arch = "wasm32")]
    if let Some(ua) = web_sys::window().and_then(|w| w.navigator().user_agent().ok()) {
        let desktop = ua
            .split_ascii_whitespace()
            .any(|part| part == "SaturnDesktop/1");
        return (desktop, desktop && ua.contains("Macintosh"));
    }
    (false, false)
}
