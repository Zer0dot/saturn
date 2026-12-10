//! Line-per-fact renderers. Everything the CLI prints by default is meant to
//! be read whole by a human or an agent, so nothing here wraps or paginates.

use serde_json::Value;

/// Truncate on a char boundary — history payloads are arbitrary UTF-8.
/// Newlines and carriage returns fold in, or one entry breaks its line.
pub fn clip(s: &str, max: usize) -> String {
    let s: String = s
        .chars()
        .map(|c| match c {
            '\n' => '⏎',
            '\r' => '␍',
            c => c,
        })
        .collect();
    if s.chars().count() <= max {
        return s;
    }
    let cut: String = s.chars().take(max.saturating_sub(1)).collect();
    format!("{cut}…")
}

/// First 8 chars of a UUID. Every CLI verb also accepts a full id.
pub fn short_id(id: &str) -> String {
    id.chars().take(8).collect()
}

/// Canonical hyphenated UUID, the only id shape the runtime emits.
fn looks_like_uuid(s: &str) -> bool {
    s.len() == 36
        && s.as_bytes().iter().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => *b == b'-',
            _ => b.is_ascii_hexdigit(),
        })
}

fn str_at<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(Value::as_str)
}

/// Drop the `[timestamp]\nFrom: …\nType: …\n\n` delivery envelope the runtime
/// prepends. Left in, it consumes the whole line and the actual message never
/// shows. All three header lines are required, so a message that merely opens
/// with `[` keeps its head.
pub fn strip_envelope(text: &str) -> &str {
    let mut lines = text.split('\n');
    if !lines
        .next()
        .is_some_and(|l| l.starts_with('[') && l.ends_with(']'))
    {
        return text;
    }
    if !lines.next().is_some_and(|l| l.starts_with("From: ")) {
        return text;
    }
    // Anchored to the third line: searching anywhere would let a body that
    // happens to contain "Type: " swallow everything above it.
    let after_from = match text.match_indices('\n').nth(1) {
        Some((i, _)) => i,
        None => return text,
    };
    if !text[after_from + 1..].starts_with("Type: ") {
        return text;
    }
    // An empty body yields "", not the header: the caller renders that as
    // `(empty)`, whereas falling back would print the whole envelope.
    match text[after_from..].find("\n\n") {
        Some(sep) => &text[after_from + sep + 2..],
        None => text,
    }
}

/// Name a history entry's sender. `from` is `"system"` / `"self"` /
/// `"user:<id>:<name>"` / `"<agent_id>:<title>"`; the id is noise on a
/// one-line view, and truncation would eat the name that follows it.
fn sender_label(from: &str) -> String {
    if let Some(rest) = from.strip_prefix("user:") {
        return match rest.split_once(':') {
            Some((_id, name)) if !name.is_empty() => name.to_string(),
            _ => "user".to_string(),
        };
    }
    match from.split_once(':') {
        Some((_id, title)) if !title.is_empty() => title.to_string(),
        _ => short_id(from),
    }
}

/// One line per agent: `<id8> <status> <title>` plus any of role/ws/model/err.
pub fn agents(list: &[Value]) -> String {
    if list.is_empty() {
        return "(no agents)".to_string();
    }
    let mut out = Vec::with_capacity(list.len());
    for a in list {
        let mut line = format!(
            "{:8}  {:12}  {}",
            short_id(str_at(a, "id").unwrap_or("?")),
            str_at(a, "status").unwrap_or("?"),
            clip(str_at(a, "title").unwrap_or("(untitled)"), 40),
        );
        for (label, key) in [("role", "role"), ("ws", "workstream"), ("model", "model")] {
            if let Some(v) = str_at(a, key) {
                line.push_str(&format!("  {label}={}", clip(v, 24)));
            }
        }
        if a.get("ephemeral_parent_id").is_some_and(|v| !v.is_null()) {
            line.push_str("  ephemeral");
        }
        if let Some(e) = str_at(a, "error_message") {
            line.push_str(&format!("  err={}", clip(e, 60)));
        }
        out.push(line);
    }
    out.join("\n")
}

/// Dual-case part lookup, mirroring the visualizer: genai serializes
/// PascalCase (`ToolCall`) while older snapshots use snake_case.
fn parts<'a>(content: &'a Value, pascal: &str, snake: &str) -> Vec<&'a Value> {
    match content {
        Value::Object(m) => m
            .get(pascal)
            .or(m.get(snake))
            .map(|v| vec![v])
            .unwrap_or_default(),
        Value::Array(arr) => arr
            .iter()
            .filter_map(|i| i.as_object().and_then(|m| m.get(pascal).or(m.get(snake))))
            .collect(),
        _ => Vec::new(),
    }
}

fn text_of(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Object(m) => m
            .get("Text")
            .or(m.get("text"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        Value::Array(arr) => arr
            .iter()
            .filter_map(|i| match i {
                Value::String(s) => Some(s.clone()),
                _ => i
                    .as_object()
                    .and_then(|m| m.get("Text").or(m.get("text")))
                    .and_then(Value::as_str)
                    .map(str::to_string),
            })
            .filter(|s| !s.trim().is_empty())
            .collect::<Vec<_>>()
            .join(" "),
        _ => String::new(),
    }
}

/// One line per history event. An assistant turn with parallel tool calls
/// emits one line per call, matching how the visualizer splits them.
pub fn history(entries: &[Value], width: usize) -> String {
    if entries.is_empty() {
        return "(no history)".to_string();
    }
    let mut out = Vec::new();
    for e in entries {
        let role = str_at(e, "role").unwrap_or("?");
        let content = e.get("content").unwrap_or(&Value::Null);
        let tag = match role {
            "System" | "system" => "sys ",
            "User" | "user" => "user",
            "Assistant" | "assistant" => "asst",
            "Tool" | "tool" => "tool",
            _ => "?   ",
        };
        let from = str_at(e, "from")
            .map(|f| format!(" [{}]", clip(&sender_label(f), 24)))
            .unwrap_or_default();

        let before = out.len();
        let text = text_of(content);
        let text = strip_envelope(&text);
        if !text.trim().is_empty() {
            out.push(format!("{tag}{from} {}", clip(text, width)));
        }
        // Both sides carry the call id: a parallel-call turn emits several of
        // each, and only the id pairs a response back to its call.
        for c in parts(content, "ToolCall", "tool_call") {
            let args = c
                .get("fn_arguments")
                .or(c.get("arguments"))
                .unwrap_or(&Value::Null);
            let args = if args.is_string() {
                args.as_str().unwrap_or_default().to_string()
            } else {
                args.to_string()
            };
            out.push(format!(
                "{tag}{from} →{}({})",
                tool_label(c),
                clip(&args, width)
            ));
        }
        for r in parts(content, "ToolResponse", "tool_response") {
            let body = r
                .get("content")
                .map(text_of)
                .unwrap_or_else(|| r.to_string());
            out.push(format!(
                "{tag}{from} ←{}: {}",
                tool_label(r),
                clip(&body, width)
            ));
        }
        for b in parts(content, "Binary", "binary") {
            let name = str_at(b, "filename")
                .or(str_at(b, "name"))
                .unwrap_or("unnamed");
            out.push(format!("{tag}{from} [binary {}]", clip(name, width)));
        }
        if parts(content, "ReasoningContent", "reasoning_content")
            .iter()
            .any(|v| v.as_str().is_some_and(|s| !s.trim().is_empty()))
        {
            out.push(format!("{tag}{from} (reasoning)"));
        }
        // An entry that rendered nothing still happened; dropping it reads
        // as "the message never landed".
        if out.len() == before {
            out.push(format!("{tag}{from} (empty)"));
        }
    }
    out.join("\n")
}

/// One line per recorded mock-LLM call. `outcome` is externally tagged, so a
/// scripted failure renders as `!<status>` rather than an empty answer.
pub fn request_summary(records: &[Value]) -> String {
    if records.is_empty() {
        return "(the mock LLM has not been called)".to_string();
    }
    let mut out = Vec::with_capacity(records.len());
    for r in records {
        let outcome = r.get("outcome").unwrap_or(&Value::Null);
        let said = if let Some(err) = outcome.get("error") {
            format!("!{}", err.get("status").unwrap_or(&Value::Null))
        } else if let Some(reply) = outcome.get("reply") {
            // A turn may carry text *and* tool calls; showing only the text
            // would hide the calls, which are the interesting half.
            let names: Vec<&str> = reply
                .get("tool_calls")
                .and_then(Value::as_array)
                .map(|c| c.iter().filter_map(|t| str_at(t, "name")).collect())
                .unwrap_or_default();
            let text = str_at(reply, "text").map(|t| clip(t, 50));
            match (text, names.is_empty()) {
                (Some(t), true) => t,
                (Some(t), false) => format!("{t} →{}", names.join(",")),
                (None, false) => format!("→{}", names.join(",")),
                (None, true) => String::new(),
            }
        } else {
            "(no outcome recorded)".to_string()
        };
        out.push(format!(
            "{:>3}  msgs={:<3} tools={:<3}  ask={:<50}  say={}",
            r.get("n").and_then(Value::as_u64).unwrap_or(0),
            r.get("message_count").and_then(Value::as_u64).unwrap_or(0),
            r.get("tools")
                .and_then(Value::as_array)
                .map(Vec::len)
                .unwrap_or(0),
            clip(strip_envelope(str_at(r, "last_user").unwrap_or("")), 50),
            said,
        ));
    }
    out.join("\n")
}

/// One line per SSE event: the name, then whichever of these fields the
/// payload carries. Generic rather than per-event — every name here is a real
/// field in `events.rs`, and every event must match at least one; both pinned.
fn event_line_fields() -> &'static [&'static str] {
    &[
        "id",
        "agent_id",
        "title",
        "status",
        "to",
        "msg_type",
        "urgency",
        "kind",
        "skill_name",
        "workstream",
        "reason",
        "provider",
        "question",
        "target_id",
        "callback_id",
        "fork_id",
        "from",
        "caller_id",
        "asker_id",
        "attached_by",
        "tier",
        "value",
        "host",
        "response",
        "by_user_id",
        "set_by_user_id",
        "stopped",
        "agents_cleared",
        "paused_since",
        "retrying",
        "cause",
        "error_message",
        "detail",
    ]
}

pub fn event_line(name: &str, data: &Value, width: usize) -> String {
    let mut parts = Vec::new();
    for f in event_line_fields() {
        let Some(v) = data.get(*f) else { continue };
        if v.is_null() {
            continue;
        }
        let shown = match v.as_str() {
            // Keyed on the value, not the field name: `to` carries a UUID
            // too, and a full one eats most of the line.
            Some(s) if looks_like_uuid(s) => short_id(s),
            Some(s) => clip(s, 40),
            None => clip(&v.to_string(), 40),
        };
        parts.push(format!("{f}={shown}"));
    }
    // `sender` is a typed object, not a flat string, on every message event.
    if let Some(sender) = data.get("sender") {
        let kind = str_at(sender, "kind").unwrap_or("?");
        match str_at(sender, "id") {
            Some(id) => parts.push(format!("from={kind}:{}", short_id(id))),
            None => parts.push(format!("from={kind}")),
        }
    }
    let line = format!("{name:28}  {}", parts.join(" "));
    clip(line.trim_end(), width)
}

/// Label a tool call or response as `name#call_id`. With no name field the
/// id stands alone rather than being echoed twice; with no id the name does.
fn tool_label(part: &Value) -> String {
    const FIELDS: &[&str] = &["fn_name", "name", "function_name", "tool_name"];
    let name = FIELDS.iter().find_map(|f| str_at(part, f));
    let id = str_at(part, "call_id");
    match (name, id) {
        (Some(n), Some(i)) => format!("{n}#{i}"),
        (Some(n), None) => n.to_string(),
        (None, Some(i)) => i.to_string(),
        (None, None) => "?".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn clip_splits_on_char_boundaries_not_bytes() {
        assert_eq!(clip("ünïcödé", 4), "ünï…");
        assert_eq!(clip("short", 40), "short");
    }

    #[test]
    fn clip_flattens_newlines_so_one_entry_stays_one_line() {
        assert_eq!(clip("a\nb", 10), "a⏎b");
        assert_eq!(clip("a\r\nb", 10), "a␍⏎b");
    }

    #[test]
    fn clip_truncates_by_chars_not_bytes_after_folding() {
        assert_eq!(clip("é\né\né", 3), "é⏎…");
    }

    /// Attachment-only entries carry no text part; dropping them would read
    /// as the message never having landed.
    #[test]
    fn binary_only_entries_still_render_a_line() {
        let entries = vec![json!({
            "role": "User",
            "content": [{ "Binary": { "filename": "shot.png" } }],
        })];
        assert_eq!(history(&entries, 80), "user [binary shot.png]");
    }

    #[test]
    fn an_entry_that_renders_nothing_is_still_reported() {
        let entries = vec![json!({ "role": "User", "content": [] })];
        assert_eq!(history(&entries, 80), "user (empty)");
    }

    #[test]
    fn parallel_tool_responses_are_named_so_they_pair_with_their_calls() {
        let entries = vec![json!({
            "role": "Tool",
            "content": [
                { "ToolResponse": { "call_id": "c1", "fn_name": "bash", "content": "listing" } },
                { "ToolResponse": { "call_id": "read_file:0", "content": "body" } },
            ],
        })];
        let lines: Vec<String> = history(&entries, 80).lines().map(str::to_string).collect();
        assert_eq!(lines.len(), 2);
        assert!(lines[0].contains("←bash#c1: listing"), "got {}", lines[0]);
        // No name field — the id stands alone rather than being echoed twice.
        assert!(lines[1].contains("←read_file:0: body"), "got {}", lines[1]);
    }

    #[test]
    fn object_shaped_content_renders_like_a_single_part_array() {
        let entries = vec![json!({
            "role": "Assistant",
            "content": { "ToolCall": { "fn_name": "bash", "fn_arguments": { "command": "ls" } } },
        })];
        assert_eq!(history(&entries, 80), "asst →bash({\"command\":\"ls\"})");
    }

    #[test]
    fn width_bounds_the_rendered_payload() {
        let entries = vec![json!({ "role": "User", "content": "x".repeat(200) })];
        let out = history(&entries, 20);
        assert!(out.ends_with('…'));
        assert_eq!(out.chars().count(), "user ".len() + 20);
    }

    #[test]
    fn short_id_takes_eight_chars_and_tolerates_shorter_ids() {
        assert_eq!(short_id("abcdefgh-ijkl"), "abcdefgh");
        assert_eq!(short_id("abc"), "abc");
    }

    #[test]
    fn the_status_column_fits_the_longest_status() {
        let out = agents(&[json!({ "id": "a", "status": "reconnecting", "title": "T" })]);
        assert!(out.contains("reconnecting  T"), "got {out}");
    }

    #[test]
    fn agents_renders_one_line_each_with_optional_fields() {
        let out = agents(&[
            json!({ "id": "abcdefgh-1111", "status": "idle", "title": "Scout", "role": "researcher" }),
            json!({ "id": "12345678-2222", "status": "errored", "title": "Writer",
                    "error_message": "boom", "model": "mock" }),
        ]);
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), 2);
        assert!(lines[0].starts_with("abcdefgh"));
        assert!(lines[0].contains("role=researcher"));
        assert!(lines[1].contains("errored") && lines[1].contains("err=boom"));
        // Absent optional fields produce no empty `key=` noise.
        assert!(!lines[0].contains("model="));
    }

    #[test]
    fn agents_reports_emptiness_rather_than_a_blank_line() {
        assert_eq!(agents(&[]), "(no agents)");
    }

    #[test]
    fn history_emits_one_line_per_parallel_tool_call() {
        let entries = vec![json!({
            "role": "Assistant",
            "content": [
                { "Text": "checking both" },
                { "ToolCall": { "call_id": "c1", "fn_name": "bash", "fn_arguments": { "command": "ls" } } },
                { "ToolCall": { "call_id": "c2", "fn_name": "read_file", "fn_arguments": { "path": "a" } } },
            ],
        })];
        let lines: Vec<String> = history(&entries, 80).lines().map(str::to_string).collect();
        assert_eq!(lines.len(), 3, "text + one line per call");
        assert!(lines[0].contains("checking both"));
        assert!(lines[1].contains("→bash"));
        assert!(lines[2].contains("→read_file"));
    }

    #[test]
    fn history_renders_snake_case_parts_from_older_snapshots() {
        let entries = vec![json!({
            "role": "Tool",
            "content": [{ "tool_response": { "call_id": "bash:0", "content": "file listing" } }],
        })];
        assert!(history(&entries, 80).contains("←bash:0: file listing"));
    }

    /// The runtime frames every delivered message; left in, the header eats
    /// the whole line and the actual message never shows.
    #[test]
    fn the_delivery_envelope_is_stripped_so_the_body_is_visible() {
        let entries = vec![json!({
            "role": "User",
            "content": "[2026-08-12 14:03:11]\nFrom: Coordinator (agent:9f1c)\n\
                        Type: Standard\n\nrun the report",
        })];
        assert_eq!(history(&entries, 100), "user run the report");
    }

    #[test]
    fn a_body_that_is_not_enveloped_is_left_alone() {
        let entries = vec![json!({ "role": "Assistant", "content": "plain answer" })];
        assert_eq!(history(&entries, 100), "asst plain answer");
    }

    /// A reply that merely opens with `[` and mentions `Type:` is not an
    /// envelope; stripping it would silently swallow the first paragraph.
    #[test]
    fn envelope_stripping_needs_all_three_header_lines() {
        let entries = vec![json!({
            "role": "Assistant",
            "content": "[INFO] parsing\nType: record\n\nfound 3 rows",
        })];
        assert!(history(&entries, 200).contains("[INFO] parsing"));
    }

    /// `Type:` must be the third line. Searching for it anywhere lets a body
    /// that merely mentions it swallow every line above the match.
    #[test]
    fn a_body_mentioning_type_is_not_treated_as_a_header() {
        let entries = vec![json!({
            "role": "User",
            "content": "[t]\nFrom: harness\nkeep this line\nType: bogus\n\ntail",
        })];
        assert!(history(&entries, 200).contains("keep this line"));
    }

    #[test]
    fn an_envelope_with_an_empty_body_does_not_dump_its_header() {
        let entries = vec![json!({
            "role": "User",
            "content": "[t]\nFrom: harness (human user)\nType: Standard\n\n",
        })];
        assert_eq!(history(&entries, 200), "user (empty)");
    }

    /// Real ids are 36-char UUIDs, so showing `from` raw truncates away the
    /// very name it exists to carry.
    #[test]
    fn history_names_the_sender_rather_than_showing_its_id() {
        let uuid = "9f1c2d3e-624c-4d67-9c1b-aaaabbbbcccc";
        let cases = [
            (format!("user:{uuid}:Ada"), "Ada"),
            (format!("{uuid}:Coordinator"), "Coordinator"),
            ("self".to_string(), "self"),
            ("system".to_string(), "system"),
        ];
        for (from, want) in cases {
            let entries = vec![json!({ "role": "User", "content": "hello", "from": from })];
            let out = history(&entries, 80);
            assert_eq!(out, format!("user [{want}] hello"), "from={from}");
        }
    }

    /// `outcome` is externally tagged, so the answer sits one level deeper
    /// than it looks — reading `outcome.text` renders every call blank.
    #[test]
    fn request_summary_reads_text_through_the_outcome_tag() {
        let rows = vec![json!({
            "n": 1, "message_count": 2, "tools": ["bash"],
            "last_user": "[t]\nFrom: harness (human user)\nType: Standard\n\nhello",
            "outcome": { "reply": { "text": "Acknowledged.", "tool_calls": [] } },
        })];
        let out = request_summary(&rows);
        assert!(out.contains("say=Acknowledged."), "got {out}");
        assert!(out.contains("ask=hello"), "envelope stripped: {out}");
    }

    #[test]
    fn request_summary_names_tool_calls_and_flags_failures() {
        let rows = vec![
            json!({
                "n": 1,
                "outcome": { "reply": { "tool_calls": [{ "name": "bash" }, { "name": "read_file" }] } },
            }),
            json!({ "n": 2, "outcome": { "error": { "status": 429, "body": "{}" } } }),
        ];
        let lines: Vec<String> = request_summary(&rows).lines().map(str::to_string).collect();
        assert!(lines[0].contains("say=→bash,read_file"), "got {}", lines[0]);
        assert!(lines[1].contains("say=!429"), "got {}", lines[1]);
    }

    #[test]
    fn event_line_names_the_event_and_its_identifying_fields() {
        let uuid = "9f1c2d3e-624c-4d67-9c1b-aaaabbbbcccc";
        let out = event_line(
            "agent.status_changed",
            &json!({ "id": uuid, "status": "executing" }),
            200,
        );
        assert!(out.starts_with("agent.status_changed"), "got {out}");
        assert!(out.contains("id=9f1c2d3e") && out.contains("status=executing"));
        // The full UUID is noise on a one-line tail.
        assert!(!out.contains(uuid));
    }

    /// `sender` is a typed object on every message event, so a flat field
    /// scan alone would drop the one thing that says who sent it.
    #[test]
    fn event_line_flattens_the_typed_sender() {
        let out = event_line(
            "message.sent",
            &json!({ "sender": { "kind": "user", "id": "abcdefgh-1111" }, "msg_type": "standard" }),
            200,
        );
        assert!(out.contains("from=user:abcdefgh"), "got {out}");
        let system = event_line(
            "message.sent",
            &json!({ "sender": { "kind": "system" } }),
            200,
        );
        assert!(system.contains("from=system"), "got {system}");
    }

    /// `(variant, fields)` for each wire-visible struct variant of `SystemEvent`, read
    /// from the enum body only — scanning the whole file lets a field name
    /// from a test literal masquerade as a real event field.
    fn event_variants() -> Vec<(String, Vec<String>)> {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../saturn/src/events.rs");
        let src =
            std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        let body = src
            .split_once("pub enum SystemEvent {")
            .expect("SystemEvent enum")
            .1
            .split_once("\nimpl SystemEvent")
            .expect("end of enum")
            .0;

        let mut out: Vec<(String, Vec<String>)> = Vec::new();
        let mut skip_variant = false;
        let mut fields = None;
        for line in body.lines() {
            let indent = line.len() - line.trim_start().len();
            let t = line.trim_end();
            if indent == 4 && matches!(t.trim(), "#[serde(skip)]" | "#[serde(skip_serializing)]") {
                skip_variant = true;
            } else if indent == 4 && t.ends_with('{') {
                fields = if std::mem::take(&mut skip_variant) {
                    None
                } else {
                    let name = t.trim().trim_end_matches(" {").to_string();
                    out.push((name, Vec::new()));
                    Some(out.len() - 1)
                };
            } else if indent == 8 {
                if let (Some(index), Some((field, _))) = (fields, t.trim().split_once(':')) {
                    out[index].1.push(field.to_string());
                }
            }
        }
        assert!(out.len() > 40, "parsed only {} variants", out.len());
        out
    }

    /// Every allow-list field must be a real event field, matched as a whole
    /// declaration — a substring check would pass `name` off `skill_name`.
    #[test]
    fn every_allow_list_field_is_declared_by_some_event() {
        let declared: std::collections::HashSet<String> = event_variants()
            .into_iter()
            .flat_map(|(_, fields)| fields)
            .collect();
        for f in ["name", "type", "erro", "seq"] {
            assert!(!declared.contains(f), "`{f}` is not an event field");
        }
        for f in event_line_fields() {
            assert!(
                declared.contains(*f),
                "`{f}` is in the allow-list but no event declares it"
            );
        }
    }

    /// An event rendering as a bare name is unreadable — `watch` would show
    /// that a setting changed without ever showing the new value.
    #[test]
    fn every_event_renders_at_least_one_field() {
        let allow: std::collections::HashSet<&str> = event_line_fields().iter().copied().collect();
        // Payload-only variants carry nothing worth putting on a tail line.
        const NO_IDENTIFYING_FIELDS: &[&str] = &["StreamChunk", "ReasoningChunk"];

        let bare: Vec<String> = event_variants()
            .into_iter()
            .filter(|(name, fields)| {
                !NO_IDENTIFYING_FIELDS.contains(&name.as_str())
                    && !fields.is_empty()
                    && !fields.iter().any(|f| allow.contains(f.as_str()))
            })
            .map(|(name, _)| name)
            .collect();
        assert!(bare.is_empty(), "these render as a bare name: {bare:?}");
    }

    #[test]
    fn event_line_shows_the_recipient_and_the_failure_text() {
        let uuid = "6baaea34-5572-429f-829c-96684d79c18d";
        let sent = event_line("message.sent", &json!({ "to": uuid }), 200);
        // Shortened by value shape, not field name — `to` holds a UUID too.
        assert!(sent.contains("to=6baaea34"), "got {sent}");
        assert!(!sent.contains(uuid), "full UUID eats the line: {sent}");

        let errored = event_line("agent.errored", &json!({ "error_message": "boom" }), 200);
        assert!(errored.contains("error_message=boom"), "got {errored}");
    }

    #[test]
    fn event_line_leaves_non_uuid_values_intact() {
        let out = event_line(
            "x",
            &json!({ "title": "abcdefghijkl", "status": "idle" }),
            200,
        );
        assert!(out.contains("title=abcdefghijkl"), "got {out}");
        assert!(out.contains("status=idle"), "got {out}");
    }

    #[test]
    fn event_line_skips_absent_and_null_fields() {
        let out = event_line("x", &json!({ "id": "a", "status": null }), 200);
        assert!(!out.contains("status="), "got {out}");
    }

    #[test]
    fn request_summary_shows_text_and_tool_calls_together() {
        let rows = vec![json!({
            "n": 1,
            "outcome": { "reply": { "text": "checking", "tool_calls": [{ "name": "bash" }] } },
        })];
        let out = request_summary(&rows);
        assert!(out.contains("say=checking →bash"), "got {out}");
    }

    /// An unreadable record must say so — a blank answer is indistinguishable
    /// from a reply the mock genuinely made.
    #[test]
    fn request_summary_flags_a_record_it_cannot_read() {
        let out = request_summary(&[json!({ "n": 1 })]);
        assert!(out.contains("say=(no outcome recorded)"), "got {out}");
    }

    #[test]
    fn request_summary_reports_emptiness() {
        assert_eq!(request_summary(&[]), "(the mock LLM has not been called)");
    }

    #[test]
    fn a_bare_uuid_sender_falls_back_to_a_short_id() {
        let entries = vec![json!({
            "role": "User", "content": "hi", "from": "9f1c2d3e-624c-4d67-9c1b-aaaabbbbcccc",
        })];
        assert_eq!(history(&entries, 80), "user [9f1c2d3e] hi");
    }

    #[test]
    fn history_skips_empty_text_but_still_notes_reasoning() {
        let entries = vec![json!({
            "role": "Assistant",
            "content": [{ "Text": "   " }, { "ReasoningContent": "thinking hard" }],
        })];
        let out = history(&entries, 80);
        assert_eq!(out, "asst (reasoning)");
    }

    #[test]
    fn history_reports_emptiness_rather_than_a_blank_line() {
        assert_eq!(history(&[], 80), "(no history)");
    }
}
