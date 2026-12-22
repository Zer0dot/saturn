use super::views::RequestView;
use super::*;
use dioxus::prelude::*;

fn render(root: fn() -> Element) -> String {
    let mut dom = VirtualDom::new(root);
    dom.rebuild_in_place();
    dioxus_ssr::render(&dom)
}

fn render_with<P: Clone + 'static>(props: P, root: fn(P) -> Element) -> String {
    let mut dom = VirtualDom::new_with_props(root, props);
    dom.rebuild_in_place();
    dioxus_ssr::render(&dom)
}

fn transcript(display: ConversationDisplay) -> String {
    render_with(
        display,
        |display| rsx! { Conversation { display, on_intent: |_| {} } },
    )
}

fn request_view(request: HumanRequest) -> String {
    render_with(
        request,
        |request| rsx! { RequestView { request, on_intent: |_| {} } },
    )
}

fn composer_view(display: ComposerDisplay) -> String {
    render_with(
        display,
        |display| rsx! { Composer { display, on_intent: |_| {}, on_attachments: |_| {} } },
    )
}

fn activity_view(block: ActivityBlock) -> String {
    render_with(
        block,
        |block| rsx! { ActivityView { block, on_intent: |_| {} } },
    )
}

fn message(sender: &str) -> HumanMessage {
    HumanMessage {
        id: "human-1".into(),
        sender_id: sender.into(),
        sender_name: "Person".into(),
        text: "Original".into(),
        attachments: vec![],
        can_edit: true,
    }
}

fn conversation() -> ConversationDisplay {
    ConversationDisplay {
        older_cursor: None,
        working: false,
        compacting: None,
        id: "history-test".into(),
        agent_name: "Atlas".into(),
        viewer_id: "viewer".into(),
        entries: vec![],
        recorded_dates: Default::default(),
        queue: vec![],
        history: HistoryState::Ready {
            has_older: false,
            loading_older: false,
        },
        reconnecting: false,
        scroll: ScrollState::Following,
    }
}

fn with_entries(entries: Vec<TranscriptEntry>) -> ConversationDisplay {
    ConversationDisplay {
        entries,
        ..conversation()
    }
}

fn with_queue(queue: Vec<QueuedMessage>) -> ConversationDisplay {
    ConversationDisplay {
        queue,
        ..conversation()
    }
}

fn assistant(id: &str, text: &str, streaming: bool) -> TranscriptEntry {
    TranscriptEntry::Assistant {
        id: id.into(),
        text: text.into(),
        streaming,
        attachments: vec![],
    }
}

fn queued(id: &str, sender: &str, state: QueueState) -> QueuedMessage {
    QueuedMessage {
        message: HumanMessage {
            id: id.into(),
            ..message(sender)
        },
        state,
    }
}

fn composer() -> ComposerDisplay {
    ComposerDisplay {
        height_owner: "fixture".into(),
        manual_height: None,
        id: "composer-test".into(),
        text: "Draft".into(),
        attachments: vec![],
        phase: ComposerPhase::Ready,
        local_uploads: false,
        agent_working: false,
        priority: true,
        readonly: false,
    }
}

fn file(id: &str, name: &str, detail: &str, state: AttachmentState) -> AttachmentDisplay {
    AttachmentDisplay {
        id: id.into(),
        name: name.into(),
        detail: detail.into(),
        state,
        image_src: None,
    }
}

fn request(id: &str, content: RequestContent, state: RequestState) -> HumanRequest {
    HumanRequest {
        id: id.into(),
        agent_name: "Atlas".into(),
        content,
        state,
    }
}

fn question(prompt: &str, options: &[&str], draft: &str) -> QuestionDisplay {
    QuestionDisplay {
        prompt: prompt.into(),
        options: options.iter().map(|option| (*option).into()).collect(),
        draft: draft.into(),
        withheld: vec![],
    }
}

fn questions(prompt: &str, options: &[&str], draft: &str) -> RequestContent {
    RequestContent::Questions(vec![question(prompt, options, draft)])
}

fn event(label: &str) -> ActivityEvent {
    ActivityEvent {
        tool_call_id: None,
        id: label.into(),
        arrival_label: label.into(),
        detail: ActivityDetail::System {
            origin: "Runtime".into(),
            detail: "Changed".into(),
        },
    }
}

fn system_events(id: &str, label: impl Fn(usize) -> String, count: usize) -> ActivityBlock {
    ActivityBlock {
        id: id.into(),
        events: (0..count)
            .map(|index| ActivityEvent {
                tool_call_id: None,
                id: format!("{id}-{index}"),
                arrival_label: label(index),
                detail: ActivityDetail::System {
                    origin: "Runtime".into(),
                    detail: format!("Detail {index}"),
                },
            })
            .collect(),
    }
}

fn ask_event(id: &str, presentation: AskPresentation) -> ActivityEvent {
    ActivityEvent {
        tool_call_id: None,
        id: id.into(),
        arrival_label: format!("Arrival {id}"),
        detail: ActivityDetail::Ask(AgentAsk {
            failure: None,
            open_id: None,
            continue_id: None,
            asker: "Atlas".into(),
            respondent: "Juniper".into(),
            question: "Full question".into(),
            answer: Some("Full answer".into()),
            presentation,
        }),
    }
}

/// The markup inside the first `<{open}...>...</{close}>` pair.
fn between<'a>(html: &'a str, open: &str, close: &str) -> &'a str {
    html.split(open)
        .nth(1)
        .unwrap()
        .split(close)
        .next()
        .unwrap()
}

#[test]
fn inline_summary_follows_latest_label_and_always_has_an_ellipsis() {
    let events = vec![event("Thinking"), event("Inspect current failures")];
    assert_eq!(activity_summary(&events), "Inspect current failures…");
    assert_eq!(activity_summary(&[]), "");
    assert_eq!(activity_summary(&[event("Thinking...")]), "Thinking…");
    assert_eq!(activity_summary(&[event("Thinking…")]), "Thinking…");
}

#[test]
fn inline_summary_uses_tool_identity_not_arguments_when_metadata_is_missing() {
    let mut tool = event("");
    tool.detail = ActivityDetail::Tool {
        name: "read_file".into(),
        status: "Called".into(),
        detail: "raw-secret-arguments".into(),
    };
    assert_eq!(activity_summary(&[tool.clone()]), "read_file…");
    tool.detail = ActivityDetail::Tool {
        name: String::new(),
        status: "Failed".into(),
        detail: "raw-secret-arguments".into(),
    };
    assert_eq!(activity_summary(&[tool]), "Tool activity…");
}

#[test]
fn summary_truncates_latest_label_at_complete_grapheme_boundaries() {
    use unicode_segmentation::UnicodeSegmentation;
    let family = "👩‍👩‍👧‍👦";
    let events = vec![event("Earlier"), event(&family.repeat(100))];
    let summary = activity_summary(&events);
    assert_eq!(summary, format!("{}…", family.repeat(95)));
    assert_eq!(summary.graphemes(true).count(), 96);
}

#[test]
fn inline_label_replacement_keeps_old_and_new_only_when_text_changes() {
    use super::views::ActivityLabelTransition;
    let mut transition = ActivityLabelTransition::default();
    transition.update("block-a", "thinking", "Thinking…".into());
    assert_eq!(transition.current, "Thinking…");
    assert!(transition.previous.is_none());
    transition.update("block-a", "call-1", "Read notes…".into());
    assert_eq!(transition.previous.as_deref(), Some("Thinking…"));
    assert_eq!(transition.current, "Read notes…");
    let revision = transition.revision;
    transition.update("block-a", "call-1", "Read notes…".into());
    assert_eq!(transition.revision, revision);
    transition.update("block-a", "call-2", "Read notes…".into());
    assert_eq!(transition.revision, revision);
    transition.update("block-a", "call-2", "Completed read_file…".into());
    assert_eq!(transition.current, "Completed read_file…");
    assert_eq!(transition.revision, revision);
    assert_eq!(transition.previous.as_deref(), Some("Thinking…"));
    transition.update("block-a", "call-3", "Inspect failures…".into());
    assert_eq!(transition.previous.as_deref(), Some("Completed read_file…"));
    assert!(transition.revision > revision);
    transition.update("block-b", "new-call", "New conversation…".into());
    assert!(transition.previous.is_none());
}

#[test]
fn inline_label_remounts_for_new_text_not_status_or_identical_labels() {
    use dioxus::dioxus_core::{AttributeValue, ElementId, Mutation};
    use std::{cell::RefCell, rc::Rc};

    fn tool(id: &str, label: &str, status: &str) -> ActivityEvent {
        ActivityEvent {
            id: id.into(),
            tool_call_id: Some(id.into()),
            arrival_label: label.into(),
            detail: ActivityDetail::Tool {
                name: "bash".into(),
                status: status.into(),
                detail: format!("Details for {id}"),
            },
        }
    }
    fn fixture(events: Rc<RefCell<Vec<ActivityEvent>>>) -> Element {
        rsx! { ActivityView { block: ActivityBlock {
            id: "stable-activity".into(), events: events.borrow().clone(),
        } } }
    }
    fn attribute_node(edits: &[Mutation], name: &str) -> Option<ElementId> {
        edits.iter().find_map(|edit| match edit {
            Mutation::SetAttribute {
                name: attribute,
                id,
                ..
            } if *attribute == name => Some(*id),
            _ => None,
        })
    }
    fn removed(edits: &[Mutation], node: ElementId) -> bool {
        edits.iter().any(|edit| {
            matches!(edit,
            Mutation::Remove { id } | Mutation::ReplaceWith { id, .. } if *id == node)
        })
    }
    fn loaded(edits: &[Mutation], node: ElementId) -> bool {
        edits
            .iter()
            .any(|edit| matches!(edit, Mutation::LoadTemplate { id, .. } if *id == node))
    }

    let events = Rc::new(RefCell::new(vec![tool(
        "first",
        "Inspect current state",
        "Called",
    )]));
    let mut dom = VirtualDom::new_with_props(fixture, events.clone());
    let initial = dom.rebuild_to_vec().edits;
    let details = initial
        .iter()
        .find_map(|edit| match edit {
            Mutation::SetAttribute {
                name: "id",
                value: AttributeValue::Text(value),
                id,
                ..
            } if value.starts_with("cv-activity-") => Some(*id),
            _ => None,
        })
        .expect("outer native disclosure");
    let mut current = attribute_node(&initial, "data-tool-label").expect("current label node");

    for (append, id, label, status, remount) in [
        (true, "second", "Check restored state", "Called", true),
        (false, "second", "Check restored state", "Completed", false),
        (true, "third", "Check restored state", "Called", false),
        (true, "fourth", "Called search_agents", "Called", true),
        (
            false,
            "fourth",
            "Completed search_agents",
            "Completed",
            false,
        ),
    ] {
        if append {
            events.borrow_mut().push(tool(id, label, status));
        } else {
            *events.borrow_mut().last_mut().unwrap() = tool(id, label, status);
        }
        dom.mark_dirty(ScopeId::APP);
        let edits = dom.render_immediate_to_vec().edits;
        let next = attribute_node(&edits, "data-tool-label").unwrap_or(current);
        if remount {
            assert!(
                removed(&edits, current),
                "new invocation must replace the current label: {edits:?}"
            );
            assert!(
                loaded(&edits, next),
                "replacement must create an actual label element: {edits:?}"
            );
        } else {
            assert_eq!(
                next, current,
                "status and identical labels retain the current node"
            );
            assert!(
                !removed(&edits, current) && !loaded(&edits, current),
                "unchanged animation identity must not remount: {edits:?}"
            );
        }
        assert!(
            !removed(&edits, details) && !loaded(&edits, details),
            "the outer disclosure must stay mounted: {edits:?}"
        );
        current = next;
    }
}

#[test]
fn only_sender_gets_processed_edit_and_never_processed_remove() {
    let own = transcript(with_entries(vec![TranscriptEntry::Human(message(
        "viewer",
    ))]));
    assert!(own.contains("aria-label=\"Edit\""));
    assert!(own.contains("class=\"cv-message-actions\""));
    assert!(own.contains("<svg"));
    assert!(!own.contains(">Remove<"));
    let other = transcript(with_entries(vec![TranscriptEntry::Human(message("other"))]));
    assert!(!other.contains("aria-label=\"Edit\""));
}

#[test]
fn pending_queue_and_other_sender_have_no_queue_actions() {
    let rows = vec![
        queued("human-1", "viewer", QueueState::Pending),
        queued("other", "other", QueueState::Queued),
    ];
    let html = transcript(with_queue(rows));
    for action in ["aria-label=\"Edit\"", ">Remove<"] {
        assert!(!html.contains(action), "{action}");
    }
    assert!(html.contains("role=\"status\">Pending</p>"));
}

#[test]
fn outstanding_receipts_are_read_only_and_only_unknown_offers_dismissal() {
    let rows = [
        QueueState::Pending,
        QueueState::Checking,
        QueueState::Unconfirmed,
    ]
    .into_iter()
    .enumerate()
    .map(|(index, state)| queued(&index.to_string(), "viewer", state))
    .collect();
    let html = render_with(with_queue(rows), |display| {
        rsx! { Conversation { display, can_clear_queue: true, on_intent: |_| {} } }
    });
    for label in ["Pending", "Checking history", "Delivery not confirmed"] {
        assert!(html.contains(label));
    }
    assert_eq!(html.matches(">Dismiss<").count(), 1);
    for action in ["aria-label=\"Edit\"", ">Remove<", ">Clear all<"] {
        assert!(!html.contains(action), "{action}");
    }
}

#[test]
fn queue_is_above_shared_composer() {
    let html = render(|| {
        let row = queued("human-1", "viewer", QueueState::Queued);
        let mut draft = composer();
        draft.agent_working = true;
        draft.priority = false;
        rsx! {
            Conversation { display: with_queue(vec![row]), on_intent: |_| {} }
            Composer { display: draft, on_intent: |_| {}, on_attachments: |_| {} }
        }
    });
    assert!(html.find("Queued messages").unwrap() < html.find("Message composer").unwrap());
    assert!(html.contains("aria-label=\"Queue\""));
}

#[test]
fn compact_composer_keeps_labeled_native_controls_and_one_input() {
    let html = render(|| {
        rsx! {
            Composer { display: composer(), placeholder: "What will you accomplish next?",
                on_intent: |_| {}, on_attachments: |_| {} }
        }
    });
    assert_eq!(html.matches("<textarea").count(), 1);
    assert!(html.contains("rows=\"1\""));
    assert!(html.contains("placeholder=\"What will you accomplish next?\""));
    assert!(html.contains("aria-label=\"Send\""));
    assert!(html.contains("class=\"cv-send\""));
    assert!(html.contains("Attach files"));
    assert!(html.contains("type=\"file\""));
    assert!(!html.contains("ui-button-primary"));
}

#[test]
fn composer_accepts_send_during_uploads_but_waiting_can_cancel_not_resend() {
    let mut display = composer();
    let uploading = AttachmentState::Uploading { percent: Some(30) };
    display
        .attachments
        .push(file("upload", "Notes", "Local", uploading));
    assert!(display.can_submit());
    let html = composer_view(ComposerDisplay {
        phase: ComposerPhase::WaitingUploads,
        ..composer()
    });
    assert!(html.contains("Waiting for uploads"));
    assert!(html.contains(">Cancel<"));
    assert!(!html.contains(">Send<"));
    assert!(html.contains("readonly"));
}

#[test]
fn upload_failure_offers_upload_retry_and_remove_not_partial_send() {
    let failed = AttachmentState::Failed("Upload failed".into());
    let html = composer_view(ComposerDisplay {
        phase: ComposerPhase::WaitingUploads,
        attachments: vec![file("upload", "Notes", "Local", failed)],
        ..composer()
    });
    assert!(html.contains(">Retry upload<"));
    assert!(html.contains(">Remove<"));
    assert!(!html.contains(">Send<"));
}

#[test]
fn failed_attachment_blocks_ready_composer_until_retry_or_removal() {
    let mut display = composer();
    display.text = "kept draft".into();
    let failed = AttachmentState::Failed("network".into());
    display
        .attachments
        .push(file("failed", "notes.pdf", "Local", failed));
    assert!(!display.can_submit());
    display.attachments[0].state = AttachmentState::Uploading { percent: Some(0) };
    assert!(display.can_submit());
    display.attachments[0].state = AttachmentState::Ready;
    assert!(display.can_submit());
    display.attachments.clear();
    assert!(display.can_submit());
}

#[test]
fn tool_approval_renders_preview_and_only_fixed_decisions() {
    let preview = "Tool: read\nPreview: <redacted>".into();
    let html = request_view(request(
        "approval",
        RequestContent::ToolApproval { preview },
        RequestState::Pending,
    ));
    assert!(html.contains("Tool approval · Atlas"));
    assert!(
        html.contains("Tool: read\nPreview: &#60;redacted&#62;"),
        "{html}"
    );
    assert!(html.contains(">Allow once</button>"));
    assert!(html.contains(">Deny</button>"));
    assert_eq!(html.matches("<button").count(), 2);
    assert!(!html.contains("<textarea"));
    assert!(!html.contains("<input"));
}

#[test]
fn protected_request_has_no_credential_input_or_value() {
    let label = "Issue tracker".into();
    let html = request_view(request(
        "protected",
        RequestContent::Protected { label },
        RequestState::Pending,
    ));
    assert!(html.contains("Provide securely"));
    assert!(html.contains("Protected credential request"));
    assert!(html.contains("aria-label=\"Refuse to answer\""));
    assert!(!html.contains("Minimize request"));
    assert!(!html.contains("<input"));
    assert!(!html.contains("<textarea"));
}

#[test]
fn shortcut_requires_an_unrepeated_uncomposed_control_enter() {
    assert!(answer_shortcut(true, false, false, false));
    for (control, modified, repeat, composing) in [
        (false, false, false, false),
        (true, true, false, false),
        (true, false, true, false),
        (true, false, false, true),
    ] {
        assert!(!answer_shortcut(control, modified, repeat, composing));
    }
}

#[test]
fn submit_requires_every_answer_in_a_live_form() {
    let submit = |second: &str, state: RequestState| {
        let html = request_view(request(
            "callback-a",
            RequestContent::Questions(vec![
                question("First", &[], "Answer"),
                question("Second", &[], second),
            ]),
            state,
        ));
        html.split("<button")
            .find(|button| button.contains(">Submit answers<"))
            .map(|button| !button.split('>').next().unwrap().contains("disabled"))
    };
    let both = "Second answer";
    assert_eq!(submit(" ", RequestState::Pending), None);
    assert_eq!(submit(both, RequestState::Pending), Some(true));
    assert_eq!(
        submit(both, RequestState::Failed("Retry".into())),
        Some(true)
    );
    for state in [
        RequestState::Delivering,
        RequestState::Submitting,
        RequestState::Declining,
    ] {
        assert_eq!(submit(both, state), Some(false));
    }
    let protected = RequestContent::Protected {
        label: "Protected".into(),
    };
    for content in [protected, RequestContent::Questions(vec![])] {
        let html = request_view(request("callback-a", content, RequestState::Pending));
        assert!(!html.contains("Submit answer"));
    }
}

#[test]
fn request_failure_keeps_the_draft() {
    let html = request_view(request(
        "request",
        questions("Which layout?", &["Compact"], "My custom answer"),
        RequestState::Failed("Answer not accepted".into()),
    ));
    assert!(html.contains("My custom answer"));
    assert!(html.contains("Answer not accepted"));
}

#[test]
fn withheld_option_renders_disabled_and_cannot_be_submitted() {
    let request = |draft: &str| {
        let mut prompt = question("Grant access to acme/api?", &["Approve", "Deny"], draft);
        prompt.withheld = vec!["Approve".into()];
        request(
            "grant",
            RequestContent::Questions(vec![prompt]),
            RequestState::Pending,
        )
    };
    let html = request_view(request(""));
    let select = |label: &str| {
        let start = html.find(&format!("aria-label=\"{label}\"")).unwrap();
        let tag_start = html[..start].rfind("<button").unwrap();
        let tag_end = start + html[start..].find('>').unwrap();
        html[tag_start..tag_end].to_string()
    };
    assert!(select("Approve").contains("disabled"), "{html}");
    assert!(!select("Deny").contains("disabled"), "{html}");
    assert!(html.contains("Refuse to answer"));
    for (draft, disabled) in [("Approve", true), (" approve ", true), ("Deny", false)] {
        let html = request_view(request(draft));
        let end = html.find(">Submit answer<").unwrap();
        let button = &html[html[..end].rfind("<button").unwrap()..end];
        assert_eq!(button.contains("disabled"), disabled, "{draft}: {button}");
    }
}

#[test]
fn request_markdown_uses_chat_renderer_for_prompt_and_options() {
    let prompt = "Choose **bold** and `code`\n\n- First\n- Second\n\n[Docs](https://example.com) [Unsafe](javascript:alert%281%29)\n\n<script>bad()</script>";
    let option = "**Recommended** — use `safe`\n\n[Details](https://example.com)";
    let html = request_view(request(
        "markdown-request",
        questions(prompt, &[option], ""),
        RequestState::Pending,
    ));
    assert!(html.contains("<strong") && html.contains(">bold</span></strong>"));
    assert!(html.contains(">Recommended</span></strong>"));
    assert!(html.contains("<ul") && html.contains(">First</span>"));
    assert!(html.contains("href=\"https://example.com\""));
    assert!(!html.contains("href=\"javascript:"));
    assert!(!html.contains("<script>"));
    assert!(html.contains("&#60;script&#62;"));
    assert!(html.contains("aria-pressed=\"false\""));
}

#[test]
fn ask_full_question_answer_and_snapshot_context_are_inspectable() {
    let ask = ask_event(
        "ask",
        AskPresentation::SeparateQuestion {
            answer_follows: false,
        },
    );
    let html = activity_view(ActivityBlock {
        id: "activity".into(),
        events: vec![ask],
    });
    for text in [
        "Full question",
        "Full answer",
        "Snapshot Ask",
        "Juniper’s conversation context",
    ] {
        assert!(html.contains(text), "{text}");
    }
    assert!(!html.contains("needs you"));
}

#[test]
fn retained_history_reconnect_and_reading_states_do_not_claim_sync_or_follow() {
    let html = render(|| {
        let display = ConversationDisplay {
            reconnecting: true,
            scroll: ScrollState::Reading { unseen: 7 },
            history: HistoryState::Ready {
                has_older: true,
                loading_older: true,
            },
            ..conversation()
        };
        rsx! {
            Conversation { display, on_intent: |_| {} }
            Composer { display: composer(), on_intent: |_| {}, on_attachments: |_| {} }
        }
    });
    for text in [
        "Reconnecting…",
        "Jump to latest · 7 new",
        "Loading older…",
        "Draft",
    ] {
        assert!(html.contains(text), "{text}");
    }
    assert!(!html.contains("Synced"));
}

#[test]
fn escaped_long_text_cannot_inject_markup() {
    let script = assistant("escape", "<script>never()</script>", false);
    let html = transcript(with_entries(vec![script]));
    assert!(html.contains("&#60;script&#62;never()&#60;/script&#62;"));
    assert!(!html.contains("<script"));
    assert!(!html.contains("</script"));
}

#[test]
fn readonly_composer_and_blocked_question_are_natively_disabled() {
    let html = render(|| {
        let mut display = composer();
        display.readonly = true;
        let request = request(
            "blocked",
            questions("Which?", &["Compact"], "Draft"),
            RequestState::Delivering,
        );
        rsx! { Composer { display, on_intent: |_| {}, on_attachments: |_| {} } RequestView { request, on_intent: |_| {} } }
    });
    assert!(html.contains("readonly"));
    assert!(html.contains("<fieldset class=\"cv-question\" disabled"));
    assert!(!composer().readonly);
}

#[test]
fn activity_status_updates_do_not_rewrite_arrival_labels_or_attribute_system_to_agent() {
    let mut events = vec![event("Instructions updated")];
    let summary = activity_summary(&events);
    events[0].detail = ActivityDetail::System {
        origin: "Configuration".into(),
        detail: "Changed again".into(),
    };
    assert_eq!(activity_summary(&events), summary);
    let html = activity_view(ActivityBlock {
        id: "system".into(),
        events: vec![event("Context compacted")],
    });
    assert!(html.contains("class=\"cv-activity-chevron\""));
    assert!(!html.contains("◇"));
    assert!(html.contains("Runtime"));
    assert!(!html.contains("cv-assistant"));
}

#[test]
fn controlled_attachment_preview_uses_common_named_dialog() {
    let html = render(|| {
        let mut attachment = file("image", "fixture.svg", "", AttachmentState::Ready);
        attachment.image_src = Some("/fixture.svg".into());
        rsx! { AttachmentPreview { id: "preview-test", attachment, on_close: |_| {} } }
    });
    assert!(html.contains("<dialog"));
    assert!(html.contains("aria-labelledby=\"preview-test-title\""));
    assert!(html.contains("alt=\"fixture.svg\""));
    assert!(html.contains("Close fixture.svg"));
}

#[test]
fn request_anchor_supports_programmatic_focus_without_an_extra_tab_stop() {
    let html = request_view(request(
        "request-anchor",
        questions("Which layout?", &[], ""),
        RequestState::Pending,
    ));
    assert_eq!(html.matches(" id=\"request-anchor\"").count(), 1);
    assert!(html.contains("tabindex=\"-1\""));
    assert!(html.contains("Request from Atlas"));
}

#[test]
fn queue_successor_anchors_and_announcement_survive_until_the_queue_is_empty() {
    let html = transcript(with_queue(vec![queued(
        "queued-focus",
        "viewer",
        QueueState::Queued,
    )]));
    assert!(html.contains("id=\"history-test-queue-queued-focus\""));
    assert!(html.contains("data-queue-id=\"queued-focus\""));
    assert!(html.contains("data-conversation-id=\"history-test\""));
    assert!(html.contains("aria-label=\"Queued message from Person\""));
    assert!(html.contains("tabindex=\"-1\""));
    assert!(html.contains("class=\"cv-sr-only cv-queue-status\" role=\"status\" aria-live=\"polite\" aria-atomic=\"true\""));
    let empty = transcript(conversation());
    assert!(empty.contains("cv-queue-status"));
    assert!(!empty.contains("data-queue-id"));
}

#[test]
fn request_outcome_has_a_persistent_atomic_polite_status_region() {
    for (state, submitting) in [
        (RequestState::Pending, false),
        (RequestState::Submitting, true),
    ] {
        let html = request_view(request(
            "focus-request",
            questions("Proceed?", &[], "Yes"),
            state,
        ));
        assert!(html.contains("id=\"focus-request\" tabindex=\"-1\""));
        assert!(html.contains("class=\"cv-muted cv-request-status\" role=\"status\" aria-live=\"polite\" aria-atomic=\"true\""));
        assert_eq!(html.contains("Submitting answer…"), submitting);
    }
}

#[test]
fn ask_presentation_and_arrival_are_supplied_not_inferred_from_answer_presence() {
    let events = [
        AskPresentation::SeparateQuestion {
            answer_follows: false,
        },
        AskPresentation::SeparateQuestion {
            answer_follows: true,
        },
        AskPresentation::SeparateAnswer,
    ]
    .into_iter()
    .enumerate()
    .map(|(index, presentation)| ask_event(&index.to_string(), presentation))
    .collect();
    let html = activity_view(ActivityBlock {
        id: "trace".into(),
        events,
    });
    assert_eq!(html.matches("class=\"cv-ask-body\"").count(), 3);
    assert_eq!(html.matches("class=\"cv-ask-slot\"").count(), 2);
    assert!(html.contains("Its later answer appears at the point it arrived."));
    assert!(!html.contains("Awaiting answer"));
    assert!(html.contains("Separate answer"));
    for index in 0..3 {
        assert!(html.contains(&format!("Arrival {index}")));
    }
}

#[test]
fn copy_is_an_optional_capability_and_streaming_responses_do_not_offer_it() {
    let display = with_entries(vec![
        TranscriptEntry::Human(message("other")),
        assistant("settled", "Settled reply", false),
        assistant("streaming", "Partial reply", true),
    ]);
    let absent = transcript(display.clone());
    assert!(!absent.contains("Copy message"));
    let supported = render_with(display, |display| {
        rsx! { Conversation { display, on_intent: |_| {}, on_copy: |_| {} } }
    });
    assert_eq!(supported.matches("aria-label=\"Copy message\"").count(), 2);
    assert!(!supported.contains("Fork"));
    assert!(!supported.contains("Regenerate"));
    assert!(!supported.contains("aria-label=\"Edit\""));
}

fn copy_feedback(message_id: &str, text: &str, phase: MessageCopyPhase) -> MessageCopyFeedback {
    MessageCopyFeedback {
        request: MessageCopyRequest {
            conversation_id: "history-test".into(),
            message_id: message_id.into(),
            text: text.into(),
        },
        phase,
    }
}

fn copyable(display: ConversationDisplay, feedback: Option<MessageCopyFeedback>) -> String {
    render_with((display, feedback), |(display, copy_feedback)| {
        rsx! { Conversation { display, on_intent: |_| {}, on_copy: |_| {}, copy_feedback } }
    })
}

#[test]
fn copy_feedback_changes_only_the_row_whose_request_matches() {
    use MessageCopyPhase::*;
    let display = with_entries(vec![
        TranscriptEntry::Human(message("other")),
        assistant("reply", "Settled reply", false),
    ]);
    let cases = [
        (
            copy_feedback("human-1", "Original", Copying),
            "Copying…",
            "Copy message",
        ),
        (
            copy_feedback("human-1", "Original", Copied),
            "Copied",
            "Copy message",
        ),
        (
            copy_feedback("reply", "Settled reply", Failed),
            "Copy message",
            "Copy failed — retry",
        ),
        (
            copy_feedback("reply", "Older text", Copied),
            "Copy message",
            "Copy message",
        ),
    ];
    for (feedback, human, reply) in cases {
        let html = copyable(display.clone(), Some(feedback));
        let (human_row, reply_row) = html.split_once("data-entry-id=\"reply\"").unwrap();
        assert!(
            human_row.contains(&format!("title=\"{human}\"")),
            "{human_row}"
        );
        assert!(
            reply_row.contains(&format!("title=\"{reply}\"")),
            "{reply_row}"
        );
        assert_eq!(
            human_row.contains("aria-busy=\"true\""),
            human == "Copying…",
            "{human_row}"
        );
    }
}

#[test]
fn ask_copy_feedback_reaches_only_the_ask_that_owns_the_answer() {
    let display = with_entries(vec![TranscriptEntry::Ask(side_ask())]);
    let answer = |id: &str, phase| copy_feedback(id, "Full answer", phase);
    let copied = copyable(
        display.clone(),
        Some(answer("ask-answer-callback", MessageCopyPhase::Copied)),
    );
    assert!(copied.contains(">Copied<"), "{copied}");
    let failed = copyable(
        display.clone(),
        Some(answer("ask-answer-callback", MessageCopyPhase::Failed)),
    );
    assert!(failed.contains("Copy failed. Select the answer text to copy."));
    for feedback in [
        None,
        Some(answer("ask-answer-other", MessageCopyPhase::Copied)),
    ] {
        let html = copyable(display.clone(), feedback);
        assert!(html.contains(">Copy answer<") && !html.contains(">Copied<"));
    }
}

#[test]
fn only_history_rows_offer_copy_while_queued_rows_keep_their_actions() {
    let mut display = with_entries(vec![TranscriptEntry::Human(message("other"))]);
    display
        .queue
        .push(queued("queued-own", "viewer", QueueState::Queued));
    let html = copyable(display, None);
    assert_eq!(html.matches("aria-label=\"Copy message\"").count(), 1);
    let history = between(&html, "data-entry-id=\"human-1\"", "data-queue-id");
    assert!(history.contains("aria-label=\"Copy message\""));
    let queued = html.split("data-queue-id=\"queued-own\"").nth(1).unwrap();
    assert!(queued.contains(">Remove<"), "{queued}");
    assert!(!queued.contains("aria-label=\"Edit\""), "{queued}");
}

#[test]
fn singleton_activity_has_one_direct_disclosure_and_group_keeps_each_event() {
    let activity = |count| system_events("events", |index| format!("Arrival {index}"), count);
    let one = activity_view(activity(1));
    assert_eq!(one.matches("<details").count(), 1);
    assert_eq!(one.matches("<summary").count(), 1);
    assert_eq!(one.matches(">Arrival 0…</span>").count(), 1);
    assert!(one.contains("Detail 0"));
    let group = activity_view(activity(2));
    assert_eq!(group.matches("<details").count(), 3);
    assert_eq!(group.matches("<summary").count(), 3);
    assert!(group.contains("Detail 0") && group.contains("Detail 1"));
}

#[test]
fn singleton_promotion_retains_open_event_without_cross_block_leaks() {
    let block = |id, count| system_events(id, |_| "Arrival".into(), count);
    let mut state = super::views::ActivityPromotion::default();
    assert_eq!(state.update(&block("a", 1), false), None);
    assert_eq!(state.update(&block("a", 2), true), Some("a-0".into()));
    assert_eq!(state.update(&block("a", 3), false), Some("a-0".into()));
    assert_eq!(state.update(&block("b", 2), true), None);
    assert_eq!(state.update(&block("b", 1), false), None);
    assert_eq!(state.update(&block("b", 2), false), None);
}

#[test]
fn history_fills_its_parent_and_is_labelled_once() {
    let filled = transcript(conversation());
    assert!(filled.contains("ui-conversation cv-fill-parent"));
    assert_eq!(filled.matches("class=\"cv-transcript\"").count(), 1);
    assert!(filled.contains("aria-label=\"Message history\""));
}

#[test]
fn conversation_renders_safe_markdown_and_code_actions_for_both_senders() {
    let mut human = message("viewer");
    human.text = "**Human** [safe](https://example.com)".into();
    let html = transcript(with_entries(vec![
        TranscriptEntry::Human(human),
        assistant(
            "assistant",
            "**Answer**\n\n| Name | Value |\n| --- | --- |\n| key | value |\n\n```rust\nlet answer = 42;\n```\n\n[unsafe](javascript:alert(1))\n\n<script>alert(1)</script>",
            false,
        ),
    ]));
    assert_eq!(html.matches("<strong").count(), 2);
    assert!(html.contains("<span>Human</span>"));
    assert!(html.contains("<span>Answer</span>"));
    assert!(html.contains("href=\"https://example.com\""));
    assert!(html.contains("<table"));
    assert!(html.contains("let answer = 42;"));
    assert!(html.contains("aria-label=\"Copy code\""));
    assert!(!html.contains("href=\"javascript:"));
    assert!(!html.contains("<script>"));
    assert!(html.contains("&#60;script&#62;"));
}

#[test]
fn priority_choice_is_explicit_and_does_not_silently_queue_busy_sends() {
    let busy = ComposerDisplay {
        agent_working: true,
        ..composer()
    };
    let priority = composer_view(busy.clone());
    assert!(priority.contains("type=\"checkbox\" checked"));
    assert!(priority.contains("aria-label=\"Send\""));
    assert!(!priority.contains("aria-label=\"Queue\""));
    let normal = composer_view(ComposerDisplay {
        priority: false,
        ..busy
    });
    assert!(normal.contains("aria-label=\"Queue\""));
    assert!(!normal.contains("type=\"checkbox\" checked"));
}

#[test]
fn submitting_announcement_does_not_add_a_layout_row() {
    let html = composer_view(ComposerDisplay {
        phase: ComposerPhase::Submitting,
        ..composer()
    });
    assert!(html.contains("role=\"status\" class=\"cv-sr-only\">Sending…"));
}

#[test]
fn failed_snapshot_ask_has_truthful_terminal_state_and_continue_action() {
    let mut event = ask_event("failed-event", AskPresentation::SeparateFailure);
    event.arrival_label = "Ask failed".into();
    if let ActivityDetail::Ask(ask) = &mut event.detail {
        ask.continue_id = Some("canonical-callback".into());
        ask.answer = None;
    }
    let html = activity_view(ActivityBlock {
        id: "failed-ask".into(),
        events: vec![event],
    });
    assert!(html.contains("Ask failed"));
    assert!(html.contains("Continue in new agent"));
    assert!(html.contains("did not complete"));
    assert!(!html.contains("Separate answer"));
    assert!(!html.contains("Waiting for a separate answer"));
}

#[test]
fn unknown_upload_length_is_indeterminate_not_an_invented_zero_percent() {
    let uploading = AttachmentState::Uploading { percent: None };
    let html = composer_view(ComposerDisplay {
        attachments: vec![file("unknown", "pending.png", "10 bytes", uploading)],
        ..composer()
    });
    let progress = between(&html, "<progress", ">");
    assert!(!progress.contains("value="), "{progress}");
    assert!(html.contains("Uploading…"));
    assert!(!html.contains("0%"));
}

#[test]
fn composer_height_has_a_keyboard_handle_and_explicit_return_to_autogrow() {
    let html = composer_view(ComposerDisplay {
        manual_height: Some(120.0),
        ..composer()
    });
    assert!(html.contains("aria-label=\"Composer height\""));
    assert!(html.contains("Arrow Up/Down"));
    assert!(html.contains(">Auto size<"));
    let auto = composer_view(composer());
    assert!(auto.contains("aria-label=\"Composer height\""));
    assert!(!auto.contains('⠿'));
    assert!(auto.contains("Arrow Up/Down"));
}

#[test]
fn working_is_a_bottom_status_before_any_token_or_tool_text() {
    let html = transcript(ConversationDisplay {
        working: true,
        ..conversation()
    });
    assert!(html.contains("class=\"cv-working\""));
    assert!(html.contains("Working…"));
    assert!(html.contains("class=\"cv-working-planet\" aria-hidden=\"true\""));
    assert_eq!(html.matches("class=\"cv-cassini-planet\"").count(), 1);
    assert_eq!(html.matches("Working…").count(), 1);
    assert!(html.contains("role=\"status\" aria-live=\"polite\""));
    assert!(html.find("cv-transcript-content").unwrap() < html.find("cv-working").unwrap());
}

#[test]
fn compacting_replaces_working_and_reuses_the_cassini_planet() {
    let html = transcript(ConversationDisplay {
        working: true,
        compacting: Some(CompactingInfo {
            token_count: Some(143_263),
        }),
        ..conversation()
    });
    assert!(html.contains("class=\"cv-working\" role=\"status\" aria-live=\"polite\""));
    assert!(html.contains(">Compacting<"));
    assert!(html.contains(
        "<span class=\"cv-sr-only\">, </span><span aria-hidden=\"true\"> · </span>143k tokens"
    ));
    assert!(!html.contains("Working…"));
    assert!(html.contains("cv-compacting-glyph"));
    assert_eq!(html.matches("class=\"cv-cassini-planet\"").count(), 1);
    assert_eq!(html.matches("class=\"cv-compacting-chip\"").count(), 3);
}

#[test]
fn compacting_without_a_token_count_omits_the_suffix() {
    let html = transcript(ConversationDisplay {
        compacting: Some(CompactingInfo::default()),
        ..conversation()
    });
    assert!(html.contains(">Compacting<"));
    assert!(!html.contains("tokens"));
    assert!(!html.contains("cv-working-idle"));
}

#[test]
fn compacting_glyph_keeps_the_working_box_and_lets_the_light_through_the_ink() {
    // A sized glyph shifts the label when the status flips to compacting.
    assert!(!CONVERSATION_CSS.contains(".cv-compacting-glyph {"));
    // The amber fallback colour must not hide the background-clip sheen.
    let sheen = css_rule("  .saturn-ui .ui-conversation .cv-working-ink.cv-compacting-ink");
    assert!(sheen.contains("color:transparent"), "{sheen}");
}

#[test]
fn compacting_token_counts_read_as_compact_labels() {
    let label = |token_count| CompactingInfo { token_count }.tokens_label();
    assert_eq!(label(Some(143_263)).as_deref(), Some("143k"));
    assert_eq!(label(Some(950)).as_deref(), Some("950"));
    assert_eq!(label(Some(1_500)).as_deref(), Some("2k"));
    assert_eq!(label(Some(0)).as_deref(), Some("0"));
    assert_eq!(label(Some(999)).as_deref(), Some("999"));
    assert_eq!(label(Some(1_000)).as_deref(), Some("1k"));
    assert_eq!(label(Some(999_499)).as_deref(), Some("999k"));
    assert_eq!(label(Some(999_500)).as_deref(), Some("1M"));
    assert_eq!(label(Some(2_000_000)).as_deref(), Some("2M"));
    assert_eq!(label(Some(1_260_000)).as_deref(), Some("1.3M"));
    assert_eq!(label(None), None);
}

#[test]
fn fork_icon_and_text_share_the_message_action_row_even_without_copy_capability() {
    let display = with_entries(vec![
        TranscriptEntry::Human(message("other")),
        assistant("reply", "Markdown **still bold**", false),
    ]);
    let html = render_with(display, |display| {
        rsx! { Conversation { display, can_fork: true, on_intent: |_| {} } }
    });
    assert_eq!(html.matches("class=\"cv-fork-button\"").count(), 2);
    assert_eq!(html.matches("class=\"cv-message-actions\"").count(), 2);
    assert_eq!(html.matches("Fork From").count(), 2);
    assert!(html.contains("<svg"));
    assert!(
        html.contains("<strong") && html.contains("still bold"),
        "{html}"
    );
}

#[test]
fn assistant_text_file_starts_collapsed_with_download_and_leaves_pdf_alone() {
    let html = transcript(with_entries(vec![assistant(
        "files",
        "[File: notes.TXT (text/plain)] [File: report.pdf (application/pdf)]",
        false,
    )]));
    assert!(html.contains("aria-label=\"Preview notes.TXT\""), "{html}");
    assert!(html.contains("aria-expanded=\"false\""));
    assert!(html.contains("download=\"notes.TXT\""));
    assert!(!html.contains("Copy text"));
    assert!(html.contains("Download report.pdf") && !html.contains("Preview report.pdf"));
}

#[test]
fn attachment_substitution_preserves_markdown_structure_and_literal_contexts() {
    let mut photo = file(
        "file:photo.png",
        "photo.png",
        "image/png",
        AttachmentState::Ready,
    );
    photo.image_src = Some("/api/v1/files/photo.png".into());
    let html = transcript(with_entries(vec![TranscriptEntry::Assistant {
        id: "formatting".into(),
        streaming: false,
        text: "`[attachment:99]`\n\n```text\n[File: photo.png (image/png)]\n```\n\n**Before [attachment:1] after**\n\n- item [File: photo.png (image/png)] end\n\n| Column |\n| --- |\n| cell [attachment:1] end |\n\n[[attachment:1]](https://example.com)\n\n[unsafe](javascript:alert(1)) <b>[attachment:1]</b>".into(),
        attachments: vec![photo],
    }]));
    assert!(html.contains("[attachment:99]</code>"), "{html}");
    assert!(html.contains("[File: photo.png (image/png)]"));
    let strong = between(&html, "<strong", "</strong>");
    assert!(
        strong.contains("Before")
            && strong.contains("cv-sent-attachment")
            && strong.contains("after"),
        "{html}"
    );
    let item = between(&html, "<li", "</li>");
    assert!(item.contains("cv-sent-attachment") && item.contains("item") && item.contains("end"));
    assert!(between(&html, "<td", "</td>").contains("cv-sent-attachment"));
    let link = between(&html, "<a ", "</a>");
    assert!(
        link.contains("https://example.com")
            && link.contains("attachment:1")
            && !link.contains("cv-attachment")
    );
    assert_eq!(
        html.matches("cv-attachment cv-sent-attachment").count(),
        4,
        "no trailing duplicate: {html}"
    );
    assert!(!html.contains("href=\"javascript:") && !html.contains("<b>"));
    assert!(!html.contains("<div class=\"cv-attachment"));
}

#[test]
fn older_asks_auto_admission_and_retry_stay_inside_message_history() {
    fn page(error: Option<String>) -> OlderAsksDisplay {
        OlderAsksDisplay {
            boundary: None,
            cursor: OlderCursor {
                session: 1,
                revision: 2,
                generation: 3,
                before_seq: None,
                offset: 50,
            },
            has_older: true,
            loading: false,
            error,
        }
    }
    assert!(page(None).ready());
    let mut failed = page(Some("Read failed".into()));
    assert!(!failed.ready());
    failed.error = None;
    failed.loading = true;
    assert!(!failed.ready());
    failed.loading = false;
    failed.has_older = false;
    assert!(!failed.ready());
    let older_asks = |page: OlderAsksDisplay| {
        render_with(page, |page| {
            rsx! { Conversation { display: conversation(), older_asks: page, on_intent: |_| {} } }
        })
    };
    let html = older_asks(page(None));
    assert!(!html.contains("Load older asks"));
    assert!(!html.contains("Retry loading older asks"));
    let html = older_asks(page(Some("Read failed".into())));
    let history = html.find(r#"class="cv-transcript""#).unwrap();
    let error = html.find("Read failed").unwrap();
    let retry = html.find("Retry loading older asks").unwrap();
    assert!(history < error && error < retry);
}

#[test]
fn slash_choices_only_offer_available_skills_and_ask_without_consuming_arguments() {
    let skills = vec![SlashCommand {
        name: "notes".into(),
        description: "Summarize notes".into(),
    }];
    assert_eq!(
        slash_matches("/", &skills, true)
            .iter()
            .map(|item| item.name.as_str())
            .collect::<Vec<_>>(),
        ["ask", "notes"]
    );
    assert_eq!(slash_matches("/note", &skills, false), skills);
    assert!(slash_matches("/", &[], false).is_empty());
    assert!(slash_matches("/notes arguments", &skills, true).is_empty());
    assert!(slash_query("normal /ask").is_none());
    assert_eq!(ask_question(" /ask question"), Some("question"));
    assert_eq!(ask_question("/ask\nquestion"), Some("question"));
    assert_eq!(ask_question("/asking"), None);
    let mut display = composer();
    display.text = "/ask ".into();
    assert!(!display.can_submit_command(true));
    display.text = "/ask question".into();
    assert!(!display.can_submit_command(false));
    assert!(display.can_submit_command(true));
    let image = file("local", "draft.png", "image/png", AttachmentState::Ready);
    display.attachments.push(image);
    assert!(!display.can_submit_command(true));
    display.text = "normal message".into();
    assert!(display.can_submit_command(false));
}

fn side_ask() -> AskExchangeDisplay {
    AskExchangeDisplay {
        id: "ask-callback".into(),
        exchange_id: "callback".into(),
        respondent: "Atlas".into(),
        turns: vec![AskTurnDisplay {
            callback_id: "callback".into(),
            question: "Full question".into(),
            answer: Some("Full answer".into()),
            failure: None,
        }],
        collapsed: false,
        continuing: false,
        draft: String::new(),
        busy: false,
        loaded: true,
        error: None,
        promoted: None,
    }
}

fn inline_ask(display: AskExchangeDisplay) -> String {
    render_with(display, |display| {
        rsx! { InlineAsk { display, conversation_id: "history", on_intent: |_| {} } }
    })
}

#[test]
fn inline_ask_retains_exchange_and_exposes_distinct_native_continuations() {
    let html = render(
        || rsx! { InlineAsk { display: side_ask(), conversation_id: "history", on_intent: |_| {}, on_copy: |_| {} } },
    );
    assert!(html.contains("Full question"));
    assert!(html.contains("Full answer"));
    assert!(html.contains("not added to Atlas"));
    assert!(html.contains("Continue in new agent"));
    assert!(html.contains("Continue here"));
    assert!(html.contains("Copy answer"));
    assert!(html.contains("New question"));
    assert!(html.contains("data-exchange-id=\"callback\""));
    assert!(html.contains("Minimize side question"));
}

#[test]
fn followup_and_promotion_keep_all_turns_in_the_same_card() {
    let mut display = side_ask();
    display.continuing = true;
    display.draft = "Draft follow-up".into();
    display.turns.push(AskTurnDisplay {
        callback_id: "second".into(),
        question: "Follow-up".into(),
        answer: Some("Second answer".into()),
        failure: None,
    });
    let html = inline_ask(display);
    for text in [
        "Full question",
        "Full answer",
        "Follow-up",
        "Second answer",
        "Follow-up side question",
        "Draft follow-up",
        "Enter to send",
    ] {
        assert!(html.contains(text), "{text}");
    }
    assert!(!html.contains(">Continue here<"));
    let html = inline_ask(AskExchangeDisplay {
        promoted: Some(AskPromotion {
            id: "visible".into(),
            title: "Atlas (continued)".into(),
        }),
        ..side_ask()
    });
    assert!(html.contains("Continued as Atlas (continued) ↗"));
    assert!(!html.contains(">Continue in new agent<"));
    assert!(!html.contains("Follow-up side question"));
}

#[test]
fn pending_failed_and_collapsed_side_asks_preserve_safe_controls() {
    let mut display = side_ask();
    assert!(display.can_continue());
    display.turns[0].answer = None;
    assert!(!display.can_continue());
    display.turns[0].failure = Some("Earlier replies are unchanged".into());
    assert!(display.can_continue());
    display.busy = true;
    assert!(!display.can_continue());
    let html = inline_ask(AskExchangeDisplay {
        collapsed: true,
        ..side_ask()
    });
    assert!(html.contains("Expand side question"));
    assert!(!html.contains("Full question"));
}

#[test]
fn inline_ask_answer_renders_safe_markdown_and_keeps_question_literal() {
    let mut display = side_ask();
    display.turns[0].question = "Is **this** literal?".into();
    display.turns[0].answer = Some(
        "Use **bold** and `code`\n\n- First\n- Second\n\n[Docs](https://example.com) [Unsafe](javascript:alert%281%29)\n\n<script>bad()</script>"
            .into(),
    );
    let html = inline_ask(display);
    assert!(html.contains("Is **this** literal?"));
    assert!(html.contains(">bold</span></strong>"));
    assert!(!html.contains("**bold**"));
    assert!(html.contains("<ul") && html.contains(">First</span>"));
    assert!(html.contains("href=\"https://example.com\""));
    assert!(!html.contains("href=\"javascript:"));
    assert!(!html.contains("<script>"));
}

#[test]
fn canonical_dates_share_message_actions_without_inventing_unknown_or_stream_dates() {
    let mut display = with_entries(vec![
        TranscriptEntry::Human(message("viewer")),
        assistant("saved", "Saved reply", false),
        assistant("unknown", "Old wire", false),
        assistant("stream", "Partial", true),
    ]);
    for id in ["human-1", "saved", "stream"] {
        display.recorded_dates.insert(
            id.into(),
            RecordedMessageDate {
                label: "Sun, Oct 25, 11:48 PM".into(),
                datetime: "2026-10-25T23:48:00.000Z".into(),
            },
        );
    }
    let html = render_with(display, |display| {
        rsx! { Conversation { display, on_intent: |_| {}, on_copy: |_| {}, can_fork: true } }
    });
    assert_eq!(html.matches("class=\"cv-message-date\"").count(), 2);
    assert_eq!(
        html.matches("datetime=\"2026-10-25T23:48:00.000Z\"")
            .count(),
        2
    );
    assert_eq!(
        html.matches("title=\"2026-10-25T23:48:00.000Z\"").count(),
        2
    );
    assert_eq!(html.matches("Sun, Oct 25, 11:48 PM").count(), 2);
    for fragment in html.split("class=\"cv-message-date\"").skip(1) {
        assert!(fragment.contains("Fork from here"));
    }
}

/// A transcript ending in a pending request, with the agent working or idle.
fn transcript_with_pending_request(working: bool) -> String {
    let label = "Issue tracker".into();
    let pending = request(
        "request",
        RequestContent::Protected { label },
        RequestState::Pending,
    );
    transcript(ConversationDisplay {
        working,
        ..with_entries(vec![
            TranscriptEntry::Human(message("viewer")),
            TranscriptEntry::Request(pending),
        ])
    })
}

/// The markup from the working slot to the end of the transcript.
fn from_working_slot(html: &str) -> &str {
    let slot = html.find("class=\"cv-working").expect("working slot");
    &html[slot..html
        .find("cv-sr-only cv-queue-status")
        .expect("transcript end")]
}

#[test]
fn working_status_stays_above_a_pending_request() {
    let html = transcript_with_pending_request(true);
    assert_eq!(html.matches("class=\"cv-working\"").count(), 1);
    let tail = from_working_slot(&html);
    assert!(tail.contains("Working…"));
    assert!(tail.find("Working…").unwrap() < tail.find("cv-request").unwrap());
    assert!(html.find("data-entry-id=\"human-1\"").unwrap() < html.find("cv-working").unwrap());
}

#[test]
fn idle_agent_keeps_an_empty_slot_above_a_pending_request() {
    let idle = transcript_with_pending_request(false);
    assert!(!idle.contains("Working…"));
    assert!(!idle.contains("cv-working-planet"));
    let tail = from_working_slot(&idle);
    assert!(tail.starts_with("class=\"cv-working cv-working-idle\""));
    assert!(tail.contains("cv-request"));
    // Starting work fills the same slot rather than adding one below the request.
    let working = transcript_with_pending_request(true);
    let working_tail = from_working_slot(&working);
    let after_slot = |tail: &str| tail[tail.find("cv-request").unwrap()..].to_string();
    assert_eq!(after_slot(tail), after_slot(working_tail));
}

#[test]
fn idle_conversation_has_no_working_motion_or_status() {
    let html = transcript(conversation());
    assert!(!html.contains("cv-working"));
    assert!(!html.contains("Working…"));
}

#[test]
fn ordinary_request_has_distinct_refuse_and_minimize_controls() {
    let ordinary = |state| {
        let mut request = request(
            "same-callback",
            questions("Choose a path", &[], "Kept answer"),
            state,
        );
        request.agent_name = "Agent".into();
        request_view(request)
    };
    let pending = ordinary(RequestState::Pending);
    assert!(pending.contains("aria-label=\"Refuse to answer\""));
    assert!(pending.contains("aria-label=\"Minimize request\""));
    assert!(pending.contains("Kept answer"));
    assert!(pending.contains("data-request-id=\"same-callback\""));
    let declining = ordinary(RequestState::Declining);
    assert!(declining.contains("Declining request…"));
    assert!(!declining.contains("Submitting answer…"));
    assert!(!declining.contains("Answered by"));
    assert!(declining.contains("class=\"cv-request-decline\" aria-label=\"Refuse to answer\" title=\"Refuse to answer\" disabled"));
}

#[test]
fn one_composer_tab_counts_only_minimized_ordinary_questions() {
    let html = render(|| {
        let minimized = question("Minimized prompt", &[], "Deferred draft");
        let batch = request(
            "batch",
            RequestContent::Questions(vec![minimized.clone(), minimized.clone()]),
            RequestState::Minimized,
        );
        let label = "Protected prompt".into();
        let display = with_entries(vec![
            TranscriptEntry::Request(batch.clone()),
            TranscriptEntry::Request(HumanRequest {
                id: "single".into(),
                content: RequestContent::Questions(vec![minimized.clone()]),
                ..batch.clone()
            }),
            TranscriptEntry::Request(request(
                "protected",
                RequestContent::Protected { label },
                RequestState::Pending,
            )),
            TranscriptEntry::Request(request(
                "open",
                RequestContent::Questions(vec![QuestionDisplay {
                    prompt: "Open prompt".into(),
                    ..minimized
                }]),
                RequestState::Pending,
            )),
        ]);
        let tab = rsx! { MinimizedRequestTab {
            conversation_id: display.id.clone(), requests: display.minimized_requests(), on_intent: |_| {},
        } };
        rsx! {
            Conversation { display, on_intent: |_| {} }
            Composer { display: composer(), request_tab: Some(tab), on_intent: |_| {}, on_attachments: |_| {} }
        }
    });
    assert_eq!(html.matches("class=\"cv-request-tab\"").count(), 1);
    assert!(html.contains("aria-label=\"Restore 3 minimized questions\""));
    for id in ["batch", "single"] {
        assert!(!html.contains(&format!("data-entry-id=\"{id}\"")));
    }
    assert!(!html.contains("Minimized prompt"));
    assert!(html.contains("Open prompt"));
    assert!(html.contains("Provide securely"));
}

#[test]
fn agent_error_notice_renders_cause_and_matching_retry() {
    let cases = [
        (
            Some("provider 529: overloaded"),
            false,
            true,
            "provider 529: overloaded",
            Some(">Retry</button>"),
        ),
        (None, false, false, "Cause not captured.", None),
        (
            Some("halt"),
            true,
            true,
            "halt",
            Some(">Retry (drops old history)</button>"),
        ),
    ];
    for (message, drops_history, can_retry, cause, retry) in cases {
        let error = AgentErrorDisplay {
            message: message.map(str::to_owned),
            drops_history,
            can_retry,
        };
        let html = render_with(error, |error| {
            rsx! { AgentErrorNotice { error, on_retry: |_| {} } }
        });
        assert!(html.contains("role=\"alert\"") && html.contains(AGENT_ERROR_TITLE));
        assert!(html.contains(cause), "{html}");
        match retry {
            Some(button) => assert!(html.contains(button), "{html}"),
            None => assert!(!html.contains("<button"), "{html}"),
        }
    }
}

#[test]
fn priority_delivery_keeps_send_label_and_lock_without_busy_chrome() {
    let html = composer_view(ComposerDisplay {
        agent_working: true,
        priority: true,
        phase: ComposerPhase::Delivering,
        ..composer()
    });
    let button = between(&html, "class=\"cv-send\"", ">");
    assert!(button.contains("aria-label=\"Send\"") && button.contains("title=\"Send\""));
    assert!(button.contains("disabled=true") && button.contains("aria-busy=\"false\""));
    assert!(!html.contains("Sending…"));
}

#[test]
fn ordinary_delivering_answer_keeps_submit_disabled_without_spinner() {
    let html = request_view(request(
        "ordinary",
        questions("Question", &[], "Answer"),
        RequestState::Delivering,
    ));
    assert!(
        html.contains("<fieldset class=\"cv-question\" disabled"),
        "{html}"
    );
    assert!(html.contains("Submit answer"));
    assert!(!html.contains("Submitting answer…"));
    assert!(!html.contains("aria-busy=\"true\""));
}

#[test]
fn streaming_status_and_settled_actions_share_the_out_of_flow_footer_slot() {
    let assistant = |streaming| {
        let display = with_entries(vec![assistant("reply", "Reading the file", streaming)]);
        let html = render_with(display, |display| {
            rsx! { Conversation { display, on_intent: |_| {}, on_copy: |_| {} } }
        });
        let start = html.find("<article").unwrap();
        let end = html[start..].find("</article>").unwrap() + start;
        html[start..end].to_owned()
    };
    let footer = |article: &str| {
        let body = article.find("cv-markdown").unwrap();
        let slot = article.find("<div class=\"cv-message-actions").unwrap();
        assert!(body < slot, "{article}");
        assert_eq!(
            article.matches("cv-message-actions").count(),
            1,
            "{article}"
        );
        article[body..slot].to_owned()
    };
    let streaming = assistant(true);
    let settled = assistant(false);
    assert!(
        streaming.contains(
            "<div class=\"cv-message-actions cv-message-status\"><span class=\"cv-streaming\""
        ),
        "{streaming}"
    );
    assert!(!footer(&streaming).contains("cv-streaming"), "{streaming}");
    assert!(settled.contains("cv-message-date") || settled.contains("Copy message"));
    assert_eq!(footer(&streaming), footer(&settled));
    assert!(
        css_rule(".saturn-ui .ui-conversation .cv-message-actions").contains("position: absolute")
    );
    assert!(
        !css_rule(".saturn-ui .ui-conversation .cv-assistant > .cv-message-status")
            .contains("position")
    );
}

const CONVERSATION_CSS: &str = include_str!("../../../assets/ui-conversation.css");

/// The declarations of the first `{selector} {` rule.
fn css_rule(selector: &str) -> &'static str {
    let css = CONVERSATION_CSS;
    let start = css.find(&format!("{selector} {{")).unwrap();
    &css[start..start + css[start..].find('}').unwrap()]
}

#[test]
fn queued_messages_render_as_ghost_bubbles_after_history_without_separator() {
    let mut display = with_entries(vec![TranscriptEntry::Human(message("viewer"))]);
    display
        .queue
        .push(queued("queued-a", "viewer", QueueState::Queued));
    let html = transcript(display);
    let history = html.find("data-entry-id=\"human-1\"").unwrap();
    let item = html.find("data-queue-id=\"queued-a\"").unwrap();
    let status = html.find("cv-queue-status").unwrap();
    assert!(history < item && item < status);
    assert!(html[item..status].contains("cv-human-bubble"));
    assert!(html.contains("class=\"cv-entry cv-queue\""));
    assert!(!html.contains("Start a conversation"));
}

#[test]
fn queued_message_moves_to_history_once_when_processed() {
    let queued_html = transcript(with_queue(vec![queued("m1", "viewer", QueueState::Queued)]));
    assert_eq!(queued_html.matches("data-message-id=\"m1\"").count(), 1);
    assert!(queued_html.contains("data-queue-id=\"m1\""));
    let processed = transcript(with_entries(vec![TranscriptEntry::Human(HumanMessage {
        id: "m1".into(),
        ..message("viewer")
    })]));
    assert_eq!(processed.matches("data-message-id=\"m1\"").count(), 1);
    assert!(processed.contains("data-entry-id=\"m1\""));
    assert!(!processed.contains("data-queue-id"));
    assert!(!processed.contains("class=\"cv-entry cv-queue\""));
}

#[test]
fn each_queued_row_has_its_own_remove_and_two_share_one_clear_all() {
    for (ids, clear_all) in [(&["a"][..], 0), (&["first", "second"][..], 1)] {
        let rows = ids
            .iter()
            .map(|id| queued(id, "viewer", QueueState::Queued))
            .collect();
        let html = render_with(with_queue(rows), |display| {
            rsx! { Conversation { display, can_clear_queue: true, on_intent: |_| {} } }
        });
        assert_eq!(html.matches(">Clear all<").count(), clear_all, "{ids:?}");
        for row in html.split("data-queue-id=").skip(1) {
            assert_eq!(row.matches(">Remove<").count(), 1, "{row}");
        }
    }
}

#[test]
fn queued_rows_keep_send_order() {
    let html = transcript(with_queue(vec![
        queued("first", "viewer", QueueState::Queued),
        queued("second", "viewer", QueueState::Queued),
    ]));
    assert!(
        html.find("data-queue-id=\"first\"").unwrap()
            < html.find("data-queue-id=\"second\"").unwrap()
    );
}

#[test]
fn queue_css_has_no_separator_and_dims_only_the_bubble() {
    let shell = include_str!("../../../assets/ui-shell.css");
    for line in CONVERSATION_CSS.lines().chain(shell.lines()) {
        if line.contains(".cv-queue") {
            assert!(!line.contains("border-top"), "{line}");
        }
    }
    let line = |needle: &str| {
        CONVERSATION_CSS
            .lines()
            .find(|line| line.contains(needle))
            .unwrap()
    };
    assert!(!line(".cv-queue-item {").contains("opacity"));
    assert!(line(".cv-queue-item .cv-human-bubble .cv-prose").contains("opacity"));
}

#[test]
fn typewriter_updates_only_the_live_assistant_in_a_stable_transcript() {
    thread_local! {
        static LIVE: std::cell::Cell<Option<Signal<Option<String>>>> = const { std::cell::Cell::new(None) };
    }
    let mut dom = VirtualDom::new(|| {
        let stream = use_signal(|| Some("First token".to_owned()));
        LIVE.with(|slot| slot.set(Some(stream)));
        let mut display = conversation();
        for (text, streaming) in [("Saved reply", false), ("First token", true)] {
            display.entries.push(assistant(text, text, streaming));
        }
        rsx! { Conversation { display, visible_stream: Some(stream), on_intent: |_| {} } }
    });
    dom.rebuild_in_place();
    assert!(dioxus_ssr::render(&dom).contains("First token"));
    dom.in_runtime(|| {
        LIVE.with(|slot| {
            slot.get()
                .unwrap()
                .set(Some("First token and next".to_owned()))
        })
    });
    dom.render_immediate(&mut dioxus::core::NoOpMutations);
    let html = dioxus_ssr::render(&dom);
    assert!(html.contains("Saved reply"));
    assert_eq!(html.matches("First token and next").count(), 1);

    let mut update = |value: &str| {
        dom.in_runtime(|| LIVE.with(|slot| slot.get().unwrap().set(Some(value.to_owned()))));
        dom.render_immediate(&mut dioxus::core::NoOpMutations);
        dioxus_ssr::render(&dom)
    };
    assert!(update("[Read][ref]").contains("[Read][ref]"));
    let prefix =
        "[Read][ref]\n\n[ref]: https://example.org\n\n- First\n- Second\n\n```rust\n*literal*";
    let partial = update(prefix);
    assert!(partial.contains("href=\"https://example.org\""));
    assert!(partial.contains("<ul") && partial.contains("Second"));
    assert!(partial.contains("*literal*") && !partial.contains("<em "));
    let complete = update(&format!(
        "{prefix}\n```\n\n*outside*\n\n&#91;File: report.pdf (application/pdf)]"
    ));
    assert!(complete.contains("<em ") && complete.contains("outside"));
    assert!(complete.contains("cv-sent-attachment"));
    let replacement = update("New response");
    assert!(replacement.contains("New response"));
    assert!(!replacement.contains("https://example.org") && !replacement.contains("report.pdf"));
}

#[test]
fn concurrent_batches_render_only_one_editable_question_with_its_draft() {
    let batch = |id: &str| {
        let questions = (1..=2)
            .map(|number| {
                let prompt = format!("{id} question {number}");
                question(&prompt, &[], &format!("{id} draft {number}"))
            })
            .collect();
        let pending = RequestState::Pending;
        TranscriptEntry::Request(request(id, RequestContent::Questions(questions), pending))
    };
    let html = transcript(with_entries(vec![batch("first"), batch("second")]));
    assert_eq!(html.matches("cv-answer-input").count(), 1);
    assert!(html.contains("Batch 1 of 2"));
    assert!(html.contains("Question 2 of 2: first question 2"));
    assert!(html.contains("first draft 1"));
    assert!(!html.contains("first draft 2"));
    assert!(!html.contains("second draft"));
}
