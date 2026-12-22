//! Hand-rolled SKILL.md splitter matching Anthropic's `quick_validate.py`
//! byte-for-byte: find opening `---\n`, next `\n---`, YAML-parse the middle.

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

/// Split a SKILL.md (`---`, YAML frontmatter, `---`, markdown body) and
/// deserialize the frontmatter.
/// Tolerates trailing whitespace around the closing delimiter and a missing
/// trailing newline. Skips `!\`cmd\`` preprocessing blocks — no host-shell-at-load.
pub fn parse_skill_md(input: &str) -> Result<ParsedSkill, ParseError> {
    let after_opening = input
        .strip_prefix("---\n")
        .or_else(|| input.strip_prefix("---\r\n"))
        .ok_or(ParseError::MissingOpening)?;

    let (fm_str, body) = split_at_closing(after_opening).ok_or(ParseError::MissingClosing)?;

    let frontmatter: Frontmatter = if fm_str.contains('\r') {
        let normalized = fm_str.replace("\r\n", "\n");
        serde_norway::from_str(&normalized)?
    } else {
        serde_norway::from_str(fm_str)?
    };
    Ok(ParsedSkill {
        frontmatter,
        body: body.to_string(),
    })
}

/// Splits at the first `---` line (trailing whitespace tolerated); the body
/// starts after that line's newline. `None` if no closing line is found.
fn split_at_closing(rest: &str) -> Option<(&str, &str)> {
    let mut start = 0;
    for line in rest.split_inclusive('\n') {
        let end = start + line.len();
        if line.trim_end() == "---" {
            return Some((rest[..start].trim_end_matches('\n'), &rest[end..]));
        }
        start = end;
    }
    None
}

/// Coerces a frontmatter field accepting "space separated string" or "YAML
/// list" into a `Vec<String>` (used for `allowed-tools`/`arguments`); `None` → empty.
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
        // Malformed frontmatter is rejected upstream; empty vec here is defensive.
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
        assert_eq!(parsed.body, "body\r\n");
    }

    #[test]
    fn closing_line_tolerates_trailing_whitespace_and_eof() {
        for (input, body) in [
            ("---\nname: a\ndescription: d\n---  \nbody", "body"),
            ("---\nname: a\ndescription: d\n---\t\r\nbody", "body"),
            ("---\nname: a\ndescription: d\n---", ""),
            ("---\nname: a\ndescription: d\n---  ", ""),
        ] {
            let parsed = parse_skill_md(input).unwrap();
            assert_eq!(parsed.frontmatter.name.as_deref(), Some("a"), "{input:?}");
            assert_eq!(parsed.body, body, "{input:?}");
        }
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
