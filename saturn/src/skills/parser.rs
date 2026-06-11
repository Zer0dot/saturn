//! Hand-rolled SKILL.md splitter matching Anthropic's `quick_validate.py`
//! byte-for-byte: find the opening `---\n`, then the next `\n---` line break,
//! YAML-parse the middle, return the body as-is.
//!
//! Why hand-rolled and not `gray_matter` (the only credibly-maintained
//! frontmatter crate): three reasons documented in the skill-system stream:
//! (1) `gray_matter`'s tri-format flexibility (YAML+TOML+JSON) is a tax we
//! never collect; (2) it wraps `yaml-rust2` which has no first-party serde
//! adapter, so we'd still need `serde_norway` underneath; (3) Anthropic's
//! reference validator is 4 lines of regex+yaml — matching it directly is
//! the safest interop strategy.

use super::models::{Frontmatter, ParsedSkill};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ParseError {
    #[error("file does not start with frontmatter delimiter `---`")]
    MissingOpening,
    #[error("frontmatter has no closing `---` delimiter")]
    MissingClosing,
    #[error("YAML frontmatter is invalid: {0}")]
    Yaml(#[from] serde_norway::Error),
}

/// Split a SKILL.md file into (frontmatter, body) and deserialize the
/// frontmatter into the typed struct.
///
/// Accepts the canonical Anthropic shape:
/// ```text
/// ---
/// name: foo
/// description: …
/// ---
///
/// body markdown here
/// ```
///
/// Tolerates trailing whitespace around the closing delimiter and a missing
/// trailing newline on the body. Does NOT honor `!\`cmd\`` preprocessing
/// blocks — Saturn explicitly skips those for security (host-shell-at-load).
pub fn parse_skill_md(input: &str) -> Result<ParsedSkill, ParseError> {
    // Normalize line endings so CRLF imports from a Windows packager don't
    // throw off the `\n---` match.
    let normalized: String;
    let src: &str = if input.contains('\r') {
        normalized = input.replace("\r\n", "\n");
        normalized.as_str()
    } else {
        input
    };

    let after_opening = src
        .strip_prefix("---\n")
        .ok_or(ParseError::MissingOpening)?;

    // Match the next line that is exactly `---` (optionally followed by `\n`
    // and then any body). The body is everything after that delimiter line.
    let (fm_str, body) = split_at_closing(after_opening).ok_or(ParseError::MissingClosing)?;

    let frontmatter: Frontmatter = serde_norway::from_str(fm_str)?;
    Ok(ParsedSkill {
        frontmatter,
        body: body.to_string(),
    })
}

/// Find the closing `---` delimiter and split. Returns
/// `Some((frontmatter_yaml, body))`, where `body` is everything after the
/// closing line including its trailing newline. `None` when no closing line
/// is found.
fn split_at_closing(rest: &str) -> Option<(&str, &str)> {
    // The closing delimiter is a line that is exactly `---` (no leading/
    // trailing whitespace other than the trailing newline). Look for the
    // first such line.
    let bytes = rest.as_bytes();
    let mut pos = 0;
    while pos < bytes.len() {
        let line_start = pos;
        // Find end-of-line.
        let line_end = bytes[pos..]
            .iter()
            .position(|&b| b == b'\n')
            .map(|i| pos + i)
            .unwrap_or(bytes.len());
        let line = &rest[line_start..line_end];
        if line.trim_end() == "---" {
            let fm = &rest[..line_start];
            // Body starts after the newline following the `---`, or at EOF
            // if no trailing newline.
            let body_start = if line_end < bytes.len() {
                line_end + 1
            } else {
                line_end
            };
            return Some((fm.trim_end_matches('\n'), &rest[body_start..]));
        }
        pos = line_end + 1;
    }
    None
}

/// Coerce a frontmatter field that accepts both "space separated string"
/// and "YAML list" forms into a `Vec<String>`. Used for `allowed-tools` and
/// `arguments`. Returns an empty vec for `None`.
pub fn coerce_string_list(value: &Option<serde_norway::Value>) -> Vec<String> {
    use serde_norway::Value;
    match value {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::String(s)) => s.split_whitespace().map(|p| p.to_string()).collect(),
        Some(Value::Sequence(items)) => items
            .iter()
            .filter_map(|v| match v {
                Value::String(s) => Some(s.clone()),
                _ => None,
            })
            .collect(),
        // Anything else is a malformed frontmatter; the validator rejects
        // upstream. Empty vec here is defensive.
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_minimal_skill() {
        let input = "---\nname: foo\ndescription: a thing\n---\n\n# Body\n";
        let parsed = parse_skill_md(input).unwrap();
        assert_eq!(parsed.frontmatter.name.as_deref(), Some("foo"));
        assert_eq!(parsed.frontmatter.description.as_deref(), Some("a thing"));
        assert_eq!(parsed.body, "\n# Body\n");
    }

    #[test]
    fn rejects_no_opening() {
        let input = "name: foo\n---\nbody\n";
        assert!(matches!(
            parse_skill_md(input),
            Err(ParseError::MissingOpening)
        ));
    }

    #[test]
    fn rejects_no_closing() {
        let input = "---\nname: foo\ndescription: stuck open\n";
        assert!(matches!(
            parse_skill_md(input),
            Err(ParseError::MissingClosing)
        ));
    }

    #[test]
    fn tolerates_crlf() {
        let input = "---\r\nname: foo\r\ndescription: d\r\n---\r\nbody\r\n";
        let parsed = parse_skill_md(input).unwrap();
        assert_eq!(parsed.frontmatter.name.as_deref(), Some("foo"));
        assert_eq!(parsed.body, "body\n");
    }

    #[test]
    fn coerces_allowed_tools_string() {
        let input = "---\nname: foo\ndescription: d\nallowed-tools: Bash Read Edit\n---\n";
        let parsed = parse_skill_md(input).unwrap();
        assert_eq!(
            coerce_string_list(&parsed.frontmatter.allowed_tools),
            vec!["Bash", "Read", "Edit"]
        );
    }

    #[test]
    fn coerces_allowed_tools_list() {
        let input = "---\nname: foo\ndescription: d\nallowed-tools:\n  - Bash\n  - Read\n---\n";
        let parsed = parse_skill_md(input).unwrap();
        assert_eq!(
            coerce_string_list(&parsed.frontmatter.allowed_tools),
            vec!["Bash", "Read"]
        );
    }

    #[test]
    fn preserves_unknown_frontmatter_fields() {
        let input = "---\nname: foo\ndescription: d\nfuture_field: hi\n---\nbody\n";
        let parsed = parse_skill_md(input).unwrap();
        assert!(parsed.frontmatter.extras.contains_key("future_field"));
    }
}
