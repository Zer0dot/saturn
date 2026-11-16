//! Zero `SATURN_*` entries from `/proc/<pid>/environ` after Saturn reads them.
//!
//! `std::env::remove_var` clears libc's `environ` only; the kernel's
//! `/proc/<pid>/environ` (execve's stack env block) still leaks removed
//! vars to any reader (e.g. root via a package-manager hook). Linux-only —
//! call before any thread spawns, since concurrent `getenv` during the write is UB.

/// Zero any NUL-separated `KEY=VALUE` entry whose key starts with a prefix
/// (entries without `=` match by full entry); returns count scrubbed.
/// pub(crate): unit-tested directly; prod uses [`scrub_env_block_by_prefix`].
pub(crate) fn scrub_entries_in_block(block: &mut [u8], prefixes: &[&str]) -> usize {
    let mut scrubbed = 0;
    let mut cursor = 0;
    while cursor < block.len() {
        // Find this entry's NUL terminator (or the end of the block).
        let entry_end = block[cursor..]
            .iter()
            .position(|&b| b == 0)
            .map(|p| cursor + p)
            .unwrap_or(block.len());
        // Key is everything up to '=' (or the whole entry if no '=').
        let key_end = block[cursor..entry_end]
            .iter()
            .position(|&b| b == b'=')
            .map(|p| cursor + p)
            .unwrap_or(entry_end);
        // Byte-wise: a non-UTF-8 key must not dodge the scrub.
        let key = &block[cursor..key_end];
        if prefixes.iter().any(|p| key.starts_with(p.as_bytes())) {
            for b in &mut block[cursor..entry_end] {
                *b = 0;
            }
            scrubbed += 1;
        }
        cursor = entry_end + 1;
    }
    scrubbed
}

#[cfg(target_os = "linux")]
mod linux {
    /// Parse `env_start`/`env_end` from `/proc/self/stat` (fields 50/51,
    /// stable across kernel versions since new fields only ever append).
    pub(super) fn parse_env_range() -> Option<(usize, usize)> {
        let stat = std::fs::read_to_string("/proc/self/stat").ok()?;
        // Skip `comm` (can contain spaces/parens) by anchoring on the last `)`.
        let close = stat.rfind(')')?;
        let rest = stat.get(close + 2..)?;
        let fields: Vec<&str> = rest.split_whitespace().collect();
        // 1-indexed from field 3 after comm: env_start=50→idx47, env_end=51→idx48.
        let env_start: usize = fields.get(47)?.parse().ok()?;
        let env_end: usize = fields.get(48)?.parse().ok()?;
        if env_start >= env_end {
            return None;
        }
        Some((env_start, env_end))
    }
}

/// Scrub `KEY=VALUE` entries in `/proc/self/environ` matching `prefixes`;
/// returns entries scrubbed or an error if `/proc/self/stat` didn't parse.
/// No-op `Ok(0)` off Linux. **Call before any thread spawns** — mutates
/// memory shared with libc's `environ`; concurrent `getenv` is UB.
pub fn scrub_env_block_by_prefix(prefixes: &[&str]) -> Result<usize, String> {
    #[cfg(target_os = "linux")]
    {
        let (start, end) = linux::parse_env_range()
            .ok_or_else(|| "could not parse env range from /proc/self/stat".to_string())?;
        // SAFETY: env_start..env_end is this process's writable stack region
        // set by execve; used only to zero bytes in-process. Aliasing risk is
        // the libc/environ race, avoided by the single-threaded-caller contract.
        let block = unsafe { std::slice::from_raw_parts_mut(start as *mut u8, end - start) };
        Ok(scrub_entries_in_block(block, prefixes))
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = prefixes;
        Ok(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_block(entries: &[&str]) -> Vec<u8> {
        let mut out = Vec::new();
        for e in entries {
            out.extend_from_slice(e.as_bytes());
            out.push(0);
        }
        out
    }

    #[test]
    fn scrubs_matching_prefix_leaves_others_intact() {
        let mut block = make_block(&[
            "SATURN_CREDENTIALS__KEY=super-secret-32-byte-value-here",
            "PATH=/usr/bin:/bin",
            "SATURN_SESSION__SECRET=another-secret-value",
            "HOME=/workspace",
        ]);
        let scrubbed = scrub_entries_in_block(&mut block, &["SATURN_"]);
        assert_eq!(scrubbed, 2);
        let s = String::from_utf8_lossy(&block);
        assert!(!s.contains("super-secret-32-byte-value-here"));
        assert!(!s.contains("another-secret-value"));
        assert!(!s.contains("SATURN_CREDENTIALS__KEY"));
        assert!(!s.contains("SATURN_SESSION__SECRET"));
        // Non-SATURN_ entries untouched.
        assert!(s.contains("PATH=/usr/bin:/bin"));
        assert!(s.contains("HOME=/workspace"));
    }

    #[test]
    fn empty_prefix_list_scrubs_nothing() {
        let mut block = make_block(&["SATURN_CREDENTIALS__KEY=secret", "PATH=/bin"]);
        let scrubbed = scrub_entries_in_block(&mut block, &[]);
        assert_eq!(scrubbed, 0);
        let s = String::from_utf8_lossy(&block);
        assert!(s.contains("SATURN_CREDENTIALS__KEY=secret"));
    }

    #[test]
    fn multiple_prefixes_all_match() {
        let mut block = make_block(&[
            "SATURN_FOO=a",
            "ANTHROPIC_API_KEY=b",
            "PATH=c",
            "SATURN_BAR=d",
        ]);
        let scrubbed = scrub_entries_in_block(&mut block, &["SATURN_", "ANTHROPIC_"]);
        assert_eq!(scrubbed, 3);
        let s = String::from_utf8_lossy(&block);
        assert!(!s.contains("SATURN_FOO"));
        assert!(!s.contains("ANTHROPIC_API_KEY"));
        assert!(!s.contains("SATURN_BAR"));
        assert!(s.contains("PATH=c"));
    }

    #[test]
    fn handles_entry_without_equals_sign() {
        // Malformed but legal byte sequence — full entry treated as key.
        let mut block = make_block(&["SATURN_MALFORMED", "PATH=/bin"]);
        let scrubbed = scrub_entries_in_block(&mut block, &["SATURN_"]);
        assert_eq!(scrubbed, 1);
        let s = String::from_utf8_lossy(&block);
        assert!(!s.contains("SATURN_MALFORMED"));
        assert!(s.contains("PATH=/bin"));
    }

    #[test]
    fn handles_empty_block() {
        let mut block: Vec<u8> = Vec::new();
        let scrubbed = scrub_entries_in_block(&mut block, &["SATURN_"]);
        assert_eq!(scrubbed, 0);
    }

    #[test]
    fn prefix_match_does_not_match_substring() {
        let mut block = make_block(&[
            "MY_SATURN_KEY=should-stay", // contains SATURN_ but doesn't START with it
            "SATURN_KEY=should-go",
        ]);
        let scrubbed = scrub_entries_in_block(&mut block, &["SATURN_"]);
        assert_eq!(scrubbed, 1);
        let s = String::from_utf8_lossy(&block);
        assert!(s.contains("MY_SATURN_KEY=should-stay"));
        assert!(!s.contains("SATURN_KEY=should-go"));
    }

    #[test]
    fn scrubbed_entry_is_fully_zeroed_including_key() {
        let mut block = make_block(&["SATURN_SECRET=value"]);
        scrub_entries_in_block(&mut block, &["SATURN_"]);
        // Key + '=' + value all zeroed, separator NUL preserved.
        for &b in &block[..block.len() - 1] {
            assert_eq!(b, 0, "scrubbed entry should be all-zero bytes");
        }
    }

    mod props {
        use super::*;
        use proptest::prelude::*;

        const PREFIXES: &[&str] = &["SATURN_", "ANTHROPIC_", "S"];

        /// Keys skewed toward prefix hits and near-misses; bytes may be
        /// non-UTF-8 but never NUL (the entry separator).
        fn key() -> impl Strategy<Value = Vec<u8>> {
            let tail = proptest::collection::vec(1u8..=255, 0..6);
            let head = prop_oneof![
                Just(b"SATURN_".to_vec()),
                Just(b"ANTHROPIC_".to_vec()),
                Just(b"SATURN".to_vec()),
                Just(b"saturn_".to_vec()),
                Just(b"MY_SATURN_".to_vec()),
                Just(Vec::new()),
            ];
            (head, tail).prop_map(|(mut h, t)| {
                h.extend(t);
                h
            })
        }

        fn entry() -> impl Strategy<Value = (Vec<u8>, Option<Vec<u8>>)> {
            (
                key(),
                proptest::option::of(proptest::collection::vec(1u8..=255, 0..8)),
            )
        }

        proptest! {
            /// Oracle: an entry's key is its bytes before the first `=`; it is
            /// scrubbed iff that key starts with a prefix. Scrubbed entries
            /// become all-zero; everything else is byte-identical.
            #[test]
            fn scrub_zeroes_exactly_the_prefixed_entries(
                entries in proptest::collection::vec(entry(), 0..8),
                prefix_mask in 0u8..8,
                terminated in any::<bool>(),
            ) {
                let prefixes: Vec<&str> = PREFIXES
                    .iter()
                    .enumerate()
                    .filter(|(i, _)| prefix_mask & (1 << i) != 0)
                    .map(|(_, p)| *p)
                    .collect();
                let mut block = Vec::new();
                let mut expected = Vec::new();
                let mut hits = 0;
                for (i, (k, v)) in entries.iter().enumerate() {
                    let mut raw = k.clone();
                    if let Some(v) = v {
                        raw.push(b'=');
                        raw.extend(v);
                    }
                    let key_end = raw.iter().position(|&b| b == b'=').unwrap_or(raw.len());
                    let hit = prefixes.iter().any(|p| raw[..key_end].starts_with(p.as_bytes()));
                    hits += usize::from(hit);
                    expected.extend(if hit { vec![0; raw.len()] } else { raw.clone() });
                    block.extend(raw);
                    if terminated || i + 1 < entries.len() {
                        block.push(0);
                        expected.push(0);
                    }
                }
                let scrubbed = scrub_entries_in_block(&mut block, &prefixes);
                prop_assert_eq!(&block, &expected);
                prop_assert_eq!(scrubbed, hits);
                // Zeroed entries are empty keys: a rescrub finds nothing new.
                let snapshot = block.clone();
                prop_assert_eq!(scrub_entries_in_block(&mut block, &prefixes), 0);
                prop_assert_eq!(block, snapshot);
            }
        }
    }

    /// Smoke test: scrub against the real process env succeeds, no panic/UB.
    /// Can't assert specific keys gone (env is operator-controlled) — round-trip only.
    #[cfg(target_os = "linux")]
    #[test]
    fn scrub_against_real_proc_self_stat_succeeds() {
        // Sentinel prefix matches no real var — avoids disrupting parallel tests.
        let result = scrub_env_block_by_prefix(&["SATURN_SCRUB_NEVER_MATCHED_PREFIX_"]);
        assert!(
            result.is_ok(),
            "scrub should succeed against /proc/self: {:?}",
            result
        );
        assert_eq!(result.unwrap(), 0);
    }
}
