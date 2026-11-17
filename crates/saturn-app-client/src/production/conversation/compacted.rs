//! Compaction keeps the agent's recent tool rows for the model as plain text
//! records (`tool#N name {args}`, `result#N name {metadata}`, omission
//! placeholders and one boundary excerpt; see
//! `saturn/src/context/working_history.rs`). The rows stay `from: self`
//! with the User role, but they are not prose, so the transcript renders them
//! as ordinary tool activity instead of "Agent message" cards.

use std::borrow::Cow;

use serde_json::Value;

use crate::models::{HistoryEntry, HistoryOrigin};

const BOUNDARY: &str = "\n[BOUNDARY EXCERPT - remainder omitted; ";
const BOUNDARY_END: &str = " tokens in full entry]";
const UNCONFIRMED: &str = " [execution unconfirmed]";
const PLACEHOLDER: &str = "[Historical tool ";
/// Ends agent prose the boundary excerpt cut short; the rest is gone.
const CUT: &str = "…";
const OMITTED: &str = " [omitted; ";
const OMITTED_END: &str = " bytes total]";

#[derive(Debug, PartialEq)]
pub(super) enum Item {
    Call {
        key: String,
        name: String,
        arguments: String,
    },
    Result {
        key: Option<String>,
        name: String,
        metadata: String,
    },
    Prose(String),
}

/// `None` unless the row is the agent's own compaction-projected tool row.
pub(super) fn items(entry: &HistoryEntry) -> Option<Vec<Item>> {
    if !entry.role.eq_ignore_ascii_case("user")
        || entry.from.as_deref() != Some("self")
        || !matches!(entry.origin, None | Some(HistoryOrigin::Agent))
    {
        return None;
    }
    let mut items = Vec::new();
    let mut projected = false;
    for part in entry.content.as_array()? {
        let text = part
            .get("Text")
            .or_else(|| part.get("text"))
            .and_then(Value::as_str)?;
        if let Some(body) = excerpt_body(text) {
            projected = true;
            let mut prose = Vec::new();
            for line in body.split('\n') {
                if let Some(item) = record(line) {
                    flush(&mut prose, &mut items);
                    items.push(item);
                } else if !fragment(line) {
                    prose.push(line);
                }
            }
            flush(&mut prose, &mut items);
            let last = body.trim_end().rsplit('\n').next().unwrap_or_default();
            if record(last).is_none() && !fragment(last) {
                if let Some(Item::Prose(text)) = items.last_mut() {
                    mark_cut(text);
                }
            }
        } else if let Some(item) = (!text.contains('\n')).then(|| record(text)).flatten() {
            projected = true;
            items.push(item);
        } else if placeholder(text) {
            projected = true;
        } else if !text.trim().is_empty() {
            items.push(Item::Prose(text.to_owned()));
        }
    }
    projected.then_some(items)
}

/// Agent prose excerpted at the compaction boundary keeps its text, without
/// the model-facing marker, and ends in "…" so it does not read as complete.
pub(super) fn boundary_prose(text: &str) -> Cow<'_, str> {
    match excerpt_body(text) {
        Some(body) if !body.trim().is_empty() => {
            let mut body = body.to_owned();
            mark_cut(&mut body);
            Cow::Owned(body)
        }
        Some(_) => Cow::Borrowed(""),
        None => Cow::Borrowed(text),
    }
}

fn mark_cut(text: &mut String) {
    text.truncate(text.trim_end().len());
    text.push_str(CUT);
}

fn excerpt_body(text: &str) -> Option<&str> {
    let (body, marker) = text.rsplit_once(BOUNDARY)?;
    let tokens = marker.strip_suffix(BOUNDARY_END)?;
    digits(tokens).then_some(body)
}

fn record(line: &str) -> Option<Item> {
    if let Some(rest) = line.strip_prefix("tool#") {
        let (ordinal, name, arguments) = fields(rest)?;
        let arguments = arguments.strip_suffix(UNCONFIRMED).unwrap_or(arguments);
        return Some(Item::Call {
            key: key(ordinal, name),
            name: name.to_owned(),
            arguments: arguments.to_owned(),
        });
    }
    let rest = line.strip_prefix("result#")?;
    if let Some(metadata) = rest.strip_prefix("? unknown ") {
        return metadata.starts_with('{').then(|| Item::Result {
            key: None,
            name: "Tool".into(),
            metadata: metadata.to_owned(),
        });
    }
    let (ordinal, name, metadata) = fields(rest)?;
    Some(Item::Result {
        key: Some(key(ordinal, name)),
        name: name.to_owned(),
        metadata: metadata.to_owned(),
    })
}

/// `<ordinal> <name> <json>`. Metadata is always an object; arguments are any
/// JSON value (providers can leave them stringified, unparsed or null), and
/// either may be cut short with an `[omitted; N bytes total]` marker.
fn fields(rest: &str) -> Option<(&str, &str, &str)> {
    let (ordinal, rest) = rest.split_once(' ')?;
    let (name, payload) = rest.split_once(' ')?;
    (digits(ordinal) && !name.is_empty() && json_payload(payload))
        .then_some((ordinal, name, payload))
}

fn json_payload(payload: &str) -> bool {
    let value = payload.strip_suffix(UNCONFIRMED).unwrap_or(payload);
    if value.starts_with(['{', '[']) || serde_json::from_str::<Value>(value).is_ok() {
        return true;
    }
    // A bounded scalar is cut mid-value, so only its opening can be checked.
    value
        .rsplit_once(OMITTED)
        .and_then(|(head, marker)| marker.strip_suffix(OMITTED_END).map(|bytes| (head, bytes)))
        .is_some_and(|(head, bytes)| {
            digits(bytes) && head.starts_with(|c: char| c == '"' || c == '-' || c.is_ascii_digit())
        })
}

/// Ordinals restart per compaction; the name narrows reuse across generations.
fn key(ordinal: &str, name: &str) -> String {
    format!("compacted:{ordinal}:{name}")
}

fn placeholder(text: &str) -> bool {
    text.starts_with(PLACEHOLDER) && text.ends_with(']') && !text.contains('\n')
}

/// A record or placeholder cut short by the boundary excerpt.
fn fragment(line: &str) -> bool {
    line.starts_with("tool#") || line.starts_with("result#") || line.starts_with(PLACEHOLDER)
}

fn digits(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit())
}

fn flush(prose: &mut Vec<&str>, items: &mut Vec<Item>) {
    let text = prose.join("\n");
    prose.clear();
    if !text.trim().is_empty() {
        items.push(Item::Prose(text));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use saturn_app_client::surfaces::conversation::{ActivityDetail, TranscriptEntry};
    use serde_json::json;

    /// Producer output pinned by `saturn` `working_history` tests.
    const FIXTURE: &str = include_str!("fixtures/compacted_history.json");

    fn rows() -> Vec<HistoryEntry> {
        let fixture: Value = serde_json::from_str(FIXTURE).unwrap();
        serde_json::from_value(fixture["rows"].clone()).unwrap()
    }

    fn entry(origin: Option<&str>, from: &str, content: Value) -> HistoryEntry {
        serde_json::from_value(json!({"origin":origin,"role":"User","from":from,
            "content":content,"seq":1,"created_at":1.0}))
        .unwrap()
    }

    fn texts(entries: &[TranscriptEntry]) -> Vec<String> {
        let mut out = Vec::new();
        for entry in entries {
            match entry {
                TranscriptEntry::Assistant { text, .. } => out.push(text.clone()),
                TranscriptEntry::Activity(block) => {
                    for event in &block.events {
                        out.push(event.arrival_label.clone());
                        match &event.detail {
                            ActivityDetail::Tool { name, detail, .. } => {
                                out.push(name.clone());
                                out.push(detail.clone());
                            }
                            ActivityDetail::System { origin, detail } => {
                                out.push(origin.clone());
                                out.push(detail.clone());
                            }
                            _ => {}
                        }
                    }
                }
                _ => {}
            }
        }
        out
    }

    fn tools(entries: &[TranscriptEntry]) -> Vec<(String, String)> {
        entries
            .iter()
            .filter_map(|entry| match entry {
                TranscriptEntry::Activity(block) => Some(&block.events),
                _ => None,
            })
            .flatten()
            .filter_map(|event| match &event.detail {
                ActivityDetail::Tool { name, status, .. } => Some((name.clone(), status.clone())),
                _ => None,
            })
            .collect()
    }

    fn prose(entries: &[TranscriptEntry]) -> Vec<&str> {
        entries
            .iter()
            .filter_map(|entry| match entry {
                TranscriptEntry::Assistant { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect()
    }

    fn project(rows: &[HistoryEntry]) -> Vec<TranscriptEntry> {
        super::super::history::entries_with_stream(rows, vec![], "agent", "Agent", "u", None)
    }

    #[test]
    fn compacted_tool_records_render_as_tool_activity_not_agent_messages() {
        let mut legacy = rows();
        for row in &mut legacy {
            if row.origin == Some(HistoryOrigin::Agent) {
                row.origin = None;
            }
        }
        for rows in [rows(), legacy] {
            let entries = project(&rows);
            let visible = texts(&entries);
            for leak in [
                "Agent message",
                "tool#",
                "result#",
                "[Historical tool",
                "BOUNDARY EXCERPT",
                "[execution unconfirmed]",
            ] {
                assert!(
                    visible.iter().all(|text| !text.contains(leak)),
                    "{leak} leaked into {visible:#?}"
                );
            }
            assert_eq!(
                tools(&entries),
                [
                    ("bash", "Completed"),
                    ("read_file", "Completed"),
                    ("bash", "Failed"),
                    ("write_file", "Called"),
                    ("Tool", "Completed"),
                    ("bash", "Completed"),
                    ("list_watchers", "Completed"),
                ]
                .map(|(name, status)| (name.to_owned(), status.to_owned()))
            );
            assert_eq!(
                prose(&entries),
                [
                    "Reading the build log first.",
                    "Build is green; running the flaky test.",
                    "Checking watchers.",
                    "Done; the flaky test is tracked in notes.md.",
                ]
            );
            assert!(visible.iter().any(|text| text == "Context compacted"));
            assert!(visible
                .iter()
                .any(|text| text.contains("tail -400 build.log")));
            assert!(visible.iter().any(|text| text.contains("exit status 101")));
        }
    }

    #[test]
    fn excerpts_drop_cut_records_and_keep_agent_prose() {
        let row = entry(
            Some("agent"),
            "self",
            json!([{"Text":"Plan:\ntool#4 bash {\"command\":\"ls\"}\nresult#4 bash {\"exit_code\":0}\ntool#5 read_fi\n[BOUNDARY EXCERPT - remainder omitted; 88 tokens in full entry]"}]),
        );
        assert_eq!(
            items(&row).unwrap(),
            [
                Item::Prose("Plan:".into()),
                Item::Call {
                    key: "compacted:4:bash".into(),
                    name: "bash".into(),
                    arguments: r#"{"command":"ls"}"#.into()
                },
                Item::Result {
                    key: Some("compacted:4:bash".into()),
                    name: "bash".into(),
                    metadata: r#"{"exit_code":0}"#.into()
                },
            ]
        );
        let empty = entry(
            None,
            "self",
            json!([{"Text":"tool#\n[BOUNDARY EXCERPT - remainder omitted; 72 tokens in full entry]"}]),
        );
        assert_eq!(items(&empty).unwrap(), []);
        let cut_prose = entry(
            Some("agent"),
            "self",
            json!([{"Text":"Plan:\ntool#4 bash {\"command\":\"ls\"}\nThen I will rea \n[BOUNDARY EXCERPT - remainder omitted; 88 tokens in full entry]"}]),
        );
        assert_eq!(
            items(&cut_prose).unwrap(),
            [
                Item::Prose("Plan:".into()),
                Item::Call {
                    key: "compacted:4:bash".into(),
                    name: "bash".into(),
                    arguments: r#"{"command":"ls"}"#.into()
                },
                Item::Prose("Then I will rea…".into()),
            ]
        );
        for (text, shown) in [
            (
                "Long answer\n[BOUNDARY EXCERPT - remainder omitted; 9 tokens in full entry]",
                "Long answer…",
            ),
            (
                "Long answer \n\n[BOUNDARY EXCERPT - remainder omitted; 9 tokens in full entry]",
                "Long answer…",
            ),
            (
                " \n[BOUNDARY EXCERPT - remainder omitted; 9 tokens in full entry]",
                "",
            ),
            ("A complete answer.", "A complete answer."),
        ] {
            assert_eq!(boundary_prose(text), shown, "{text}");
        }
    }

    #[test]
    fn compaction_notice_stays_first_and_cut_prose_is_marked() {
        let mut rows = rows();
        let mut excerpt = rows[1].clone();
        excerpt.role = "Assistant".into();
        excerpt.seq = Some(1_000);
        excerpt.content = json!([{"Text":"Here is my long plan. lorem ipsum dolor\n[BOUNDARY EXCERPT - remainder omitted; 2007 tokens in full entry]"}]);
        rows.insert(1, excerpt);
        let entries = project(&rows);
        let TranscriptEntry::Activity(first) = &entries[0] else {
            panic!("compaction notice is not first: {:#?}", texts(&entries));
        };
        assert_eq!(first.events[0].arrival_label, "Context compacted");
        assert!(matches!(
            &first.events[0].detail,
            ActivityDetail::System { detail, .. }
                if detail == "Earlier context was compacted. The internal summary is not shown."
        ));
        assert_eq!(
            prose(&entries)[..2],
            [
                "Here is my long plan. lorem ipsum dolor…",
                "Reading the build log first."
            ]
        );
        assert!(texts(&entries)
            .iter()
            .all(|text| !text.contains("BOUNDARY EXCERPT")));
    }

    #[test]
    fn calls_accept_any_json_arguments() {
        let call = |ordinal: &str, name: &str, arguments: &str| Item::Call {
            key: format!("compacted:{ordinal}:{name}"),
            name: name.into(),
            arguments: arguments.into(),
        };
        let stringified = r#"tool#2 bash "{\"command\":\"ls\"}""#;
        assert_eq!(
            items(&entry(
                Some("agent"),
                "self",
                json!([{ "Text": stringified }])
            ))
            .unwrap(),
            [call("2", "bash", r#""{\"command\":\"ls\"}""#)]
        );
        let row = entry(
            Some("agent"),
            "self",
            json!([
                {"Text":"Checking."},
                {"Text":"tool#3 list_watchers null"},
                {"Text":"tool#4 bash \"{\\\"command [omitted; 900 bytes total] [execution unconfirmed]"},
                {"Text":"tool#5 count 42"},
                {"Text":"tool#6 flags [true, false]"},
            ]),
        );
        assert_eq!(
            items(&row).unwrap(),
            [
                Item::Prose("Checking.".into()),
                call("3", "list_watchers", "null"),
                call("4", "bash", r#""{\"command [omitted; 900 bytes total]"#),
                call("5", "count", "42"),
                call("6", "flags", "[true, false]"),
            ]
        );
        for prose in [
            "tool#1 is flaky today",
            "tool#1 is 5 times slower",
            "tool#1 is \"stuck\" again",
            "tool#1 is nullable",
        ] {
            let row = entry(Some("agent"), "self", json!([{ "Text": prose }]));
            assert_eq!(items(&row), None, "{prose}");
        }
    }

    #[test]
    fn other_senders_and_ordinary_self_rows_are_not_reinterpreted() {
        let record = json!([{"Text":"tool#1 bash {\"command\":\"ls\"}"}]);
        for row in [
            entry(Some("agent"), "agent-2:Atlas", record.clone()),
            entry(Some("user"), "user:u:Person", record.clone()),
            entry(Some("runtime"), "self", record.clone()),
            entry(
                Some("agent"),
                "self",
                json!([{"Text":"tool#1 is flaky today"}]),
            ),
            entry(Some("agent"), "self", json!("tool#1 bash {}")),
        ] {
            assert_eq!(items(&row), None, "{row:?}");
        }
        let inter_agent = entry(Some("agent"), "agent-2:Atlas", record);
        assert!(texts(&project(&[inter_agent]))
            .iter()
            .any(|text| text == "Agent message"));
    }
}
