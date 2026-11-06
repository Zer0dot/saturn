//! Lexical skill ranking for `browse_skills`: exact and substring matches
//! first, then bounded token similarity (stems, prefixes, one-edit typos).
//! No embeddings; every hit carries a `match` tier that explains its rank.

use std::cmp::Ordering;

/// Similarity-only hits beyond this are dropped; lexical hits are never capped.
pub const MAX_SIMILAR: usize = 10;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum MatchKind {
    /// Similar wording: every (or nearly every) query term matches a term.
    Similar,
    /// Query is a substring of description or when_to_use.
    Text,
    /// Query is a substring of the name.
    Name,
    /// Name equals the query, ignoring case and `-`/`_`/space separators.
    Exact,
}

impl MatchKind {
    pub fn as_str(self) -> &'static str {
        match self {
            MatchKind::Exact => "exact",
            MatchKind::Name => "name",
            MatchKind::Text => "text",
            MatchKind::Similar => "similar",
        }
    }
}

pub struct SearchFields<'a> {
    pub name: &'a str,
    pub description: &'a str,
    pub when_to_use: Option<&'a str>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Hit {
    pub kind: MatchKind,
    /// 0..=1 within the tier: share of query terms matched, name hits weighted 2x.
    pub score: f32,
}

const STOPWORDS: &[&str] = &[
    "a", "an", "and", "the", "to", "of", "for", "in", "on", "my", "me", "i", "how", "with", "do",
    "is", "it", "or", "skill", "skills",
];

/// Scores one skill against a query; `None` means no match.
pub fn score(query: &str, f: &SearchFields<'_>) -> Option<Hit> {
    let q = query.trim().to_lowercase();
    if q.is_empty() {
        return Some(Hit {
            kind: MatchKind::Exact,
            score: 1.0,
        });
    }
    let name = f.name.to_lowercase();
    let lexical = |kind| Some(Hit { kind, score: 1.0 });
    if compact(&q) == compact(&name) {
        return lexical(MatchKind::Exact);
    }
    if name.contains(&q) {
        return lexical(MatchKind::Name);
    }
    let text = format!(
        "{}\n{}",
        f.description.to_lowercase(),
        f.when_to_use.unwrap_or("").to_lowercase()
    );
    if text.contains(&q) {
        return lexical(MatchKind::Text);
    }

    let q_terms = terms(&q);
    if q_terms.is_empty() {
        return None;
    }
    let name_terms = terms(&name);
    let text_terms = terms(&text);
    let mut matched = 0usize;
    let mut weight = 0usize;
    for t in &q_terms {
        if name_terms.iter().any(|n| term_match(t, n)) {
            matched += 1;
            weight += 2;
        } else if text_terms.iter().any(|n| term_match(t, n)) {
            matched += 1;
            weight += 1;
        }
    }
    // One- and two-term queries need every term; longer ones tolerate a miss
    // per three terms so natural phrasing still finds the skill.
    let n = q_terms.len();
    let required = if n <= 2 { n } else { n - n / 3 };
    if matched < required {
        return None;
    }
    Some(Hit {
        kind: MatchKind::Similar,
        score: weight as f32 / (2 * n) as f32,
    })
}

/// Tier desc, then score desc, then name asc.
pub fn order(a: (&str, Hit), b: (&str, Hit)) -> Ordering {
    b.1.kind
        .cmp(&a.1.kind)
        .then(b.1.score.partial_cmp(&a.1.score).unwrap_or(Ordering::Equal))
        .then(a.0.cmp(b.0))
}

fn compact(s: &str) -> String {
    s.chars().filter(|c| c.is_alphanumeric()).collect()
}

fn terms(s: &str) -> Vec<String> {
    let mut out: Vec<String> = s
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty() && !STOPWORDS.contains(w))
        .map(stem)
        .collect();
    out.dedup();
    out
}

/// Minimal English suffix folding applied to both sides, so only consistency
/// matters: memories→memory, searches→search, notes/note→not, coding/code→cod.
fn stem(w: &str) -> String {
    let long = |b: &str| b.chars().count() >= 3;
    let mut w = w.to_string();
    if let Some(b) = w.strip_suffix("ies").filter(|b| long(b)) {
        w = format!("{b}y");
    } else if let Some(b) = w
        .strip_suffix("es")
        .filter(|b| long(b) && ["s", "x", "z", "ch", "sh"].iter().any(|e| b.ends_with(e)))
    {
        w = b.to_string();
    } else if let Some(b) = ["ing", "ed", "s"].iter().find_map(|suf| {
        w.strip_suffix(suf)
            .filter(|b| long(b) && !(*suf == "s" && b.ends_with('s')))
    }) {
        w = b.to_string();
    }
    match w.strip_suffix('e') {
        Some(b) if long(b) => b.to_string(),
        _ => w,
    }
}

fn term_match(q: &str, t: &str) -> bool {
    if q == t {
        return true;
    }
    let (ql, tl) = (q.chars().count(), t.chars().count());
    // Prefix: "deploy" ~ "deployment"; short stubs ("memo") too ambiguous.
    if ql >= 5 && t.starts_with(q) || tl >= 5 && q.starts_with(t) {
        return true;
    }
    ql >= 5 && tl >= 5 && within_one_edit(q, t)
}

/// Optimal-string-alignment distance <= 1 (insert, delete, substitute, swap).
fn within_one_edit(a: &str, b: &str) -> bool {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    if a.len().abs_diff(b.len()) > 1 {
        return false;
    }
    let p = a.iter().zip(&b).take_while(|(x, y)| x == y).count();
    let (ra, rb) = (&a[p..], &b[p..]);
    match (ra.len(), rb.len()) {
        (0, _) | (_, 0) => true,
        (x, y) if x == y => {
            ra[1..] == rb[1..] || (x >= 2 && ra[0] == rb[1] && ra[1] == rb[0] && ra[2..] == rb[2..])
        }
        (x, y) if x > y => ra[1..] == *rb,
        _ => *ra == rb[1..],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CATALOG: &[(&str, &str, Option<&str>)] = &[
        (
            "search-memories",
            "Find relevant entries in shared memory scopes.",
            Some("Before asking a question memory could answer."),
        ),
        (
            "memory-upsert",
            "Save a durable preference or decision to shared memory.",
            None,
        ),
        (
            "release-notes",
            "Draft release notes from merged pull requests.",
            None,
        ),
        (
            "ship-review",
            "Independent PR review procedure.",
            Some("Reviewing a pull request."),
        ),
        ("deploy-fly", "Deploy the tenant app to Fly.", None),
        ("note-search", "Search notes and memory dumps.", None),
    ];

    fn search(q: &str) -> Vec<(&'static str, MatchKind)> {
        let mut hits: Vec<(&str, Hit)> = CATALOG
            .iter()
            .filter_map(|(name, description, when_to_use)| {
                let f = SearchFields {
                    name,
                    description,
                    when_to_use: *when_to_use,
                };
                score(q, &f).map(|h| (*name, h))
            })
            .collect();
        hits.sort_by(|a, b| order(*a, *b));
        hits.into_iter().map(|(n, h)| (n, h.kind)).collect()
    }

    fn names(q: &str) -> Vec<&'static str> {
        search(q).into_iter().map(|(n, _)| n).collect()
    }

    #[test]
    fn memory_search_finds_search_memories_first() {
        // Both terms hit search-memories' name; note-search has one in text.
        assert_eq!(
            search("memory search"),
            [
                ("search-memories", MatchKind::Similar),
                ("note-search", MatchKind::Similar),
            ]
        );
    }

    #[test]
    fn token_order_and_hyphenation_are_exact() {
        for q in [
            "search-memories",
            "Search Memories",
            "search_memories",
            "searchmemories",
        ] {
            assert_eq!(search(q)[0], ("search-memories", MatchKind::Exact), "{q}");
        }
        assert_eq!(names("memories search")[0], "search-memories");
    }

    #[test]
    fn lexical_variants_match() {
        for q in [
            "searching memory",
            "search memorys",
            "serach memories",
            "memory searches",
        ] {
            assert_eq!(names(q).first(), Some(&"search-memories"), "{q}");
        }
        assert_eq!(names("deployment"), ["deploy-fly"]);
        for (a, b) in [
            ("notes", "note"),
            ("rules", "rule"),
            ("files", "file"),
            ("coding", "code"),
        ] {
            assert_eq!(stem(a), stem(b), "{a}/{b}");
        }
        assert_eq!(
            search("note release"),
            [("release-notes", MatchKind::Similar)]
        );
    }

    #[test]
    fn exact_and_substring_outrank_similarity() {
        assert_eq!(
            search("memory"),
            [
                ("memory-upsert", MatchKind::Name),
                ("note-search", MatchKind::Text),
                ("search-memories", MatchKind::Text),
            ]
        );
        assert_eq!(search("ship-review"), [("ship-review", MatchKind::Exact)]);
        assert_eq!(search("pull request")[0].1, MatchKind::Text);
    }

    #[test]
    fn unrelated_queries_match_nothing() {
        for q in [
            "kubernetes",
            "memory kubernetes",
            "deploy memory",
            "the a to",
            "release memory",
        ] {
            assert!(search(q).is_empty(), "{q}: {:?}", search(q));
        }
    }

    #[test]
    fn short_terms_do_not_fuzz() {
        assert!(!term_match("pr", "prompt"));
        assert!(!term_match("fly", "flu"));
        assert!(!term_match("memo", "memory"));
        assert!(term_match("memry", "memory"));
        assert!(term_match("memroy", "memory"));
        assert!(!term_match("memory", "mammal"));
    }

    #[test]
    fn empty_query_matches_everything() {
        assert_eq!(search("  ").len(), CATALOG.len());
    }
}
