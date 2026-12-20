use std::collections::HashMap;

use saturn_app_client::surfaces::conversation::*;

use super::super::projection;
use super::super::timeline::{chronological, Timed};

#[derive(Clone, PartialEq)]
pub(super) struct Canonical {
    rows: Vec<(f64, Option<i64>, TranscriptEntry)>,
    pub(super) dates: HashMap<String, RecordedMessageDate>,
}

pub(super) fn boundary<'a>(
    rows: impl Iterator<Item = (f64, &'a TranscriptEntry)>,
    at: f64,
) -> Option<(f64, String)> {
    rows.filter(|(time, entry)| *time >= at && !matches!(entry, TranscriptEntry::Activity(_)))
        .min_by(|a, b| a.0.total_cmp(&b.0))
        .map(|(time, entry)| (time, entry.id().to_owned()))
}

impl Canonical {
    // Dense callbacks can run out mid-transcript, well above the list start.
    pub(super) fn boundary(&self, ask: Option<(f64, String)>, at: f64) -> Option<String> {
        let row = boundary(
            self.rows
                .iter()
                .map(|(time, _, entry)| (time * 1000.0, entry)),
            at,
        );
        row.into_iter()
            .chain(ask)
            .min_by(|a, b| a.0.total_cmp(&b.0))
            .map(|(_, id)| id)
    }
}

#[cfg(test)]
pub(in super::super) fn entries_with_stream(
    rows: &[crate::models::HistoryEntry],
    asks: Vec<Timed<TranscriptEntry>>,
    agent: &str,
    name: &str,
    me: &str,
    stream: Option<&str>,
) -> Vec<TranscriptEntry> {
    entries_with_stream_replacement(rows, asks, agent, name, me, (stream, None))
}

#[cfg(test)]
fn entries_with_stream_replacement(
    rows: &[crate::models::HistoryEntry],
    asks: Vec<Timed<TranscriptEntry>>,
    agent: &str,
    name: &str,
    me: &str,
    preview: (Option<&str>, Option<i64>),
) -> Vec<TranscriptEntry> {
    let (stream, replacement) = preview;
    let stream = stream.filter(|text| !text.is_empty());
    let canonical = project_history(rows, agent, name, me);
    let mut entries = entries_from_canonical(&canonical, asks, (stream.is_some(), replacement));
    if let Some(text) = stream {
        entries.push(stream_entry(agent, text.to_owned()));
    }
    entries
}

pub(super) fn project_history(
    rows: &[crate::models::HistoryEntry],
    agent: &str,
    name: &str,
    me: &str,
) -> Canonical {
    let names = projection::tool_names(rows);
    let rows_projected = rows
        .iter()
        .flat_map(|row| {
            projection::history_entries_named(std::slice::from_ref(row), agent, name, me, &names)
                .into_iter()
                .map(|entry| (row.created_at, row.seq, entry))
        })
        .collect();
    Canonical {
        rows: rows_projected,
        dates: projection::recorded_dates(rows),
    }
}

pub(super) fn entries_from_canonical(
    canonical: &Canonical,
    mut asks: Vec<Timed<TranscriptEntry>>,
    preview: (bool, Option<i64>),
) -> Vec<TranscriptEntry> {
    let (stream, replacement) = preview;
    let mut timed: Vec<_> = canonical
        .rows
        .iter()
        .filter(|(_, seq, entry)| {
            !(stream
                && replacement.is_some()
                && *seq == replacement
                && matches!(entry, TranscriptEntry::Assistant { .. }))
        })
        .map(|(at, _, entry)| Timed::seconds(*at, entry.clone()))
        .collect();
    timed.append(&mut asks);
    // Coalesce only after Ask events and canonical rows share one chronology.
    let mut entries = chronological(timed);
    ScenePublication::fold_updates(entries.iter_mut().filter_map(|entry| match entry {
        TranscriptEntry::Scene { scene, .. } => Some(scene),
        _ => None,
    }));
    coalesce_activities(entries)
}

pub(super) fn append_live_entries(
    entries: &mut Vec<TranscriptEntry>,
    agent: &str,
    text: Option<&str>,
    reasoning: Option<&str>,
    text_streaming: bool,
) {
    let mut text = text.filter(|text| !text.is_empty());
    // An ended attempt's held prose is a real separator before new reasoning.
    // A raw stream with no visible text is not a separator.
    if !text_streaming {
        if let Some(text) = text.take() {
            entries.push(stream_entry(agent, text.to_owned()));
        }
    }
    if let Some(reasoning) = reasoning.filter(|text| !text.is_empty()) {
        // Live reasoning has the same chronology and grouping as its durable
        // activity, including when a stream exists but has not emitted text.
        append_transcript_entry(
            entries,
            TranscriptEntry::Activity(ActivityBlock {
                id: format!("stream-reasoning-{agent}"),
                events: vec![ActivityEvent {
                    tool_call_id: None,
                    id: format!("stream-reasoning-{agent}"),
                    arrival_label: "Thinking".into(),
                    detail: ActivityDetail::System {
                        origin: "Reasoning".into(),
                        detail: reasoning.to_owned(),
                    },
                }],
            }),
        );
    }
    if let Some(text) = text {
        entries.push(stream_entry(agent, text.to_owned()));
    }
}

fn stream_entry(agent: &str, text: String) -> TranscriptEntry {
    TranscriptEntry::Assistant {
        id: format!("{agent}-stream"),
        text,
        attachments: vec![],
        streaming: true,
    }
}

fn complete_tool(events: &mut Vec<ActivityEvent>, event: ActivityEvent) {
    if let (
        Some(call_id),
        ActivityDetail::Tool {
            name,
            status,
            detail,
        },
    ) = (&event.tool_call_id, &event.detail)
    {
        if status != "Called" {
            if let Some(pending) = events.iter_mut().rev().find(|pending| {
                pending.tool_call_id.as_ref() == Some(call_id)
                    && matches!(&pending.detail, ActivityDetail::Tool { status, .. } if status == "Called")
            }) {
                if let ActivityDetail::Tool { detail: arguments, .. } = &pending.detail {
                    pending.detail = ActivityDetail::Tool {
                        name: name.clone(), status: status.clone(),
                        detail: format!("Arguments\n{arguments}\n\nResult\n{detail}"),
                    };
                    pending.arrival_label = event.arrival_label;
                    return;
                }
            }
        }
    }
    events.push(event);
}

pub(super) fn append_transcript_entry(entries: &mut Vec<TranscriptEntry>, entry: TranscriptEntry) {
    match (entries.last_mut(), entry) {
        (Some(TranscriptEntry::Activity(first)), TranscriptEntry::Activity(mut next)) => {
            // Pending System activity and canonical history use the same promotion
            // path: retain the existing block key and each delivery's event key.
            for event in next.events.drain(..) {
                complete_tool(&mut first.events, event);
            }
        }
        (_, entry) => entries.push(entry),
    }
}

fn coalesce_activities(entries: Vec<TranscriptEntry>) -> Vec<TranscriptEntry> {
    let mut grouped = Vec::new();
    for entry in entries {
        append_transcript_entry(&mut grouped, entry);
    }
    grouped
}

#[cfg(test)]
mod timeline_projection_tests {
    use super::super::{HistoryEpoch, View};
    use super::*;
    use crate::models::{AskedQuestion, AskedQuestionStatus, Asker, HistoryEntry};
    use crate::production::conversation::asks::project_ask;

    #[test]
    fn scene_timeline_uses_owner_not_display_id_and_matches_reordered_results() {
        let scene = serde_json::json!({"scene_id":"431954bb-f8b8-41ef-86b6-c9f5039d2d6b", "title":"Sketch", "revision":1});
        let rows: Vec<HistoryEntry> = serde_json::from_value(serde_json::json!([
            {"role":"Assistant","created_at":1,"seq":1,"content":[{"Text":"Start"},{"ToolCall":{"call_id":"other","fn_name":"read_file"}},{"ToolCall":{"call_id":"first","fn_name":"publish_scene","fn_arguments":{"source":"program"}}}]},
            {"role":"Tool","created_at":2,"seq":2,"content":[{"ToolResponse":{"call_id":"first","content":scene.to_string()}},{"ToolResponse":{"call_id":"other","content":scene}}]},
            {"role":"Assistant","created_at":3,"seq":3,"content":[{"ToolCall":{"call_id":"second","fn_name":"publish_scene"}}]},
            {"role":"Tool","created_at":4,"seq":4,"content":[{"ToolResponse":{"call_id":"second","content":{"scene_id":scene["scene_id"],"title":"Sketch","revision":2}}}]}
        ])).unwrap();
        for owner in ["a", "b"] {
            let entries = entries_with_stream(&rows, vec![], owner, "Artist", "me", None);
            assert!(
                matches!(&entries[..], [TranscriptEntry::Assistant { .. }, TranscriptEntry::Activity(call), TranscriptEntry::Scene { agent_id, scene: card, .. }, TranscriptEntry::Activity(result), TranscriptEntry::Scene { scene: update, .. }]
                if call.events.len() == 1 && result.events.len() == 1 && agent_id == owner && !card.reference && card.revision == 2 && update.reference)
            );
        }
    }

    fn question(status: AskedQuestionStatus) -> AskedQuestion {
        AskedQuestion {
            skill_name: None,
            callback_id: "cb".into(),
            exchange_id: None,
            asker: Asker::User("u".into()),
            fork_id: "ephemeral-fork".into(),
            question: "snapshot question".into(),
            options: vec![],
            asked_at: 2_000.0,
            status,
        }
    }
    fn row(seq: i64, at: f64) -> HistoryEntry {
        HistoryEntry {
            integration_ids: Vec::new(),
            origin: None,
            msg_type: None,
            message_id: None,
            role: "user".into(),
            content: serde_json::Value::String(format!("message-{seq}")),
            from: Some("user:u:Person".into()),
            seq: Some(seq),
            created_at: at,
        }
    }
    fn id(entry: &TranscriptEntry) -> &str {
        match entry {
            TranscriptEntry::Human(message) => &message.id,
            TranscriptEntry::Activity(block) => &block.id,
            TranscriptEntry::Assistant { id, .. } => id,
            _ => "other",
        }
    }
    #[test]
    fn live_reasoning_extends_the_existing_tool_group_before_any_text() {
        let tool = TranscriptEntry::Activity(ActivityBlock {
            id: "first-tool".into(),
            events: vec![ActivityEvent {
                id: "call-1".into(),
                tool_call_id: Some("call-1".into()),
                arrival_label: "Read file".into(),
                detail: ActivityDetail::Tool {
                    name: "read_file".into(),
                    status: "Done".into(),
                    detail: "result".into(),
                },
            }],
        });
        for text in [None, Some(""), Some("Actual reply")] {
            let mut entries = vec![tool.clone()];
            append_live_entries(&mut entries, "agent", text, Some("Inspect next file"), true);
            let TranscriptEntry::Activity(block) = &entries[0] else {
                panic!("existing group moved");
            };
            assert_eq!(block.id, "first-tool");
            assert_eq!(block.events.len(), 2);
            assert_eq!(block.events[0].id, "call-1");
            let TranscriptEntry::Activity(original) = &tool else {
                unreachable!()
            };
            assert!(block.events[0] == original.events[0]);
            assert!(matches!(&block.events[1].detail,
                ActivityDetail::System { origin, detail }
                if origin == "Reasoning" && detail == "Inspect next file"));
            assert_eq!(
                entries.len(),
                if text == Some("Actual reply") { 2 } else { 1 }
            );
            if text == Some("Actual reply") {
                assert!(
                    matches!(&entries[1], TranscriptEntry::Assistant { text, streaming: true, .. } if text == "Actual reply")
                );
            }
        }
    }

    #[test]
    fn ended_prose_remains_before_the_next_attempts_reasoning() {
        let mut entries = vec![];
        append_live_entries(
            &mut entries,
            "agent",
            Some("Previous reply"),
            Some("Next attempt"),
            false,
        );
        assert!(
            matches!(&entries[0], TranscriptEntry::Assistant { text, .. } if text == "Previous reply")
        );
        assert!(matches!(&entries[1], TranscriptEntry::Activity(block)
            if matches!(&block.events[0].detail, ActivityDetail::System { detail, .. } if detail == "Next attempt")));
        assert_eq!(entries.len(), 2);
    }

    #[test]
    fn live_reasoning_never_crosses_a_message_or_an_unrelated_agent() {
        let mut entries = entries_with_stream(&[row(1, 1.0)], vec![], "agent", "Agent", "u", None);
        let first = entries[0].clone();
        append_live_entries(&mut entries, "agent", None, Some("New turn"), false);
        assert!(entries[0] == first);
        assert!(
            matches!(&entries[1], TranscriptEntry::Activity(block) if block.id == "stream-reasoning-agent")
        );
        let unchanged = entries.clone();
        append_live_entries(&mut entries, "other", Some(""), None, false);
        assert!(entries == unchanged);
    }

    #[test]
    fn canonical_append_never_duplicates_its_live_preview_or_removes_old_assistants() {
        let assistant = |seq| HistoryEntry {
            role: "assistant".into(),
            content: serde_json::json!("identical response"),
            ..row(seq, seq as f64)
        };
        let rows = [assistant(1), row(2, 2.0), assistant(3)];
        let live = entries_with_stream_replacement(
            &rows,
            vec![],
            "agent",
            "Agent",
            "u",
            (Some("identical response"), Some(3)),
        );
        assert_eq!(
            live.iter().map(id).collect::<Vec<_>>(),
            ["history-1", "history-2", "agent-stream"]
        );
        let settled =
            entries_with_stream_replacement(&rows, vec![], "agent", "Agent", "u", (None, Some(3)));
        assert_eq!(
            settled.iter().map(id).collect::<Vec<_>>(),
            ["history-1", "history-2", "history-3"]
        );
        assert_eq!(rows.len(), 3);
        let empty = entries_with_stream_replacement(
            &rows,
            vec![],
            "agent",
            "Agent",
            "u",
            (Some(""), Some(3)),
        );
        assert_eq!(empty.len(), settled.len());
        let legacy = HistoryEntry {
            seq: None,
            ..assistant(1)
        };
        let live = entries_with_stream_replacement(
            &[legacy],
            vec![],
            "agent",
            "Agent",
            "u",
            (Some("preview"), None),
        );
        assert_eq!(
            live.len(),
            2,
            "unknown sequence cannot hide an older canonical row"
        );
    }

    #[test]
    fn paging_identity_is_snapshot_cursor_even_when_an_old_ask_stays_first() {
        let asks = || {
            project_ask(
                question(AskedQuestionStatus::Pending),
                "Person".into(),
                "Agent".into(),
            )
        };
        let mut view = View {
            epoch: Some(HistoryEpoch {
                session: 1,
                revision: 2,
            }),
            generation: 3,
            ..Default::default()
        };
        let mut previous = None;
        for seq in [40, 30, 20] {
            view.snapshot.entries = vec![row(seq, seq as f64)];
            view.snapshot.offset += 10;
            let entries =
                entries_with_stream(&view.snapshot.entries, asks(), "agent", "Agent", "u", None);
            assert_eq!(entries[0].id(), "ask-cb");
            let cursor = view.older_cursor().unwrap();
            assert_eq!(cursor.before_seq, Some(seq));
            assert_ne!(previous, Some(cursor.clone()));
            previous = Some(cursor);
        }
        view.snapshot.entries = vec![];
        assert!(view.older_cursor().unwrap().before_seq.is_none());
        assert_eq!(view.older_cursor().unwrap().offset, 30);
        view.generation += 1;
        assert_ne!(view.older_cursor(), previous);
    }
    #[test]
    fn actual_projectors_merge_history_ask_human_and_later_snapshot_answer() {
        let asks = project_ask(
            question(AskedQuestionStatus::Resolved {
                response: "answer".into(),
                options: vec![],
                at: 4_000.0,
            }),
            "Person".into(),
            "Agent".into(),
        );
        let entries = entries_with_stream(
            &[row(1, 1.0), row(3, 3.0)],
            asks,
            "agent",
            "Agent",
            "u",
            None,
        );
        assert_eq!(
            entries.iter().map(id).collect::<Vec<_>>(),
            ["history-1", "ask-cb", "history-3", "ask-cb-answer"]
        );
        let TranscriptEntry::Activity(question) = &entries[1] else {
            panic!("question")
        };
        let ActivityDetail::Ask(question) = &question.events[0].detail else {
            panic!("ask")
        };
        assert!(question.answer.is_none());
        assert!(question.delivery == AskDelivery::Snapshot);
        let TranscriptEntry::Activity(answer) = &entries[3] else {
            panic!("answer")
        };
        let ActivityDetail::Ask(answer) = &answer.events[0].detail else {
            panic!("answer ask")
        };
        assert_eq!(answer.answer.as_deref(), Some("answer"));
        assert_eq!(answer.presentation, AskPresentation::SeparateAnswer);
        assert!(answer.delivery == AskDelivery::Snapshot);
    }
    #[test]
    fn old_ask_does_not_append_after_current_history_or_stream() {
        let asks = project_ask(
            question(AskedQuestionStatus::Pending),
            "Person".into(),
            "Agent".into(),
        );
        let entries =
            entries_with_stream(&[row(3, 3.0)], asks, "agent", "Agent", "u", Some("live"));
        assert_eq!(
            entries.iter().map(id).collect::<Vec<_>>(),
            ["ask-cb", "history-3", "agent-stream"]
        );
    }
    fn tool(seq: i64, at: f64, completed: bool) -> HistoryEntry {
        HistoryEntry {
            integration_ids: Vec::new(),
            origin: None,
            msg_type: None,
            message_id: None,
            role: if completed { "tool" } else { "assistant" }.into(),
            content: if completed {
                serde_json::json!({ "ToolResponse": { "fn_name": "read_file" } })
            } else {
                serde_json::json!({ "ToolCall": { "fn_name": "read_file" } })
            },
            from: None,
            seq: Some(seq),
            created_at: at,
        }
    }
    fn activity(entry: &TranscriptEntry) -> &ActivityBlock {
        let TranscriptEntry::Activity(block) = entry else {
            panic!("activity")
        };
        block
    }
    fn identified_tool(seq: i64, call_id: &str, completed: bool, failed: bool) -> HistoryEntry {
        let mut row = tool(seq, seq as f64, completed);
        row.content = if completed {
            serde_json::json!([{"ToolResponse": {"call_id": call_id, "content": if failed {"{\"error\":\"test failure\"}"} else {"test output"}}}])
        } else {
            serde_json::json!([{"ToolCall": {"call_id": call_id, "fn_name": "read_file", "fn_arguments": {"path":"test.rs"}}}])
        };
        row
    }

    #[test]
    fn identified_tool_completion_updates_the_same_line_and_retains_both_details() {
        let call = identified_tool(1, "call-a", false, false);
        let pending = entries_with_stream(
            std::slice::from_ref(&call),
            vec![],
            "agent",
            "Agent",
            "u",
            None,
        );
        let done = entries_with_stream(
            &[call, identified_tool(2, "call-a", true, false)],
            vec![],
            "agent",
            "Agent",
            "u",
            None,
        );
        let before = activity(&pending[0]);
        let after = activity(&done[0]);
        assert_eq!(before.id, after.id);
        assert_eq!(after.events.len(), 1);
        assert_eq!(before.events[0].id, after.events[0].id);
        assert_eq!(activity_summary(&after.events), "Completed read_file…");
        let ActivityDetail::Tool { status, detail, .. } = &after.events[0].detail else {
            panic!("tool")
        };
        assert_eq!(status, "Completed");
        assert!(detail.contains("test.rs") && detail.contains("test output"));
    }

    #[test]
    fn extracted_task_prose_cannot_leak_through_expanded_call_or_completion_details() {
        use serde_json::json;
        for (payload, hidden) in [
            (
                json!({"purpose":"mcp_credential", "value":"synthetic-nested-hidden"}),
                "synthetic-nested-hidden",
            ),
            (
                json!({"response_mode":"private_artifact", "body":"synthetic-private-hidden"}),
                "synthetic-private-hidden",
            ),
        ] {
            let label = format!("Use {hidden} to inspect data");
            let arguments = json!({"query":payload.to_string(), "_task_description":label});
            for encoded in [false, true] {
                let arguments = if encoded {
                    json!(arguments.to_string())
                } else {
                    arguments.clone()
                };
                let rows: Vec<HistoryEntry> = serde_json::from_value(json!([
                    {"role":"Assistant", "origin":"agent", "created_at":1.0, "seq":1,
                     "content":[{"ToolCall":{"call_id":"protected-task", "fn_name":"search_agents",
                        "task_description":label, "fn_arguments":arguments}}]},
                    {"role":"Tool", "origin":"agent", "created_at":2.0, "seq":2,
                     "content":[{"ToolResponse":{"call_id":"protected-task", "content":{"results":[]}}}]}
                ])).unwrap();
                let canonical = serde_json::to_vec(&rows[0].content).unwrap();
                for snapshot in [&rows[..1], &rows[..]] {
                    let projected =
                        entries_with_stream(snapshot, vec![], "agent", "Agent", "u", None);
                    let block = activity(&projected[0]);
                    assert_eq!(block.events.len(), 1);
                    let event = &block.events[0];
                    assert!(!event.arrival_label.contains(hidden));
                    let ActivityDetail::Tool { name, detail, .. } = &event.detail else {
                        panic!("tool activity")
                    };
                    assert_eq!(name, "search_agents");
                    assert!(!detail.contains(hidden), "encoded={encoded}: {detail}");
                    assert!(
                        !detail.contains("_task_description"),
                        "encoded={encoded}: {detail}"
                    );
                }
                assert_eq!(serde_json::to_vec(&rows[0].content).unwrap(), canonical);
                assert_eq!(rows[0].content[0]["ToolCall"]["fn_arguments"], arguments);
            }
        }
    }

    #[test]
    fn native_task_named_arguments_remain_visible_without_extracted_ui_metadata() {
        use serde_json::json;
        for task in [None, Some(json!(null)), Some(json!(true))] {
            let arguments =
                json!({"_task_description":"native-argument-value", "query":"ordinary-query"});
            for encoded in [false, true] {
                let arguments = if encoded {
                    json!(arguments.to_string())
                } else {
                    arguments.clone()
                };
                let mut call = json!({"call_id":"native-task", "fn_name":"native_tool", "fn_arguments":arguments});
                if let Some(task) = &task {
                    call["task_description"] = task.clone();
                }
                let rows: Vec<HistoryEntry> = serde_json::from_value(json!([
                    {"role":"Assistant", "created_at":1.0, "seq":1, "content":[{"ToolCall":call}]}
                ]))
                .unwrap();
                let canonical = serde_json::to_vec(&rows[0].content).unwrap();
                let projected = entries_with_stream(&rows, vec![], "agent", "Agent", "u", None);
                let ActivityDetail::Tool { detail, .. } = &activity(&projected[0]).events[0].detail
                else {
                    panic!("tool activity")
                };
                assert!(detail.contains("_task_description"));
                assert!(detail.contains("native-argument-value"));
                assert!(detail.contains("ordinary-query"));
                assert_eq!(serde_json::to_vec(&rows[0].content).unwrap(), canonical);
                assert_eq!(rows[0].content[0]["ToolCall"]["fn_arguments"], arguments);
            }
        }
    }

    #[test]
    fn grouped_tool_results_update_their_own_pending_lines_out_of_order() {
        let rows = [
            identified_tool(1, "a", false, false),
            identified_tool(2, "b", false, false),
            identified_tool(3, "b", true, true),
            identified_tool(4, "a", true, false),
        ];
        let projected = entries_with_stream(&rows, vec![], "agent", "Agent", "u", None);
        let block = activity(&projected[0]);
        assert_eq!(
            block
                .events
                .iter()
                .map(|e| e.id.as_str())
                .collect::<Vec<_>>(),
            ["history-1-tool-0", "history-2-tool-0"]
        );
        assert_eq!(
            block
                .events
                .iter()
                .map(|e| e.arrival_label.as_str())
                .collect::<Vec<_>>(),
            ["Completed read_file", "Failed read_file"]
        );
    }

    #[test]
    fn unpaired_and_reused_call_ids_never_replace_a_completed_invocation() {
        let rows = [
            identified_tool(1, "a", false, false),
            identified_tool(2, "other", true, false),
            identified_tool(3, "a", true, false),
            identified_tool(4, "a", false, false),
            identified_tool(5, "a", true, false),
        ];
        let projected = entries_with_stream(&rows, vec![], "agent", "Agent", "u", None);
        let events = &activity(&projected[0]).events;
        assert_eq!(events.len(), 3);
        assert_eq!(
            events.iter().map(|e| e.id.as_str()).collect::<Vec<_>>(),
            ["history-1-tool-0", "history-2-tool-0", "history-4-tool-0"]
        );
    }

    #[test]
    fn adjacent_tool_call_and_response_share_one_two_event_disclosure() {
        let entries = entries_with_stream(
            &[tool(1, 1.0, false), tool(2, 2.0, true)],
            vec![],
            "agent",
            "Agent",
            "u",
            None,
        );
        assert_eq!(entries.len(), 1);
        let block = activity(&entries[0]);
        assert_eq!(block.id, "activity-history-1-tool-0");
        assert_eq!(
            block
                .events
                .iter()
                .map(|event| event.id.as_str())
                .collect::<Vec<_>>(),
            ["history-1-tool-0", "history-2-tool-0"]
        );
        assert_eq!(activity_summary(&block.events), "Completed read_file…");
    }
    #[test]
    fn adjacent_tool_question_and_later_answer_share_one_chronological_block() {
        let asks = project_ask(
            question(AskedQuestionStatus::Resolved {
                response: "answer".into(),
                options: vec![],
                at: 4_000.0,
            }),
            "Person".into(),
            "Agent".into(),
        );
        let entries =
            entries_with_stream(&[tool(1, 1.0, false)], asks, "agent", "Agent", "u", None);
        assert_eq!(entries.len(), 1);
        let block = activity(&entries[0]);
        assert_eq!(block.id, "activity-history-1-tool-0");
        assert_eq!(
            block
                .events
                .iter()
                .map(|event| event.id.as_str())
                .collect::<Vec<_>>(),
            ["history-1-tool-0", "ask-cb", "ask-cb-answer"]
        );
        assert_eq!(activity_summary(&block.events), "Agent answered Person…");
    }
    #[test]
    fn normal_content_breaks_adjacent_activity_groups() {
        let entries = entries_with_stream(
            &[tool(1, 1.0, false), row(2, 2.0), tool(3, 3.0, true)],
            vec![],
            "agent",
            "Agent",
            "u",
            None,
        );
        assert_eq!(entries.len(), 3);
        assert_eq!(activity(&entries[0]).events.len(), 1);
        assert!(matches!(&entries[1], TranscriptEntry::Human(_)));
        assert_eq!(activity(&entries[2]).events.len(), 1);
        assert_ne!(activity(&entries[0]).id, activity(&entries[2]).id);
    }
    #[test]
    fn arrival_promotion_retains_first_block_event_and_summary_prefix() {
        let before =
            entries_with_stream(&[tool(1, 1.0, false)], vec![], "agent", "Agent", "u", None);
        let first = activity(&before[0]);
        let asks = project_ask(
            question(AskedQuestionStatus::Resolved {
                response: "answer".into(),
                options: vec![],
                at: 4_000.0,
            }),
            "Person".into(),
            "Agent".into(),
        );
        let after = entries_with_stream(
            &[tool(1, 1.0, false), tool(3, 3.0, true)],
            asks,
            "agent",
            "Agent",
            "u",
            None,
        );
        assert_eq!(after.len(), 1);
        let promoted = activity(&after[0]);
        assert_eq!(first.id, promoted.id); // same keyed ActivityView / mounted outer summary
        assert_eq!(first.events[0].id, promoted.events[0].id); // same singleton promotion target
        assert_eq!(
            first.events[0].arrival_label,
            promoted.events[0].arrival_label
        );
        assert_eq!(
            promoted
                .events
                .iter()
                .map(|event| event.id.as_str())
                .collect::<Vec<_>>(),
            [
                "history-1-tool-0",
                "ask-cb",
                "history-3-tool-0",
                "ask-cb-answer"
            ]
        );
        assert_eq!(activity_summary(&promoted.events), "Agent answered Person…");
    }
}
