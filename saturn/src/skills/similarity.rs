//! Trigram-Jaccard similarity for skill duplicate detection.
//!
//! `create_skill` runs a description similarity check before writing so an
//! agent doesn't author a near-duplicate of an existing skill. We use character
//! trigrams (sliding 3-char windows over the normalized string) and Jaccard
//! overlap of the two trigram sets. Cheap and order-insensitive — at current
//! skill counts (<1000) the all-pairs comparison fits in memory trivially and
//! runs in microseconds.
//!
//! Normalization: lowercase + whitespace-collapse so "File a Bug" and
//! "file  a   bug" compare identically. Strings shorter than the trigram width
//! degrade to a single whole-string gram so very short descriptions still
//! compare meaningfully (and identical short strings score 1.0).

use std::collections::HashSet;

const TRIGRAM_WIDTH: usize = 3;

/// Normalize then extract the character-trigram set. Public so callers can
/// pre-compute one side when comparing against many candidates.
pub fn trigrams(s: &str) -> HashSet<String> {
    // Lowercase + collapse runs of whitespace to a single space.
    let normalized: String = {
        let mut out = String::with_capacity(s.len());
        let mut last_ws = false;
        for c in s.chars().flat_map(|c| c.to_lowercase()) {
            if c.is_whitespace() {
                if !last_ws && !out.is_empty() {
                    out.push(' ');
                }
                last_ws = true;
            } else {
                out.push(c);
                last_ws = false;
            }
        }
        // Trim a possible trailing space from the collapse above.
        if out.ends_with(' ') {
            out.pop();
        }
        out
    };

    let chars: Vec<char> = normalized.chars().collect();
    let mut set = HashSet::new();
    if chars.is_empty() {
        return set;
    }
    if chars.len() < TRIGRAM_WIDTH {
        // Too short for a real trigram — use the whole string as one gram so
        // identical short descriptions still register as identical.
        set.insert(chars.iter().collect());
        return set;
    }
    for window in chars.windows(TRIGRAM_WIDTH) {
        set.insert(window.iter().collect());
    }
    set
}

/// Jaccard similarity of two strings' trigram sets, in `[0.0, 1.0]`.
/// Two empty (or whitespace-only) strings score 0.0 — an empty description
/// must not flag as "similar to everything".
pub fn jaccard(a: &str, b: &str) -> f64 {
    jaccard_sets(&trigrams(a), &trigrams(b))
}

/// Jaccard over pre-computed trigram sets — avoids re-trigramming the query
/// once per candidate when scanning a list.
pub fn jaccard_sets(a: &HashSet<String>, b: &HashSet<String>) -> f64 {
    if a.is_empty() && b.is_empty() {
        return 0.0;
    }
    let intersection = a.intersection(b).count();
    let union = a.len() + b.len() - intersection;
    if union == 0 {
        return 0.0;
    }
    intersection as f64 / union as f64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identical_strings_score_one() {
        assert!((jaccard("file a bug ticket", "file a bug ticket") - 1.0).abs() < 1e-9);
    }

    #[test]
    fn normalization_ignores_case_and_whitespace() {
        assert!((jaccard("File a Bug", "file  a   bug") - 1.0).abs() < 1e-9);
    }

    #[test]
    fn disjoint_strings_score_zero() {
        // No shared trigrams.
        assert_eq!(jaccard("aaaa", "bbbb"), 0.0);
    }

    #[test]
    fn empty_strings_score_zero_not_one() {
        // An empty description must not match everything.
        assert_eq!(jaccard("", ""), 0.0);
        assert_eq!(jaccard("anything", ""), 0.0);
    }

    #[test]
    fn near_duplicates_clear_the_half_threshold() {
        // The 0.5 create_skill warning threshold should fire for descriptions
        // that are clearly the same intent reworded slightly.
        let s = jaccard(
            "summarize a git diff into release notes",
            "summarize a git diff into release notes for PMs",
        );
        assert!(s >= 0.5, "expected >= 0.5, got {s}");
    }

    #[test]
    fn unrelated_skills_stay_below_threshold() {
        let s = jaccard(
            "summarize a git diff into release notes",
            "bisect a flaky test to find the offending commit",
        );
        assert!(s < 0.5, "expected < 0.5, got {s}");
    }

    #[test]
    fn short_identical_strings_match() {
        // Below trigram width but identical → whole-string gram → 1.0.
        assert!((jaccard("hi", "hi") - 1.0).abs() < 1e-9);
        assert_eq!(jaccard("hi", "yo"), 0.0);
    }

    #[test]
    fn symmetry() {
        let a = "write a thorough postmortem from an incident timeline";
        let b = "draft a postmortem document from the incident log";
        assert!((jaccard(a, b) - jaccard(b, a)).abs() < 1e-9);
    }
}
