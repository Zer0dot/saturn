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

/// Truncate text to max_len characters, appending "..." if truncated.
pub fn truncate_text(text: &str, max_len: usize) -> String {
    if text.len() <= max_len {
        text.to_string()
    } else {
        format!("{}...", &text[..max_len])
    }
}
