//! Helpers shared by the `use_skill` agent tool: load a skill's body, render
//! `$`-substitutions from caller inputs, and map `effort` frontmatter to a tier.
//!
//! `$`-substitution only (no positional `$0`/`$1`, no structured-inputs side
//! channel): each `inputs` key `k` substitutes `$k`; `$ARGUMENTS` expands to
//! the whole inputs object JSON-stringified (empty string if none).

use super::models::Frontmatter;
use serde_json::Value;

/// Map a skill's `effort` frontmatter to a Saturn tier name. `None` means no
/// hint (caller falls back to its own model, as in `ask_agent`'s inherit).
/// `low`/`medium`→cheap, `high`→normal, `xhigh`/`max`→powerful; else `None`.
pub fn effort_to_tier(effort: Option<&str>) -> Option<&'static str> {
    match effort.map(|e| e.to_ascii_lowercase()).as_deref() {
        Some("low") | Some("medium") => Some("cheap"),
        Some("high") => Some("normal"),
        Some("xhigh") | Some("max") => Some("powerful"),
        _ => None,
    }
}

/// Render `$`-substitutions in a skill body from `inputs`: object keys map to
/// `$key`; `$ARGUMENTS` is the whole blob (`Null`/absent → ""). Single-pass —
/// substituted text is never re-scanned; unknown `$token` stays verbatim.
pub fn render_body(body: &str, inputs: &Value) -> String {
    use std::collections::HashMap;

    let mut table: HashMap<String, String> = HashMap::new();
    let arguments_str = match inputs {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        other => serde_json::to_string(other).unwrap_or_default(),
    };
    table.insert("ARGUMENTS".to_string(), arguments_str);
    if let Value::Object(map) = inputs {
        for (k, v) in map {
            let rendered = match v {
                Value::String(s) => s.clone(),
                Value::Null => String::new(),
                other => serde_json::to_string(other).unwrap_or_default(),
            };
            table.insert(k.clone(), rendered);
        }
    }

    let bytes = body.as_bytes();
    let mut out = String::with_capacity(body.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'$' {
            let start = i + 1;
            let mut end = start;
            while end < bytes.len() {
                let c = bytes[end];
                if c.is_ascii_alphanumeric() || c == b'_' {
                    end += 1;
                } else {
                    break;
                }
            }
            if end > start {
                let ident = &body[start..end];
                if let Some(val) = table.get(ident) {
                    out.push_str(val);
                    i = end; // skip past the token; do NOT re-scan `val`
                    continue;
                }
            }
            // Unknown identifier or bare `$`: emit it literally and advance
            // one byte so the identifier (if any) is processed as plain text.
            out.push('$');
            i += 1;
        } else {
            // Advance by full UTF-8 char to stay on char boundaries.
            let ch = body[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

/// Compose the system-row seed for a skill-execution fork: guidance preamble
/// wrapping the rendered skill body. `allowed_tools` is advisory only (the
/// real gate is `is_ephemeral_disabled`); `files_note` notes supporting files.
pub fn build_fork_seed(
    skill_name: &str,
    rendered_body: &str,
    allowed_tools: &[String],
    files_note: Option<&str>,
) -> String {
    let tools_line = if allowed_tools.is_empty() {
        String::new()
    } else {
        format!(
            "\nThis skill is intended to use these tools: {}.",
            allowed_tools.join(", ")
        )
    };
    let files_line = match files_note {
        Some(note) => format!("\n{}", note),
        None => String::new(),
    };
    format!(
        "[SKILL EXECUTION: {name}]\n\
         You are an ephemeral fork executing a skill. Follow the procedure below, \
         then return your final result by calling send_message with the callback_id \
         from your incoming message. You terminate after responding; any agents you \
         spawn cascade-terminate with you.{tools}{files}\n\n\
         --- PROCEDURE ---\n{body}",
        name = skill_name,
        tools = tools_line,
        files = files_line,
        body = rendered_body,
    )
}

/// Build the seed's supporting-files note. `file_count` excludes SKILL.md/
/// sidecar; `copied` is whether files were staged into the fork's workspace.
/// Returns `None` when there are no supporting files.
pub fn supporting_files_note(file_count: usize, copied: bool) -> Option<String> {
    if file_count == 0 {
        return None;
    }
    if copied {
        Some(
            "This skill includes supporting files, staged into `./skill/` in your workspace. \
             Read them on demand with `read_file` or `bash` (e.g. `read_file ./skill/reference.md`) \
             — they are not loaded into your context automatically."
                .to_string(),
        )
    } else {
        Some(
            "This skill references supporting files, but workspace isolation is unavailable here, \
             so they could not be staged — work from the procedure above alone."
                .to_string(),
        )
    }
}

/// Parse the `allowed-tools` frontmatter into a `Vec<String>` (the dual
/// string/list shape is handled by `parser::coerce_string_list`). Thin
/// re-export so callers don't reach into the parser module.
pub fn allowed_tools(fm: &Frontmatter) -> Vec<String> {
    super::parser::coerce_string_list(&fm.allowed_tools)
}

/// Whether a skill body references a `$`-substitution placeholder. Uses the
/// same single-pass scan as [`render_body`] so detection and substitution
/// agree: `$` + 1+ `[A-Za-z0-9_]` chars is a placeholder; a bare `$` is not.
pub fn body_references_placeholders(body: &str) -> bool {
    let bytes = body.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'$' {
            let start = i + 1;
            let mut end = start;
            while end < bytes.len() {
                let c = bytes[end];
                if c.is_ascii_alphanumeric() || c == b'_' {
                    end += 1;
                } else {
                    break;
                }
            }
            if end > start {
                return true;
            }
            i += 1;
        } else {
            i += 1;
        }
    }
    false
}

/// Whether a skill "takes arguments": a non-empty `argument_hint` OR a body
/// placeholder (`$ARGUMENTS`/`$key`) counts; argless skills (neither) must
/// stay invocable with no inputs.
pub fn skill_takes_args(argument_hint: Option<&str>, body: &str) -> bool {
    let hint_present = argument_hint.map(|h| !h.trim().is_empty()).unwrap_or(false);
    hint_present || body_references_placeholders(body)
}

/// Whether the caller supplied no usable inputs: absent, `null`, or an empty
/// object. (An empty object carries no substitutions, so it's equivalent to
/// "no inputs" for the arg-required gate.)
pub fn inputs_are_empty(inputs: &Value) -> bool {
    match inputs {
        Value::Null => true,
        Value::Object(map) => map.is_empty(),
        _ => false,
    }
}

/// Actionable error for an args-taking skill invoked with no inputs. Surfaces
/// the `argument_hint` (when present) so the caller knows what to supply.
pub fn missing_inputs_error(skill_name: &str, argument_hint: Option<&str>) -> String {
    let hint = argument_hint.map(str::trim).filter(|h| !h.is_empty());
    let hint_clause = match hint {
        Some(h) => format!(" Expected arguments: {}.", h),
        None => String::new(),
    };
    format!(
        "Skill '{}' requires inputs but none were supplied.{} Pass an `inputs` object whose \
         keys substitute the skill's `$name` / `$ARGUMENTS` placeholders.",
        skill_name, hint_clause
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn effort_maps_to_tiers() {
        assert_eq!(effort_to_tier(Some("low")), Some("cheap"));
        assert_eq!(effort_to_tier(Some("medium")), Some("cheap"));
        assert_eq!(effort_to_tier(Some("high")), Some("normal"));
        assert_eq!(effort_to_tier(Some("xhigh")), Some("powerful"));
        assert_eq!(effort_to_tier(Some("MAX")), Some("powerful")); // case-insensitive
        assert_eq!(effort_to_tier(Some("bogus")), None);
        assert_eq!(effort_to_tier(None), None);
    }

    #[test]
    fn render_substitutes_named_and_arguments() {
        let body = "Process $diff for $audience. Raw: $ARGUMENTS";
        let inputs = json!({"diff": "abc", "audience": "PMs"});
        let out = render_body(body, &inputs);
        assert!(out.contains("Process abc for PMs."));
        // $ARGUMENTS carries the whole object as JSON.
        assert!(out.contains("\"diff\":\"abc\""));
    }

    #[test]
    fn render_empty_arguments_when_no_inputs() {
        let body = "X=$ARGUMENTS=Y";
        let out = render_body(body, &Value::Null);
        assert_eq!(out, "X==Y");
    }

    #[test]
    fn render_bare_string_input_only_fills_arguments() {
        let body = "Got: $ARGUMENTS";
        let out = render_body(body, &json!("hello world"));
        assert_eq!(out, "Got: hello world");
    }

    #[test]
    fn render_does_not_recurse_into_substituted_values() {
        // An input value containing a `$token` must not expand further.
        let body = "$a then $b";
        let inputs = json!({"a": "$b", "b": "SAFE"});
        let out = render_body(body, &inputs);
        // $a → "$b" literally (not re-expanded); $b elsewhere in the body IS
        // expanded — so the injected "$b" stays literal, giving "$b then SAFE".
        assert_eq!(out, "$b then SAFE");
    }

    #[test]
    fn render_leaves_unknown_idents_literal() {
        // A `$ident` with no matching input key (and no `$ARGUMENTS` mapping)
        // is emitted verbatim — there is no escape syntax; unknown stays literal.
        assert_eq!(
            render_body("Run `echo $HOME`", &json!({"diff": "x"})),
            "Run `echo $HOME`"
        );
        // A dollar amount / digit token survives untouched when "5" isn't a key.
        assert_eq!(render_body("costs $5", &Value::Null), "costs $5");
        // A real placeholder beside an unknown one still substitutes.
        assert_eq!(
            render_body("$HOME then $diff", &json!({"diff": "D"})),
            "$HOME then D"
        );
    }

    #[test]
    fn fork_seed_includes_body_and_tools_hint() {
        let seed = build_fork_seed(
            "release-notes",
            "do the thing",
            &["Bash".into(), "Read".into()],
            None,
        );
        assert!(seed.contains("[SKILL EXECUTION: release-notes]"));
        assert!(seed.contains("do the thing"));
        assert!(seed.contains("Bash, Read"));
        assert!(seed.contains("send_message"));
    }

    #[test]
    fn fork_seed_omits_tools_line_when_empty() {
        let seed = build_fork_seed("foo", "body", &[], None);
        assert!(!seed.contains("intended to use"));
    }

    #[test]
    fn fork_seed_includes_files_note_when_present() {
        let note = supporting_files_note(2, true).unwrap();
        let seed = build_fork_seed("foo", "body", &[], Some(&note));
        assert!(seed.contains("./skill/"));
    }

    #[test]
    fn placeholder_detection_matches_substitution_scanner() {
        assert!(body_references_placeholders("Read $ARGUMENTS and go"));
        assert!(body_references_placeholders("Use $diff here"));
        assert!(body_references_placeholders("trailing $x"));
        // Bare `$` and `$` before a non-identifier char are not placeholders.
        assert!(!body_references_placeholders("just $ alone"));
        assert!(!body_references_placeholders("end with $"));
        assert!(!body_references_placeholders("no placeholders at all"));
    }

    #[test]
    fn skill_takes_args_on_hint_or_placeholder() {
        // Non-empty argument_hint alone is enough.
        assert!(skill_takes_args(Some("[diff]"), "argless body"));
        // Placeholder in the body alone is enough.
        assert!(skill_takes_args(None, "Read $ARGUMENTS"));
        assert!(skill_takes_args(Some(""), "Use $key"));
        // Neither → argless.
        assert!(!skill_takes_args(None, "argless body"));
        assert!(!skill_takes_args(Some("   "), "argless body")); // whitespace-only hint
    }

    #[test]
    fn inputs_emptiness() {
        assert!(inputs_are_empty(&Value::Null));
        assert!(inputs_are_empty(&json!({})));
        assert!(!inputs_are_empty(&json!({"k": "v"})));
        // A bare string is a usable $ARGUMENTS payload — not empty.
        assert!(!inputs_are_empty(&json!("hello")));
    }

    #[test]
    fn missing_inputs_error_surfaces_hint_when_present() {
        let with_hint = missing_inputs_error("release-notes", Some("[diff-source]"));
        assert!(with_hint.contains("release-notes"));
        assert!(with_hint.contains("requires inputs"));
        // The argument_hint must be surfaced so the caller knows what to pass.
        assert!(with_hint.contains("[diff-source]"));
        assert!(with_hint.contains("Expected arguments"));

        // No hint (placeholder-only skill): still actionable, no dangling clause.
        let no_hint = missing_inputs_error("summarize", None);
        assert!(no_hint.contains("requires inputs"));
        assert!(!no_hint.contains("Expected arguments"));
        // Whitespace-only hint is treated as absent.
        assert!(!missing_inputs_error("x", Some("   ")).contains("Expected arguments"));
    }

    #[test]
    fn supporting_files_note_shapes() {
        assert!(supporting_files_note(0, true).is_none());
        assert!(supporting_files_note(1, true).unwrap().contains("./skill/"));
        assert!(supporting_files_note(1, false)
            .unwrap()
            .contains("could not be staged"));
    }
}
