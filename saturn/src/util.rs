//! Small cross-cutting utilities. Each item should be tiny — if a util
//! grows bigger than ~30 LOC or accumulates non-trivial state, it
//! probably wants its own module.

/// Truncate a string at a UTF-8 character boundary, appending `…` if cut.
/// Used in log previews and SSE event payloads to bound output without
/// risking mid-character splits.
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
