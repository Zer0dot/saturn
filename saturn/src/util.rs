//! Small cross-cutting utilities.

/// Truncate at a UTF-8 char boundary (never mid-character), appending `…` if cut.
pub fn truncate(s: &str, max_len: usize) -> String {
    if s.len() <= max_len {
        return s.to_string();
    }
    let boundary = s
        .char_indices()
        .nth(max_len)
        .map(|(i, _)| i)
        .unwrap_or(s.len());
    format!("{}…", &s[..boundary])
}
