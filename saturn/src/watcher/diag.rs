//! Credential scrubbing + truncation for persisted watcher diagnostics.
//! `last_poll_output` and `last_errors` are visible canvas-wide via
//! `list_watchers`, so credential plaintext must never reach them.

/// Cap for `last_poll_output`; lets agents self-diagnose stalls via
/// `list_watchers`. 2 KiB: fits a `getUpdates` body without bloating the row.
pub(super) const LAST_POLL_OUTPUT_CAP: usize = 2048;

/// Intermediate diagnostic cap applied only after credential scrubbing.
const MAX_SCRUB_INPUT_BYTES: usize = 256 * 1024;

/// Minimum credential length to scrub; short values (e.g. `"the"`, `"api"`)
/// would mass-replace and garble output. 8 is a safe floor below any real secret.
const MIN_SCRUB_PLAINTEXT_LEN: usize = 8;

/// Replaces each credential plaintext with `[REDACTED:<env_name>]`, skipping
/// values shorter than `MIN_SCRUB_PLAINTEXT_LEN`.
pub(super) fn scrub_credentials_str(s: &str, credentials: &[(String, String)]) -> String {
    if credentials.is_empty() {
        return s.to_string();
    }
    // Longest first, so a credential's prefix cannot leave its suffix exposed.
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

fn truncate_utf8(mut value: String, cap: usize) -> String {
    value.truncate(value.floor_char_boundary(cap));
    value
}

/// Converts and scrubs the complete captured stream before the 256 KiB cut.
fn scrub_then_cap(bytes: &[u8], credentials: &[(String, String)]) -> String {
    let lossy = String::from_utf8_lossy(bytes);
    truncate_utf8(
        scrub_credentials_str(&lossy, credentials),
        MAX_SCRUB_INPUT_BYTES,
    )
}

/// Scrubs captured stdout before every cut, then caps persisted diagnostics.
pub(super) fn truncate_for_diag(bytes: &[u8], credentials: &[(String, String)]) -> String {
    let s = scrub_then_cap(bytes, credentials);
    if s.len() <= LAST_POLL_OUTPUT_CAP {
        return s;
    }
    let mut head = truncate_utf8(s, LAST_POLL_OUTPUT_CAP);
    head.push_str("\n... [truncated]");
    head
}

/// Labelled, scrubbed and truncated stdout + stderr for an error outcome.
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

    fn creds(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(name, plain)| (name.to_string(), plain.to_string()))
            .collect()
    }

    #[test]
    fn scrub_credentials_str_cases() {
        let both = [
            ("BOT_TOKEN", "12345:abcdef-secret"),
            ("API_KEY", "sk-xyz789"),
        ];
        // Longest first: the shorter credential is a prefix of the longer one.
        let nested = [("SHORT", "prefix-12"), ("LONG", "prefix-12-suffix-secret")];
        for (raw, pairs, expected) in [
            (
                "Headers: Bearer 12345:abcdef-secret\nApi: sk-xyz789\n",
                &both[..],
                "Headers: Bearer [REDACTED:BOT_TOKEN]\nApi: [REDACTED:API_KEY]\n",
            ),
            ("no secrets here", &[][..], "no secrets here"),
            (
                "found ABCDEFGH in the headers",
                &[("KEY", "ABCDEFGH")][..],
                "found [REDACTED:KEY] in the headers",
            ),
            (
                "isolated prefix-12 here, and prefix-12-suffix-secret there",
                &nested[..],
                "isolated [REDACTED:SHORT] here, and [REDACTED:LONG] there",
            ),
        ] {
            assert_eq!(scrub_credentials_str(raw, &creds(pairs)), expected);
        }
        // Values below the 8-char floor would garble output, so they stay.
        for short in ["", "a", "abc", "12345", "1234567"] {
            let raw = format!("banana split for {short} eaters");
            assert_eq!(scrub_credentials_str(&raw, &creds(&[("KEY", short)])), raw);
        }
    }

    #[test]
    fn diagnostics_scrub_before_every_cut() {
        let token = creds(&[("TOKEN", "leaked-token-123")]);
        let out = truncate_for_diag(b"echo: leaked-token-123", &token);
        assert_eq!(out, "echo: [REDACTED:TOKEN]");
        let combined = combine_stdio_for_diag(
            b"progress: leaked-token-123 working",
            b"error: tried leaked-token-123 against API",
            &token,
        );
        assert!(combined.contains("[REDACTED:TOKEN]"));
        assert!(!combined.contains("leaked-token-123"));

        let (prefix, suffix) = ("distinct-secret-prefix", "distinct-secret-suffix");
        let secret = format!("{prefix}{}{suffix}", "s".repeat(512));
        let mut raw = "x".repeat(MAX_SCRUB_INPUT_BYTES - prefix.len() / 2);
        raw.push_str(&secret);
        raw.push_str("tail");
        let out = scrub_then_cap(raw.as_bytes(), &[("GH_TOKEN".to_string(), secret)]);
        assert_eq!(out.len(), MAX_SCRUB_INPUT_BYTES);
        assert!(out.contains("[REDAC"));
        assert!(!out.contains(prefix));
        assert!(!out.contains(suffix));
        assert_eq!(scrub_then_cap(b"hello world", &[]), "hello world");
    }

    #[test]
    fn truncate_for_diag_caps_at_a_char_boundary() {
        let marker = "\n... [truncated]";
        // A 4-byte char straddling the cap must not panic the cut.
        let mut straddling = "x".repeat(LAST_POLL_OUTPUT_CAP - 2).into_bytes();
        straddling.extend_from_slice("🦀trailing".as_bytes());
        for input in [vec![b'x'; 5000], straddling] {
            let out = truncate_for_diag(&input, &[]);
            assert!(out.len() <= LAST_POLL_OUTPUT_CAP + marker.len());
            assert!(out.ends_with(marker));
        }
    }
}
