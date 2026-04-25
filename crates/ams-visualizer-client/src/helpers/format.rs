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

/// Format a future timestamp as a countdown ("in 3m", "in 4h", "in 2d").
/// Negative diffs (timestamp already passed) clamp to "now".
pub fn relative_future(timestamp: f64) -> String {
    let now = js_sys::Date::now() / 1000.0;
    let diff = timestamp - now;
    if diff <= 0.0 {
        return "now".to_string();
    }
    if diff < 60.0 {
        format!("in {}s", diff as u64)
    } else if diff < 3600.0 {
        format!("in {}m", (diff / 60.0) as u64)
    } else if diff < 86400.0 {
        format!("in {}h", (diff / 3600.0) as u64)
    } else {
        format!("in {}d", (diff / 86400.0) as u64)
    }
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
