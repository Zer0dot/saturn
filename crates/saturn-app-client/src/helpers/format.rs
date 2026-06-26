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

/// Render a future timestamp as a countdown ("in 2h 14m", "now", or
/// "passed Xs ago" if already in the past).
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

/// Format an epoch second as the user's local-tz absolute time
/// (e.g. "Mon, May 5, 2:30 PM"). Uses the browser's locale settings.
pub fn format_local_datetime(timestamp: f64) -> String {
    let date = js_sys::Date::new(&wasm_bindgen::JsValue::from_f64(timestamp * 1000.0));
    let opts = js_sys::Object::new();
    let _ = js_sys::Reflect::set(&opts, &"weekday".into(), &"short".into());
    let _ = js_sys::Reflect::set(&opts, &"month".into(), &"short".into());
    let _ = js_sys::Reflect::set(&opts, &"day".into(), &"numeric".into());
    let _ = js_sys::Reflect::set(&opts, &"hour".into(), &"numeric".into());
    let _ = js_sys::Reflect::set(&opts, &"minute".into(), &"2-digit".into());
    date.to_locale_string("en-US", &opts).into()
}

/// Format a byte count as a human-readable size string.
pub fn format_file_size(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    }
}

/// Map a wire-level callback failure reason code to user-friendly text.
/// Used by both user-asker (`user.callback_failed`) and agent-asker
/// (`callback.failed`) handlers so failure copy is consistent.
/// Unknown reasons fall through verbatim — better than swallowing.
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

/// Short status label for the SSE connection state shown in Settings.
/// `connected` wins over `reconnecting`; a disconnected-but-not-yet-retrying
/// state reads as DISCONNECTED.
pub fn connection_status_label(connected: bool, reconnecting: bool) -> &'static str {
    if connected {
        "SSE OK"
    } else if reconnecting {
        "RECONNECTING"
    } else {
        "DISCONNECTED"
    }
}

/// Saturn semantic dot color for the SSE connection state:
/// --good (connected), --amber (reconnecting), --hot (disconnected).
pub fn connection_dot_color(connected: bool, reconnecting: bool) -> &'static str {
    if connected {
        "#5ec27a"
    } else if reconnecting {
        "#e89a3c"
    } else {
        "#ff9a3c"
    }
}

/// Label for the SSE "last event" time in Settings: relative time when an
/// event has been seen, lowercase "never" otherwise.
pub fn last_event_label(last_event_at: Option<f64>) -> String {
    match last_event_at {
        Some(ts) => relative_time(ts),
        None => "never".to_string(),
    }
}

/// Truncate text to max_len characters, appending "..." if truncated.
pub fn truncate_text(text: &str, max_len: usize) -> String {
    if text.chars().count() <= max_len {
        text.to_string()
    } else {
        let end = text
            .char_indices()
            .nth(max_len)
            .map(|(i, _)| i)
            .unwrap_or(text.len());
        format!("{}...", &text[..end])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connected_label_and_color() {
        assert_eq!(connection_status_label(true, false), "SSE OK");
        assert_eq!(connection_status_label(true, true), "SSE OK");
        assert_eq!(connection_dot_color(true, false), "#5ec27a");
    }

    #[test]
    fn reconnecting_label_and_color() {
        assert_eq!(connection_status_label(false, true), "RECONNECTING");
        assert_eq!(connection_dot_color(false, true), "#e89a3c");
    }

    #[test]
    fn disconnected_label_and_color() {
        assert_eq!(connection_status_label(false, false), "DISCONNECTED");
        assert_eq!(connection_dot_color(false, false), "#ff9a3c");
    }

    #[test]
    fn last_event_label_never_is_lowercase() {
        assert_eq!(last_event_label(None), "never");
    }
}
