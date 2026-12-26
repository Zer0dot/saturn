/// Unix seconds now.
pub fn now_secs() -> i64 {
    (crate::models::history_now_ms() / 1000) as i64
}

/// First 8 chars of an id, enough to tell UUIDs apart.
pub fn short_id(id: &str) -> &str {
    id.char_indices().nth(8).map_or(id, |(end, _)| &id[..end])
}

/// Format a timestamp as relative time ("2s ago", "5m ago", etc.)
pub fn relative_time(timestamp: f64) -> String {
    let now = js_sys::Date::now() / 1000.0;
    let diff = (now - timestamp).max(0.0);

    if diff < 60.0 {
        format!("{}s ago", diff as u64)
    } else if diff < 3600.0 {
        format!("{}m ago", (diff / 60.0) as u64)
    } else if diff < 86400.0 {
        format!("{}h ago", (diff / 3600.0) as u64)
    } else {
        format!("{}d ago", (diff / 86400.0) as u64)
    }
}

/// Countdown string for a future timestamp, e.g. "in 2h 14m" or "passed Xs ago".
pub fn relative_future(timestamp: f64) -> String {
    let now = js_sys::Date::now() / 1000.0;
    let diff = timestamp - now;
    if diff <= 0.0 {
        return format!("passed {}", relative_time(timestamp));
    }
    if diff < 60.0 {
        return format!("in {}s", diff as u64);
    }
    if diff < 3600.0 {
        return format!("in {}m", (diff / 60.0) as u64);
    }
    if diff < 86400.0 {
        let h = (diff / 3600.0) as u64;
        let m = ((diff % 3600.0) / 60.0) as u64;
        if m == 0 {
            format!("in {h}h")
        } else {
            format!("in {h}h {m}m")
        }
    } else {
        let d = (diff / 86400.0) as u64;
        let h = ((diff % 86400.0) / 3600.0) as u64;
        if h == 0 {
            format!("in {d}d")
        } else {
            format!("in {d}d {h}h")
        }
    }
}

/// Format an epoch second as absolute local time via the browser's locale.
pub fn format_local_datetime(timestamp: f64) -> String {
    let date = js_sys::Date::new(&wasm_bindgen::JsValue::from_f64(timestamp * 1000.0));
    date.to_locale_string("en-US", &local_datetime_options())
        .into()
}

pub(crate) fn local_datetime_options() -> js_sys::Object {
    let opts = js_sys::Object::new();
    let _ = js_sys::Reflect::set(&opts, &"weekday".into(), &"short".into());
    let _ = js_sys::Reflect::set(&opts, &"month".into(), &"short".into());
    let _ = js_sys::Reflect::set(&opts, &"day".into(), &"numeric".into());
    let _ = js_sys::Reflect::set(&opts, &"hour".into(), &"numeric".into());
    let _ = js_sys::Reflect::set(&opts, &"minute".into(), &"2-digit".into());
    opts
}

pub fn format_file_size(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    }
}

/// Map a wire-level callback failure reason to user-friendly text; shared by
/// user-asker and agent-asker handlers. Unknown reasons pass through verbatim.
pub fn friendly_callback_reason(reason: &str) -> &str {
    match reason {
        "responder_terminated" => "agent terminated before answering",
        "asker_terminated" => "asker terminated before the answer arrived",
        "message_deleted" => "question was cancelled before the agent picked it up",
        "Message deleted before processing" => {
            "question was cancelled before the agent picked it up"
        }
        "timeout" => "timed out waiting for the agent",
        other => other,
    }
}

/// Short SSE connection-state label for Settings; `connected` wins over `reconnecting`.
pub fn connection_status_label(connected: bool, reconnecting: bool) -> &'static str {
    if connected {
        "SSE OK"
    } else if reconnecting {
        "RECONNECTING"
    } else {
        "DISCONNECTED"
    }
}

/// Saturn semantic dot color for SSE state: green/amber/orange.
pub fn connection_dot_color(connected: bool, reconnecting: bool) -> &'static str {
    if connected {
        "#5ec27a"
    } else if reconnecting {
        "#e89a3c"
    } else {
        "#ff9a3c"
    }
}

/// SSE "last event" time label: relative time, or lowercase "never".
pub fn last_event_label(last_event_at: Option<f64>) -> String {
    match last_event_at {
        Some(ts) => relative_time(ts),
        None => "never".to_string(),
    }
}

/// Truncate text to max_len characters, appending "..." if truncated.
pub fn truncate_text(text: &str, max_len: usize) -> String {
    match text.char_indices().nth(max_len) {
        Some((end, _)) => format!("{}...", &text[..end]),
        None => text.to_string(),
    }
}

/// A runtime notice without the tags that mark it for the model.
pub fn untagged(notice: &str) -> &str {
    let mut text = notice.trim();
    while let Some(rest) = ["[runtime]", "[SYSTEM NOTICE]"]
        .iter()
        .find_map(|tag| text.strip_prefix(tag))
    {
        text = rest.trim_start();
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_id_takes_up_to_eight_chars() {
        assert_eq!(short_id("d1d9ac76-572b-4042-ba8d-234a84c53767"), "d1d9ac76");
        assert_eq!(short_id("abc"), "abc");
        assert_eq!(short_id(""), "");
        assert_eq!(short_id("ééééééééé"), "éééééééé");
    }

    #[test]
    fn connection_label_and_color() {
        for (connected, reconnecting, label, color) in [
            (true, false, "SSE OK", "#5ec27a"),
            (true, true, "SSE OK", "#5ec27a"),
            (false, true, "RECONNECTING", "#e89a3c"),
            (false, false, "DISCONNECTED", "#ff9a3c"),
        ] {
            assert_eq!(connection_status_label(connected, reconnecting), label);
            assert_eq!(connection_dot_color(connected, reconnecting), color);
        }
    }

    #[test]
    fn last_event_label_never_is_lowercase() {
        assert_eq!(last_event_label(None), "never");
    }

    #[test]
    fn untagged_strips_only_leading_tags() {
        for (text, expected) in [
            ("[runtime] Your tools changed.", "Your tools changed."),
            ("[SYSTEM NOTICE] Renamed.", "Renamed."),
            ("[runtime] [SYSTEM NOTICE] Renamed.", "Renamed."),
            ("Renamed to [runtime] x", "Renamed to [runtime] x"),
        ] {
            assert_eq!(untagged(text), expected, "{text:?}");
        }
    }

    #[test]
    fn truncate_text_cuts_on_char_boundaries() {
        for (text, max, expected) in [
            ("abc", 3, "abc"),
            ("abcd", 3, "abc..."),
            ("héllo wörld", 7, "héllo w..."),
            ("日本語テキスト", 2, "日本..."),
            ("abc", 0, "..."),
            ("", 0, ""),
        ] {
            assert_eq!(truncate_text(text, max), expected, "{text:?} {max}");
        }
    }
}
