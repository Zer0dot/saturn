//! Trigram-Jaccard similarity for skill duplicate detection.
//!
//! `create_skill` checks description similarity before writing so agents
//! don't author near-duplicates. Uses character trigrams + Jaccard overlap
//! over normalized (lowercase, whitespace-collapsed) strings; strings
//! shorter than the trigram width degrade to one whole-string gram.

use std::collections::HashSet;

const TRIGRAM_WIDTH: usize = 3;

/// Normalize then extract the character-trigram set. Public so callers can
/// pre-compute one side when comparing against many candidates.
pub fn trigrams(s: &str) -> HashSet<String> {
    let lowered: String = s.chars().flat_map(char::to_lowercase).collect();
    let normalized = lowered.split_whitespace().collect::<Vec<_>>().join(" ");
    let chars: Vec<char> = normalized.chars().collect();
    match chars.len() {
        0 => HashSet::new(),
        // Too short for a real trigram: the whole string is one gram.
        1..TRIGRAM_WIDTH => HashSet::from([normalized]),
        _ => chars
            .windows(TRIGRAM_WIDTH)
            .map(|window| window.iter().collect())
            .collect(),
    }
}

/// Jaccard over pre-computed trigram sets, in `[0.0, 1.0]`.
/// Two empty sets score 0.0, not 1.0 — avoids matching everything.
pub fn jaccard_sets(a: &HashSet<String>, b: &HashSet<String>) -> f64 {
    if a.is_empty() && b.is_empty() {
        return 0.0;
    }
    let intersection = a.intersection(b).count();
    intersection as f64 / (a.len() + b.len() - intersection) as f64
}

#[cfg(test)]
mod tests {
    use super::*;

    fn jaccard(a: &str, b: &str) -> f64 {
        jaccard_sets(&trigrams(a), &trigrams(b))
    }

    #[test]
    fn scores_match_the_create_skill_threshold() {
        let release = "summarize a git diff into release notes";
        for (a, b, expected) in [
            ("file a bug ticket", "file a bug ticket", 1.0),
            ("File a Bug", "file  a   bug", 1.0),
            ("aaaa", "bbbb", 0.0),
            ("", "", 0.0),
            ("anything", "", 0.0),
            // Below trigram width: the whole string is one gram.
            ("hi", "hi", 1.0),
            ("hi", "yo", 0.0),
        ] {
            let score = jaccard(a, b);
            assert!((score - expected).abs() < 1e-9, "{a:?} {b:?}: {score}");
        }
        // 0.5 is create_skill's warning threshold.
        let near = jaccard(release, "summarize a git diff into release notes for PMs");
        assert!(near >= 0.5, "expected >= 0.5, got {near}");
        let far = jaccard(release, "bisect a flaky test to find the offending commit");
        assert!(far < 0.5, "expected < 0.5, got {far}");
        let a = "write a thorough postmortem from an incident timeline";
        let b = "draft a postmortem document from the incident log";
        assert!((jaccard(a, b) - jaccard(b, a)).abs() < 1e-9);
    }
}
