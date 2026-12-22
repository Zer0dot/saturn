//! Helpers shared by the `use_skill` agent tool: load a skill's body, render
//! `$`-substitutions from caller inputs, and map `effort` frontmatter to a tier.
//!
//! `$`-substitution only (no positional `$0`/`$1`, no structured-inputs side
//! channel): each `inputs` key `k` substitutes `$k`; `$ARGUMENTS` expands to
//! the whole inputs object JSON-stringified (empty string if none). Digit-led
//! tokens (`$5`) are dollar amounts, never slots — all scanners agree.

use super::models::Frontmatter;
use serde_json::Value;

/// Each `$ident` slot in `body` with its byte range. Bare `$` and digit-led
/// tokens (`$5`) are never slots; every scanner below goes through this one.
fn slots(body: &str) -> impl Iterator<Item = (std::ops::Range<usize>, &str)> {
    let bytes = body.as_bytes();
    let mut i = 0;
    std::iter::from_fn(move || {
        while i < bytes.len() {
            let dollar = i;
            i += 1;
            if bytes[dollar] != b'$' {
                continue;
            }
            let start = dollar + 1;
            let len = bytes[start..]
                .iter()
                .take_while(|c| c.is_ascii_alphanumeric() || **c == b'_')
                .count();
            if len > 0 && !bytes[start].is_ascii_digit() {
                i = start + len;
                return Some((dollar..i, &body[start..i]));
            }
        }
        None
    })
}

fn slot_list(placeholders: &[String]) -> String {
    let slots: Vec<String> = placeholders.iter().map(|p| format!("${p}")).collect();
    slots.join(", ")
}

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
    let mut out = String::with_capacity(body.len());
    let mut copied = 0;
    for (range, ident) in slots(body) {
        let value = match inputs.get(ident) {
            Some(value) => value,
            None if ident == "ARGUMENTS" => inputs,
            None => continue,
        };
        out.push_str(&body[copied..range.start]);
        match value {
            Value::Null => {}
            Value::String(text) => out.push_str(text),
            other => out.push_str(&serde_json::to_string(other).unwrap_or_default()),
        }
        copied = range.end;
    }
    out.push_str(&body[copied..]);
    out
}

pub(crate) const BLOCK_GUIDANCE: &str = "If Auto Mode denies a step, do not bypass or replay it. \
    Continue safe independent work. Preserve useful results in the requested format. \
    Report any remaining gap and safe next step without exposing commands, arguments, \
    approval IDs or sensitive details. A denied step is not an empty finding.";

pub(crate) fn blocked_step_result(answer: Option<&str>) -> Value {
    serde_json::json!({
        "status": if answer.is_some() { "completed" } else { "blocked" },
        "blocker": {
            "kind": "auto_mode",
            "scope": "step",
            "guidance": "Check which work remains. Keep useful results, continue safe independent steps and report unresolved gaps. Do not bypass or replay the denied call."
        },
        "result": answer,
    })
}

/// Compose the system-row seed for a skill-execution fork: guidance preamble
/// wrapping the rendered skill body. `allowed_tools` is advisory only (the
/// real gate is `tools::registry::fork_refused`).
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
         {ephemeral}\n{BLOCK_GUIDANCE}{tools}{files}\n\n\
         --- PROCEDURE ---\n{body}",
        name = skill_name,
        ephemeral = crate::fork_guidance::SKILL_SEED_EPHEMERAL_LINE,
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

/// The `allowed-tools` frontmatter as a list.
pub fn allowed_tools(fm: &Frontmatter) -> Vec<String> {
    super::parser::coerce_string_list(&fm.allowed_tools)
}

/// Distinct placeholder idents in a skill body, first-seen order.
fn body_placeholders(body: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for (_, ident) in slots(body) {
        if !out.iter().any(|p| p == ident) {
            out.push(ident.to_string());
        }
    }
    out
}

/// Reject inputs that reach no placeholder: the body names `$k` slots, none of
/// the supplied keys match, and there is no `$ARGUMENTS` to carry the object.
/// `None` = proceed (incl. empty/absent inputs — the missing-inputs gate's case).
pub fn unmatched_inputs_error(skill_name: &str, body: &str, inputs: &Value) -> Option<String> {
    let placeholders = body_placeholders(body);
    if placeholders.is_empty() || placeholders.iter().any(|p| p == "ARGUMENTS") {
        return None;
    }
    match inputs {
        Value::Object(map) if !map.is_empty() => {
            if map.keys().any(|k| placeholders.iter().any(|p| p == k)) {
                return None;
            }
            let keys = map.keys().cloned().collect::<Vec<_>>().join(", ");
            Some(format!(
                "Skill '{}' received inputs matching none of its placeholders — the procedure \
                 would run with every input dropped. Body placeholders: {}. Supplied keys: {}. \
                 Use matching keys (extra keys are fine).",
                skill_name,
                slot_list(&placeholders),
                keys
            ))
        }
        Value::Null | Value::Object(_) => None,
        _ => Some(format!(
            "Skill '{}' takes named inputs ({}) — a non-object value only fills `$ARGUMENTS`, \
             which this skill's body never references. Pass an `inputs` object with matching keys.",
            skill_name,
            slot_list(&placeholders)
        )),
    }
}

/// Whether a skill "takes arguments": a non-empty `argument_hint` OR a body
/// placeholder (`$ARGUMENTS`/`$key`) counts; argless skills (neither) must
/// stay invocable with no inputs.
pub fn skill_takes_args(argument_hint: Option<&str>, body: &str) -> bool {
    let hint_present = argument_hint.map(|h| !h.trim().is_empty()).unwrap_or(false);
    hint_present || slots(body).next().is_some()
}

/// Whether the caller supplied no usable inputs: absent, `null`, `{}`, `[]`,
/// or a blank string — none carries a substitution or a `$ARGUMENTS` payload.
pub fn inputs_are_empty(inputs: &Value) -> bool {
    match inputs {
        Value::Null => true,
        Value::Object(map) => map.is_empty(),
        Value::Array(items) => items.is_empty(),
        Value::String(s) => s.trim().is_empty(),
        _ => false,
    }
}

/// Actionable error for an args-taking skill invoked with no inputs. Surfaces
/// the `argument_hint`, or the body's `$slots` when no hint exists.
pub fn missing_inputs_error(skill_name: &str, argument_hint: Option<&str>, body: &str) -> String {
    let hint = argument_hint.map(str::trim).filter(|h| !h.is_empty());
    let hint_clause = match hint {
        Some(h) => format!(" Expected arguments: {}.", h),
        None => {
            let placeholders = body_placeholders(body);
            if placeholders.is_empty() {
                String::new()
            } else {
                format!(" Body placeholders: {}.", slot_list(&placeholders))
            }
        }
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
        for (effort, tier) in [
            (Some("low"), Some("cheap")),
            (Some("medium"), Some("cheap")),
            (Some("high"), Some("normal")),
            (Some("xhigh"), Some("powerful")),
            (Some("MAX"), Some("powerful")),
            (Some("bogus"), None),
            (None, None),
        ] {
            assert_eq!(effort_to_tier(effort), tier, "{effort:?}");
        }
    }

    #[test]
    fn render_substitutes_slots_once_and_leaves_the_rest_literal() {
        let out = render_body(
            "Process $diff for $audience. Raw: $ARGUMENTS",
            &json!({"diff": "abc", "audience": "PMs"}),
        );
        assert!(out.contains("Process abc for PMs."));
        assert!(out.contains("\"diff\":\"abc\""), "$ARGUMENTS is the JSON");
        for (body, inputs, expected) in [
            ("X=$ARGUMENTS=Y", Value::Null, "X==Y"),
            ("Got: $ARGUMENTS", json!("hello world"), "Got: hello world"),
            // Substituted text is never re-scanned.
            (
                "$a then $b",
                json!({"a": "$b", "b": "SAFE"}),
                "$b then SAFE",
            ),
            ("Run `echo $HOME`", json!({"diff": "x"}), "Run `echo $HOME`"),
            ("costs $5", Value::Null, "costs $5"),
            ("costs $5", json!({"5": "9"}), "costs $5"),
            ("$HOME then $diff", json!({"diff": "D"}), "$HOME then D"),
            // An explicit key wins over the whole-inputs expansion.
            ("$ARGUMENTS", json!({"ARGUMENTS": "x", "k": 1}), "x"),
            ("[$a][$b]", json!({"a": null, "b": 7}), "[][7]"),
            ("é $a 日本$", json!({"a": "ü"}), "é ü 日本$"),
        ] {
            assert_eq!(render_body(body, &inputs), expected, "{body} / {inputs}");
        }
    }

    #[test]
    fn fork_seed_includes_body_tools_hint_and_files_note() {
        let seed = build_fork_seed(
            "release-notes",
            "do the thing",
            &["Bash".into(), "Read".into()],
            None,
        );
        assert!(seed.contains("[SKILL EXECUTION: release-notes]"));
        assert!(seed.contains("do the thing"));
        assert!(seed.contains("Bash, Read"));
        // The reply is the result: the seed never teaches a tool-based answer.
        assert!(!seed.contains("send_message"));
        assert!(seed.contains("that reply is what the caller receives"));
        assert!(!build_fork_seed("foo", "body", &[], None).contains("intended to use"));
        let note = supporting_files_note(2, true).unwrap();
        assert!(build_fork_seed("foo", "body", &[], Some(&note)).contains("./skill/"));
    }

    #[test]
    fn placeholder_detection_matches_substitution_scanner() {
        for (body, expected) in [
            ("Read $ARGUMENTS and go", vec!["ARGUMENTS"]),
            ("Use $diff here", vec!["diff"]),
            ("trailing $x", vec!["x"]),
            ("just $ alone", vec![]),
            ("end with $", vec![]),
            ("no placeholders at all", vec![]),
            ("costs $5", vec![]),
            ("costs $5, just $ that", vec![]),
            // Digit exclusion is first-byte only.
            ("use $x5 and $f_2", vec!["x5", "f_2"]),
            (
                "Write $title: $content, re-check $title",
                vec!["title", "content"],
            ),
        ] {
            assert_eq!(body_placeholders(body), expected, "{body}");
        }
    }

    #[test]
    fn skill_takes_args_on_hint_or_placeholder() {
        for (hint, body, expected) in [
            (Some("[diff]"), "argless body", true),
            (None, "Read $ARGUMENTS", true),
            (Some(""), "Use $key", true),
            (None, "argless body", false),
            (Some("   "), "argless body", false),
            // A `$5`-only body is argless, so the gate cannot force inputs.
            (None, "costs $5", false),
        ] {
            assert_eq!(skill_takes_args(hint, body), expected, "{hint:?} {body}");
        }
    }

    #[test]
    fn unmatched_inputs_rejected_only_on_zero_match() {
        let body = "Write $title with $content";
        let err = unmatched_inputs_error(
            "write_memory",
            body,
            &json!({"target_file": "f", "instruction": "i"}),
        )
        .expect("zero-match inputs must be rejected");
        assert!(err.contains("write_memory"));
        assert!(err.contains("$title, $content"));
        assert!(err.contains("target_file"));
        let bare = unmatched_inputs_error("s", body, &json!("payload"))
            .expect("bare value against named-only body must be rejected");
        assert!(bare.contains("$ARGUMENTS"));
        for (body, inputs) in [
            (body, json!({"title": "t", "extra": "x"})),
            ("Read $ARGUMENTS", json!({"anything": 1})),
            ("argless body", json!({"k": "v"})),
            ("costs $5", json!({"k": "v"})),
            (body, Value::Null),
            (body, json!({})),
            ("Read $ARGUMENTS", json!("payload")),
        ] {
            assert!(
                unmatched_inputs_error("s", body, &inputs).is_none(),
                "{body} / {inputs}"
            );
        }
    }

    #[test]
    fn inputs_emptiness() {
        for (inputs, empty) in [
            (Value::Null, true),
            (json!({}), true),
            (json!({"k": "v"}), false),
            (json!("hello"), false),
            (json!([1]), false),
            (json!(""), true),
            (json!("   "), true),
            (json!([]), true),
        ] {
            assert_eq!(inputs_are_empty(&inputs), empty, "{inputs}");
        }
    }

    #[test]
    fn missing_inputs_error_surfaces_hint_or_slots() {
        let with_hint = missing_inputs_error("release-notes", Some("[diff-source]"), "argless");
        assert!(with_hint.contains("release-notes"));
        assert!(with_hint.contains("requires inputs"));
        assert!(with_hint.contains("Expected arguments: [diff-source]"));
        let no_hint = missing_inputs_error("summarize", None, "Read $topic and $depth");
        assert!(no_hint.contains("requires inputs"));
        assert!(!no_hint.contains("Expected arguments"));
        assert!(no_hint.contains("$topic, $depth"));
        let blank = missing_inputs_error("x", Some("   "), "argless");
        assert!(!blank.contains("Expected arguments"));
        assert!(!blank.contains("Body placeholders"));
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
