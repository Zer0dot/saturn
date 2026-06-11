//! Helpers shared by the `use_skill` agent tool: load a skill's body from
//! disk, render `$`-substitutions from caller inputs, and map a skill's
//! `effort` frontmatter to a Saturn tier.
//!
//! Substitution model (locked 2026-05-27): `$`-substitution only — no
//! structured-inputs side channel. Inputs is a JSON object; each top-level
//! key `k` substitutes `$k`, and `$ARGUMENTS` expands to the whole inputs
//! object JSON-stringified (empty string when no inputs). Positional `$0`/`$1`
//! support is deferred — named + `$ARGUMENTS` cover the overwhelming majority
//! of real skills; positional is rare in practice.

use super::models::Frontmatter;
use serde_json::Value;

/// Map a skill's `effort` frontmatter to a Saturn tier name. Returns `None`
/// when there's no effort hint (caller falls back to its own model, mirroring
/// `ask_agent`'s inherit-the-target's-model behavior).
///
/// `low`/`medium` → cheap, `high` → normal, `xhigh`/`max` → powerful.
/// Unrecognized values map to `None` (fall back rather than error — a typo'd
/// effort shouldn't make a skill un-invokable).
pub fn effort_to_tier(effort: Option<&str>) -> Option<&'static str> {
    match effort.map(|e| e.to_ascii_lowercase()).as_deref() {
        Some("low") | Some("medium") => Some("cheap"),
        Some("high") => Some("normal"),
        Some("xhigh") | Some("max") => Some("powerful"),
        _ => None,
    }
}

/// Render `$`-substitutions in a skill body from a caller-supplied `inputs`
/// JSON value. Object keys map to `$key`; `$ARGUMENTS` maps to the whole
/// inputs blob. Non-object inputs (a bare string/number) only populate
/// `$ARGUMENTS`. `Value::Null` / absent inputs → `$ARGUMENTS` becomes "".
///
/// True single-pass scanner: walks the body left-to-right, and at each `$`
/// reads the following identifier (`[A-Za-z0-9_]+`) and replaces it with the
/// looked-up value. Crucially, substituted text is NOT re-scanned — an input
/// value containing `$othertoken` stays literal. A `$` followed by an unknown
/// identifier (or a non-identifier char) is emitted verbatim, so prose like
/// "costs $5" survives untouched unless "5" happens to be a declared key.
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
            // Read the identifier following `$`.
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
            // Unknown identifier or bare `$` — emit the `$` literally and
            // advance one byte so the identifier (if any) is processed as
            // ordinary text.
            out.push('$');
            i += 1;
        } else {
            // Push the full UTF-8 char starting at i to stay on char
            // boundaries (body may contain multibyte chars).
            let ch = body[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

/// Compose the system-row seed for a skill-execution fork: a thin guidance
/// preamble (mirrors `ask_agent`'s FORK_GUIDANCE pattern) wrapping the
/// rendered skill body. `allowed_tools` is surfaced as an informational hint —
/// Claude's `allowed-tools` is a pre-approval, not a restriction, and Saturn
/// has no per-tool permission prompt, so it's advisory. The ephemeral
/// deny-list (`is_ephemeral_disabled`) remains the real state-mutation gate.
///
/// `files_note`, when set, tells the fork where its skill's supporting files
/// live (copied into the fork workspace) or that they're unavailable — see
/// [`supporting_files_note`].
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

/// Build the seed's supporting-files note. `file_count` is how many supporting
/// files the skill has (excluding SKILL.md / sidecar); `copied` is whether they
/// were actually staged into the fork's workspace. Returns `None` when the
/// skill has no supporting files (nothing to say).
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
        // $a → "$b" literally; the resulting "$b" text is NOT re-expanded...
        // but $b elsewhere in the original body IS expanded. So we expect
        // "$b then SAFE" — the injected "$b" stays literal.
        assert_eq!(out, "$b then SAFE");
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
    fn supporting_files_note_shapes() {
        assert!(supporting_files_note(0, true).is_none());
        assert!(supporting_files_note(1, true).unwrap().contains("./skill/"));
        assert!(supporting_files_note(1, false)
            .unwrap()
            .contains("could not be staged"));
    }
}
