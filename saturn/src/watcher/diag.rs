//! Credential scrubbing + truncation for persisted watcher diagnostics.
//!
//! Everything that lands in `last_poll_output` / `last_errors` passes
//! through here first — those fields are visible canvas-wide via
//! `list_watchers`, so injected credential plaintext must never reach
//! them.

/// Cap for `last_poll_output`; lets agents self-diagnose stalls via
/// `list_watchers`. 2 KiB: fits a `getUpdates` body without bloating the row.
pub(super) const LAST_POLL_OUTPUT_CAP: usize = 2048;

/// Pre-scrub byte cap: bounds worst-case CPU of the O(n*m) credential scrub
/// against adversarial `poll_command` output. 256 KiB safely exceeds both
/// realistic output and any credential, so nothing straddles the boundary.
const MAX_SCRUB_INPUT_BYTES: usize = 256 * 1024;

/// Minimum credential length to scrub; short values (e.g. `"the"`, `"api"`)
/// would mass-replace and garble output. 8 is a safe floor below any real secret.
const MIN_SCRUB_PLAINTEXT_LEN: usize = 8;

/// Replaces each credential plaintext with `[REDACTED:<env_name>]` so an
/// echoing `poll_command` can't leak secrets into `list_watchers`. Skips values
/// below `MIN_SCRUB_PLAINTEXT_LEN`; longest-first sort avoids partial-redacting prefixes.
pub(super) fn scrub_credentials_str(s: &str, credentials: &[(String, String)]) -> String {
    if credentials.is_empty() {
        return s.to_string();
    }
    // Sort longest-first so a longer credential is redacted before a shorter prefix of it.
    let mut sorted: Vec<&(String, String)> = credentials.iter().collect();
    sorted.sort_by_key(|(_, plain)| std::cmp::Reverse(plain.len()));
    let mut out = s.to_string();
    for (name, plain) in sorted {
        if plain.len() < MIN_SCRUB_PLAINTEXT_LEN {
            continue;
        }
        out = out.replace(plain.as_str(), &format!("[REDACTED:{}]", name));
    }
    out
}

/// Caps raw bytes at `MAX_SCRUB_INPUT_BYTES` before utf8-lossy conversion,
/// bounding pre-scrub CPU on an adversarial multi-MB poll_command.
fn cap_and_lossy(bytes: &[u8]) -> String {
    let capped = &bytes[..bytes.len().min(MAX_SCRUB_INPUT_BYTES)];
    String::from_utf8_lossy(capped).into_owned()
}

/// Truncates captured stdout for `last_poll_output`: scrub credentials first
/// (secrets never reach the DB), then head-truncate to `LAST_POLL_OUTPUT_CAP`
/// at a char boundary; `cap_and_lossy` pre-bounds bytes so a multi-MB poll can't pin CPU.
pub(super) fn truncate_for_diag(bytes: &[u8], credentials: &[(String, String)]) -> String {
    let lossy = cap_and_lossy(bytes);
    let s = scrub_credentials_str(&lossy, credentials);
    if s.len() <= LAST_POLL_OUTPUT_CAP {
        return s;
    }
    let mut boundary = LAST_POLL_OUTPUT_CAP;
    while boundary > 0 && !s.is_char_boundary(boundary) {
        boundary -= 1;
    }
    let mut head = s[..boundary].to_string();
    head.push_str("\n... [truncated]");
    head
}

/// Combines stdout + stderr for an error-outcome `last_poll_output` (a script
/// may progress on stdout, fail on stderr); each section is labeled, truncated + scrubbed.
pub(super) fn combine_stdio_for_diag(
    stdout: &[u8],
    stderr: &[u8],
    credentials: &[(String, String)],
) -> String {
    let so = truncate_for_diag(stdout, credentials);
    let se = truncate_for_diag(stderr, credentials);
    format!("--- stdout ---\n{}\n--- stderr ---\n{}", so, se)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scrub_credentials_str_replaces_known_values_with_redacted_label() {
        let creds = vec![
            ("BOT_TOKEN".to_string(), "12345:abcdef-secret".to_string()),
            ("API_KEY".to_string(), "sk-xyz789".to_string()),
        ];
        let raw = "Headers: Bearer 12345:abcdef-secret\nApi: sk-xyz789\n";
        let scrubbed = scrub_credentials_str(raw, &creds);
        assert!(scrubbed.contains("[REDACTED:BOT_TOKEN]"));
        assert!(scrubbed.contains("[REDACTED:API_KEY]"));
        assert!(!scrubbed.contains("12345:abcdef-secret"));
        assert!(!scrubbed.contains("sk-xyz789"));
    }

    #[test]
    fn scrub_credentials_str_is_noop_when_credentials_empty() {
        let raw = "no secrets here";
        let scrubbed = scrub_credentials_str(raw, &[]);
        assert_eq!(scrubbed, raw);
    }

    #[test]
    fn scrub_credentials_str_skips_plaintext_below_min_floor() {
        // Below-floor plaintext skipped (MIN_SCRUB_PLAINTEXT_LEN) to avoid garbled output.
        for short in ["", "a", "abc", "12345", "1234567"] {
            let creds = vec![("KEY".to_string(), short.to_string())];
            let raw = format!("banana split for {} eaters", short);
            let scrubbed = scrub_credentials_str(&raw, &creds);
            assert_eq!(
                scrubbed,
                raw,
                "len-{} plaintext must be skipped",
                short.len()
            );
        }
    }

    #[test]
    fn scrub_credentials_str_scrubs_at_min_floor_length() {
        // Inverse of the skip test: exactly-floor-length (8 char) plaintext gets scrubbed.
        let creds = vec![("KEY".to_string(), "ABCDEFGH".to_string())];
        let raw = "found ABCDEFGH in the headers";
        let scrubbed = scrub_credentials_str(raw, &creds);
        assert!(scrubbed.contains("[REDACTED:KEY]"));
        assert!(!scrubbed.contains("ABCDEFGH"));
    }

    #[test]
    fn scrub_credentials_str_sorts_by_length_to_avoid_prefix_overlap() {
        // A prefix of B first leaves B's suffix exposed; sorted longest-first avoids it.
        let creds = vec![
            ("SHORT".to_string(), "prefix-12".to_string()), // 9 chars, prefix
            ("LONG".to_string(), "prefix-12-suffix-secret".to_string()), // 23 chars
        ];
        let raw = "found prefix-12-suffix-secret in the body";
        let scrubbed = scrub_credentials_str(raw, &creds);
        assert!(scrubbed.contains("[REDACTED:LONG]"));
        assert!(!scrubbed.contains("prefix-12-suffix-secret"));
        // The shorter credential alone still gets redacted correctly.
        let raw2 = "isolated prefix-12 here, and prefix-12-suffix-secret there";
        let scrubbed2 = scrub_credentials_str(raw2, &creds);
        assert!(scrubbed2.contains("[REDACTED:LONG]"));
        assert!(scrubbed2.contains("[REDACTED:SHORT]"));
    }

    #[test]
    fn truncate_for_diag_scrubs_before_truncating() {
        let creds = vec![("TOKEN".to_string(), "very-secret-value".to_string())];
        let raw = b"echo: very-secret-value";
        let out = truncate_for_diag(raw, &creds);
        assert!(out.contains("[REDACTED:TOKEN]"));
        assert!(!out.contains("very-secret-value"));
    }

    #[test]
    fn truncate_for_diag_preserves_cap_post_scrub() {
        // Post-scrub output still capped at LAST_POLL_OUTPUT_CAP + "[truncated]" marker.
        let big: Vec<u8> = std::iter::repeat_n(b'x', 5000).collect();
        let out = truncate_for_diag(&big, &[]);
        assert!(out.len() <= LAST_POLL_OUTPUT_CAP + "\n... [truncated]".len());
        assert!(out.ends_with("[truncated]"));
    }

    #[test]
    fn combine_stdio_for_diag_scrubs_both_streams() {
        let creds = vec![("TOKEN".to_string(), "leaked-token-123".to_string())];
        let stdout = b"progress: leaked-token-123 working";
        let stderr = b"error: tried leaked-token-123 against API";
        let combined = combine_stdio_for_diag(stdout, stderr, &creds);
        assert!(combined.contains("[REDACTED:TOKEN]"));
        assert!(!combined.contains("leaked-token-123"));
    }

    /// Regression: a multi-byte char straddling `LAST_POLL_OUTPUT_CAP` panicked
    /// via `&s[..CAP]` at a non-boundary index; now walks back to a valid UTF-8 boundary.
    #[test]
    fn truncate_for_diag_does_not_panic_on_multibyte_char_at_cap_boundary() {
        // "🦀" (4 bytes) is placed so its bytes straddle the cap boundary.
        let pad = "x".repeat(LAST_POLL_OUTPUT_CAP - 2);
        let mut input = pad.into_bytes();
        input.extend_from_slice("🦀".as_bytes()); // 4 bytes, starts at CAP-2
        input.extend_from_slice(b"trailing");

        let out = truncate_for_diag(&input, &[]);
        assert!(out.len() <= LAST_POLL_OUTPUT_CAP + "\n... [truncated]".len());
        assert!(out.ends_with("[truncated]"));
        // Valid UTF-8 is guaranteed by String; this just documents the contract.
        let _ = out.as_str();
    }

    /// Locks `MAX_SCRUB_INPUT_BYTES` via the extracted helper — testing
    /// `cap_and_lossy` directly observes the cap firing, unlike via `truncate_for_diag`.
    #[test]
    fn cap_and_lossy_bounds_huge_input_at_max_scrub_input_bytes() {
        let huge: Vec<u8> = std::iter::repeat_n(b'x', 4 * MAX_SCRUB_INPUT_BYTES).collect();
        let out = cap_and_lossy(&huge);
        // Cap enforced — bytes-in is 1 MiB, bytes-out is 256 KiB.
        assert_eq!(out.len(), MAX_SCRUB_INPUT_BYTES);
    }

    #[test]
    fn cap_and_lossy_passes_through_small_input_unchanged() {
        let small = b"hello world";
        let out = cap_and_lossy(small);
        assert_eq!(out.as_bytes(), small);
    }
}
