//! Credential scrubbing + truncation for persisted watcher diagnostics.
//!
//! Everything that lands in `last_poll_output` / `last_errors` passes
//! through here first — those fields are visible canvas-wide via
//! `list_watchers`, so injected credential plaintext must never reach
//! them.

/// Cap for `last_poll_output` (a per-poll diagnostic stored in the watcher
/// config so agents can self-diagnose silent stalls via `list_watchers`).
/// 2 KiB head — enough for a Telegram `getUpdates` body or a few non-fire
/// status lines, small enough not to bloat the integration row.
pub(super) const LAST_POLL_OUTPUT_CAP: usize = 2048;

/// Pre-scrub byte cap. Bounds the worst-case CPU work of the credential
/// scrub when an adversarial `poll_command` spews MBs (e.g. `yes | head -c 100M`)
/// — `scrub_credentials_str` is O(n*m) per credential. 256 KiB is far above
/// any realistic poll output (Telegram getUpdates tops out ~50 KiB; webhook
/// echoes are smaller) but still safely above the largest plausible single
/// credential, so a credential straddling the byte boundary can't leak
/// through partial-replace.
const MAX_SCRUB_INPUT_BYTES: usize = 256 * 1024;

/// Minimum credential length we'll scrub. Real secrets (Telegram bot tokens,
/// OpenAI keys, GitHub PATs) are 30+ chars; an operator who configures a
/// 7-char "credential" almost certainly typed something wrong, and scrubbing
/// short common-English-word values (`"the"`, `"and"`, `"api"`) would mass-
/// replace and garble the entire diagnostic output. 8 is a safe floor:
/// shorter than any legit modern secret, longer than common english tokens.
const MIN_SCRUB_PLAINTEXT_LEN: usize = 8;

/// Replace each injected credential plaintext with `[REDACTED:<env_name>]`
/// in a string before it lands in a persisted diagnostic field (last_poll_output,
/// last_errors). The watcher injects decrypted credentials as env vars at poll
/// time; an agent's `poll_command="printenv"` (or any script that echoes its
/// env) would otherwise land the plaintext in `integrations.config` — visible
/// across the canvas via `list_watchers`. Literal `str::replace`, no regex.
///
/// Defensive properties:
/// - Skips credentials shorter than `MIN_SCRUB_PLAINTEXT_LEN` (see above).
/// - Sorts credentials by length descending so a credential that is a strict
///   prefix of another (vanishingly unlikely with real secrets, but possible
///   with operator-misconfigured values) doesn't partial-redact the longer one.
pub(super) fn scrub_credentials_str(s: &str, credentials: &[(String, String)]) -> String {
    if credentials.is_empty() {
        return s.to_string();
    }
    // Sort by plaintext length descending. If credentials A="prefix-secret"
    // and B="prefix" both exist, processing A first replaces the whole
    // longer match; processing B first would replace only "prefix" inside A
    // and leave "-secret" leaking.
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

/// Cap raw bytes at `MAX_SCRUB_INPUT_BYTES` before utf8-lossy conversion.
/// Bounds the pre-scrub CPU work of [`truncate_for_diag`] when an adversarial
/// poll_command spews megabytes. Extracted so the cap-firing behavior is
/// directly unit-testable (the post-truncate `LAST_POLL_OUTPUT_CAP` would
/// hide whether the byte cap actually fired).
fn cap_and_lossy(bytes: &[u8]) -> String {
    let capped = &bytes[..bytes.len().min(MAX_SCRUB_INPUT_BYTES)];
    String::from_utf8_lossy(capped).into_owned()
}

/// Truncate a captured byte stream (typically stdout) for the `last_poll_output`
/// diagnostic field. Scrubs injected credential plaintext BEFORE truncation so
/// secret bytes never reach the DB column. Lossy UTF-8 conversion + head-truncate
/// to `LAST_POLL_OUTPUT_CAP` with an explicit `... [truncated]` marker so agents
/// reading via `list_watchers` can tell the cap was hit. Pass `&[]` when no
/// credentials are in scope (e.g. early credential-resolution failure paths).
///
/// Two guards beyond the obvious truncate:
///
/// 1. Cap raw bytes at `MAX_SCRUB_INPUT_BYTES` (via [`cap_and_lossy`]) so an
///    adversarial multi-MB poll output doesn't pin the scrub for seconds.
/// 2. Walk back from `LAST_POLL_OUTPUT_CAP` to the nearest UTF-8 char boundary
///    before slicing. Lossy conversion produces valid UTF-8 but multi-byte chars
///    (CJK, emoji, even the `U+FFFD` replacement = 3 bytes) can straddle the
///    cap and `&s[..CAP]` would panic on a non-boundary index.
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

/// Combine stdout + stderr for an error-outcome `last_poll_output` so the
/// agent sees both streams (a script may write progress to stdout and the
/// failure reason to stderr). Each section is labeled and head-truncated,
/// with credential plaintext scrubbed before truncation.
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
        // Locks `MIN_SCRUB_PLAINTEXT_LEN`: any plaintext shorter than the
        // floor is silently skipped so common english tokens accidentally
        // configured as credentials don't garble natural-language output.
        // Real credentials (30+ chars) are unaffected.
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
        // Inverse of the skip test: a plaintext at exactly the floor
        // (8 chars) DOES get scrubbed. Locks the boundary so a future
        // tightening (e.g. raising the floor) trips this test.
        let creds = vec![("KEY".to_string(), "ABCDEFGH".to_string())];
        let raw = "found ABCDEFGH in the headers";
        let scrubbed = scrub_credentials_str(raw, &creds);
        assert!(scrubbed.contains("[REDACTED:KEY]"));
        assert!(!scrubbed.contains("ABCDEFGH"));
    }

    #[test]
    fn scrub_credentials_str_sorts_by_length_to_avoid_prefix_overlap() {
        // If credential A is a strict prefix of credential B, processing A
        // first would partial-redact B (leaving the B-only suffix exposed).
        // Sort-by-length-desc processes B first → both correctly redacted.
        let creds = vec![
            ("SHORT".to_string(), "prefix-12".to_string()), // 9 chars, prefix
            ("LONG".to_string(), "prefix-12-suffix-secret".to_string()), // 23 chars
        ];
        let raw = "found prefix-12-suffix-secret in the body";
        let scrubbed = scrub_credentials_str(raw, &creds);
        assert!(scrubbed.contains("[REDACTED:LONG]"));
        assert!(!scrubbed.contains("prefix-12-suffix-secret"));
        // The standalone shorter credential is also handled correctly when
        // it appears OUTSIDE the longer one's bytes.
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
        // Long output post-scrub still capped at LAST_POLL_OUTPUT_CAP +
        // a "[truncated]" marker. Locks the head-truncate behavior.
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

    /// Regression: a multi-byte char (e.g. `U+FFFD` = 3 bytes, or any emoji /
    /// CJK glyph) straddling `LAST_POLL_OUTPUT_CAP` used to panic via
    /// `&s[..CAP]` slicing at a non-char-boundary index. Now walks back to
    /// the nearest valid UTF-8 boundary.
    #[test]
    fn truncate_for_diag_does_not_panic_on_multibyte_char_at_cap_boundary() {
        // Construct input where a 4-byte emoji ("🦀" = 4 bytes) lands so its
        // bytes span byte 2047/2048/2049/2050 of the lossy String.
        let pad = "x".repeat(LAST_POLL_OUTPUT_CAP - 2);
        let mut input = pad.into_bytes();
        input.extend_from_slice("🦀".as_bytes()); // 4 bytes, starts at CAP-2
        input.extend_from_slice(b"trailing");

        let out = truncate_for_diag(&input, &[]);
        assert!(out.len() <= LAST_POLL_OUTPUT_CAP + "\n... [truncated]".len());
        assert!(out.ends_with("[truncated]"));
        // The output must be valid UTF-8 — String guarantees that, but the
        // assertion documents the contract.
        let _ = out.as_str();
    }

    /// Locks `MAX_SCRUB_INPUT_BYTES` directly via the extracted helper.
    /// Previously a `truncate_for_diag` test asserted only the final post-
    /// truncate size, which the pre-fix code also satisfied → didn't lock
    /// the byte-cap regression. Testing `cap_and_lossy` separately observes
    /// the cap firing.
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
