//! Scrub sensitive entries from `/proc/<pid>/environ` after Saturn reads them.
//!
//! **Why this can't be done with `std::env::remove_var`:** `unsetenv(3)` only
//! mutates libc's heap-managed `environ` array — the kernel reads
//! `/proc/<pid>/environ` from `mm->env_start..env_end`, which is the
//! initial stack-allocated env block set at `execve()` time and never
//! touched by `unsetenv`. After `std::env::remove_var("SATURN_CREDENTIALS__KEY")`,
//! `cat /proc/<our-pid>/environ` still prints the secret.
//!
//! **The threat model this closes:** Crit #4's sudoers scope-down kills the
//! trivial `sudo cat /proc/1/environ` bypass, but the residual escape via
//! `sudo dpkg -i <maliciously-built>.deb` (and the apt/npm/pip variants)
//! runs a maintainer script as root which can still read Saturn's environ.
//! Scrubbing the env block in-place means even root-inside-container sees
//! an empty `SATURN_*` slot.
//!
//! **What we actually do:** parse `/proc/self/stat` to find `env_start` and
//! `env_end`, walk the NUL-separated `KEY=VALUE` entries in that range, and
//! zero each entry whose key starts with one of the supplied prefixes. The
//! memory is in the process's own writable stack region; libc's `environ`
//! array still holds pointers into the zeroed entries, so subsequent
//! `getenv("SATURN_*")` calls return empty (intentional — Saturn has already
//! read what it needs).
//!
//! **Linux-only.** Non-Linux platforms have no `/proc/<pid>/environ` to
//! leak through; this module's `scrub_env_block_by_prefix` is a no-op
//! there. The documented threat model (Docker container with agent root
//! escape via package-manager hooks) only exists on Linux.
//!
//! **Soundness:** call this BEFORE any thread is spawned. The scrub
//! mutates memory shared with libc's `environ` array; concurrent
//! `getenv` walks during the write are undefined behavior. Saturn startup
//! is single-threaded at the call site (before tokio's runtime starts),
//! so the window is safe.

/// Walk a NUL-separated `KEY=VALUE` env block and zero any entry whose key
/// starts with one of `prefixes`. Returns the number of entries scrubbed.
///
/// Entries without a `=` (malformed, but legal as bytes) match by the full
/// entry as the key. The byte buffer is mutated in place.
///
/// Public-in-crate for unit testing on synthetic buffers; production callers
/// reach this via [`scrub_env_block_by_prefix`].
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
        let key = std::str::from_utf8(&block[cursor..key_end]).unwrap_or("");
        if prefixes.iter().any(|p| key.starts_with(p)) {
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
    /// Parse `env_start`/`env_end` from `/proc/self/stat`. On Linux 6.x these
    /// are fields 50 and 51 (1-indexed from line start, including `pid` and
    /// `comm`). Older kernels emit the same fields at the same positions —
    /// the values come last and the field count was extended over time.
    pub(super) fn parse_env_range() -> Option<(usize, usize)> {
        let stat = std::fs::read_to_string("/proc/self/stat").ok()?;
        // Skip past the `comm` field (which can contain spaces and parens)
        // by anchoring on the LAST `)` in the line.
        let close = stat.rfind(')')?;
        let rest = stat.get(close + 2..)?;
        let fields: Vec<&str> = rest.split_whitespace().collect();
        // After `comm`, fields are 1-indexed starting at field 3 (state).
        // env_start = field 50 → rest index 47; env_end = field 51 → rest index 48.
        let env_start: usize = fields.get(47)?.parse().ok()?;
        let env_end: usize = fields.get(48)?.parse().ok()?;
        if env_start >= env_end {
            return None;
        }
        Some((env_start, env_end))
    }
}

/// Scrub `KEY=VALUE` entries from this process's `/proc/<pid>/environ` where
/// `KEY` matches one of `prefixes`. Returns the count of entries scrubbed,
/// or an error string if `/proc/self/stat` couldn't be parsed.
///
/// **Linux only.** On other platforms this is a no-op returning `Ok(0)`,
/// since the leak surface this addresses (`/proc/<pid>/environ` readable
/// by a root-escalated agent inside the container) is Linux-specific.
///
/// **Single-threaded contract.** Must run before any thread is spawned and
/// before any code that might call `getenv` concurrently. The memory the
/// scrub mutates is shared with libc's `environ` pointers.
pub fn scrub_env_block_by_prefix(prefixes: &[&str]) -> Result<usize, String> {
    #[cfg(target_os = "linux")]
    {
        let (start, end) = linux::parse_env_range()
            .ok_or_else(|| "could not parse env range from /proc/self/stat".to_string())?;
        // SAFETY: env_start..env_end is in this process's writable stack
        // region (set by execve to hold the initial environment). The slice
        // is used only in-process to zero bytes — no aliasing concern beyond
        // the libc/environ race the caller is responsible for avoiding.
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

    /// On Linux, calling `scrub_env_block_by_prefix` against the actual
    /// process env block returns Ok and an entry-count. We can't assert
    /// specific keys are gone (the test process's env is operator-controlled)
    /// but we can lock the round-trip: parse succeeds, write succeeds, no
    /// panic, no UB. Smoke test only.
    #[cfg(target_os = "linux")]
    #[test]
    fn scrub_against_real_proc_self_stat_succeeds() {
        // Use a sentinel prefix that won't match any real env var so this
        // test doesn't disrupt other parallel tests' env-dependent setup.
        let result = scrub_env_block_by_prefix(&["SATURN_SCRUB_NEVER_MATCHED_PREFIX_"]);
        assert!(
            result.is_ok(),
            "scrub should succeed against /proc/self: {:?}",
            result
        );
        assert_eq!(result.unwrap(), 0);
    }
}
