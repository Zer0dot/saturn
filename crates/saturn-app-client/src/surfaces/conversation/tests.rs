use super::*;
use dioxus::prelude::*;

fn render(root: fn() -> Element) -> String {
    let mut dom = VirtualDom::new(root);
    dom.rebuild_in_place();
    dioxus_ssr::render(&dom)
}

fn message(sender: &str) -> HumanMessage {
    HumanMessage {
        id: "human-1".into(),
        sender_id: sender.into(),
        sender_name: "Person".into(),
        text: "Original".into(),
        attachments: vec![],
        edit: None,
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

fn composer() -> ComposerDisplay {
    ComposerDisplay {
        height_owner: "fixture".into(),
        manual_height: None,
        id: "composer-test".into(),
        text: "Draft".into(),
        attachments: vec![],
        phase: ComposerPhase::Ready,
        sync: DraftSync::Synced,
        agent_working: false,
        priority: true,
        readonly: false,
    }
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

#[test]
fn inline_summary_follows_latest_label_and_always_has_an_ellipsis() {
    let events = vec![event("Thinking"), event("Inspect current failures")];
    assert_eq!(activity_summary(&events), "Inspect current failures…");
    assert_eq!(events.len(), 2);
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
fn unchanged_save_closes_editor_without_rewind_intent() {
    let mut message = message("viewer");
    message.edit = Some(InlineEdit {
        draft: "Original".into(),
        state: EditState::Ready,
        sync: DraftSync::Synced,
    });
    assert_eq!(
        message.save_intent(EditMode::RewindRerun),
        Some(ConversationIntent::CancelEdit("human-1".into()))
    );
    message.edit.as_mut().unwrap().draft = "Changed".into();
    assert!(matches!(
        message.save_intent(EditMode::RewindRerun),
        Some(ConversationIntent::SaveEdit {
            mode: EditMode::RewindRerun,
            ..
        })
    ));
    message.edit.as_mut().unwrap().state = EditState::Saving;
    assert_eq!(message.save_intent(EditMode::RewindRerun), None);
}

#[test]
fn only_sender_gets_processed_edit_and_never_processed_remove() {
    let own = render(|| {
        let mut display = conversation();
        display
            .entries
            .push(TranscriptEntry::Human(message("viewer")));
        rsx! { Conversation { display, on_intent: |_| {} } }
    });
    assert!(own.contains("aria-label=\"Edit\""));
    assert!(own.contains("class=\"cv-message-actions\""));
    assert!(own.contains("<svg"));
    assert!(!own.contains(">Remove<"));
    let other = render(|| {
        let mut display = conversation();
        display
            .entries
            .push(TranscriptEntry::Human(message("other")));
        rsx! { Conversation { display, on_intent: |_| {} } }
    });
    assert!(!other.contains("aria-label=\"Edit\""));
}

#[test]
fn claimed_queue_and_other_sender_have_no_queue_actions() {
    let html = render(|| {
        let mut display = conversation();
        display.queue = vec![
            QueuedMessage {
                can_delete: false,
                message: message("viewer"),
                state: QueueState::Claimed,
                can_send_now: true,
            },
            QueuedMessage {
                can_delete: false,
                message: HumanMessage {
                    id: "other".into(),
                    ..message("other")
                },
                state: QueueState::Queued,
                can_send_now: true,
            },
        ];
        rsx! { Conversation { display, on_intent: |_| {} } }
    });
    for action in [">Edit<", ">Remove<", ">Send now<"] {
        assert!(!html.contains(action), "{action}");
    }
    assert!(html.contains("Processing"));
}

#[test]
fn outstanding_receipts_are_read_only_and_only_unknown_offers_dismissal() {
    let html = render(|| {
        let mut display = conversation();
        for (index, state) in [
            QueueState::Pending,
            QueueState::Checking,
            QueueState::Unconfirmed,
        ]
        .into_iter()
        .enumerate()
        {
            display.queue.push(QueuedMessage {
                can_delete: false,
                message: HumanMessage {
                    id: index.to_string(),
                    ..message("viewer")
                },
                state,
                can_send_now: false,
            });
        }
        rsx! { Conversation { display, can_clear_queue: true, on_intent: |_| {} } }
    });
    for label in ["Pending", "Checking history", "Delivery not confirmed"] {
        assert!(html.contains(label));
    }
    assert_eq!(html.matches(">Dismiss<").count(), 1);
    for action in [
        "aria-label=\"Edit\"",
        ">Remove<",
        ">Send now<",
        ">Clear all<",
    ] {
        assert!(!html.contains(action), "{action}");
    }
}

#[test]
fn queue_is_above_shared_composer_and_explicit_send_now_is_separate() {
    let html = render(|| {
        let mut display = conversation();
        display.queue.push(QueuedMessage {
            can_delete: false,
            message: message("viewer"),
            state: QueueState::Queued,
            can_send_now: true,
        });
        let mut draft = composer();
        draft.agent_working = true;
        draft.priority = false;
        rsx! { Conversation { display, on_intent: |_| {} } Composer { display: draft, on_intent: |_| {}, on_attachments: |_| {} } }
    });
    assert!(html.find("Queued messages").unwrap() < html.find("Message composer").unwrap());
    assert!(html.contains(">Send now<"));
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
fn inline_editor_keeps_later_content_visible_and_explains_partial_failure() {
    let html = render(|| {
        let mut display = conversation();
        let mut edited = message("viewer");
        edited.edit = Some(InlineEdit {
            draft: "Revised draft".into(),
            state: EditState::RewoundRerunFailed("Model unavailable".into()),
            sync: DraftSync::Failed("Sync unavailable".into()),
        });
        display.entries = vec![
            TranscriptEntry::Human(edited),
            TranscriptEntry::Assistant {
                id: "later".into(),
                text: "Later reply".into(),
                attachments: vec![],
                streaming: false,
            },
        ];
        rsx! { Conversation { display, on_intent: |_| {} } }
    });
    for text in [
        "Revised draft",
        "Later reply",
        "Conversation rewound; rerun failed",
        "Draft kept on this device",
        ">Cancel<",
        ">Save<",
        "Files and external actions are not undone",
    ] {
        assert!(html.contains(text), "{text}");
    }
    assert!(!html.contains("dialog"));
}

#[test]
fn failed_human_send_is_dismiss_only_not_retry_or_draft_restore() {
    let html = render(|| {
        let mut display = conversation();
        display.entries.push(TranscriptEntry::FailedSend {
            id: "failed".into(),
            text: "Unconfirmed text".into(),
            error: "Connection closed".into(),
        });
        rsx! { Conversation { display, on_intent: |_| {} } }
    });
    assert!(html.contains(">Dismiss<"));
    assert!(!html.contains("Retry"));
    assert!(!html.contains("Restore"));
}

#[test]
fn composer_accepts_send_during_uploads_but_waiting_can_cancel_not_resend() {
    let mut display = composer();
    display.attachments.push(AttachmentDisplay {
        id: "upload".into(),
        name: "Notes".into(),
        detail: "Local".into(),
        state: AttachmentState::Uploading { percent: Some(30) },
        image_src: None,
    });
    assert!(display.can_submit());
    let html = render(|| {
        let mut display = composer();
        display.phase = ComposerPhase::WaitingUploads;
        rsx! { Composer { display, on_intent: |_| {}, on_attachments: |_| {} } }
    });
    assert!(html.contains("Waiting for uploads"));
    assert!(html.contains(">Cancel<"));
    assert!(!html.contains(">Send<"));
    assert!(html.contains("readonly"));
}

#[test]
fn upload_failure_offers_upload_retry_and_remove_not_partial_send() {
    let html = render(|| {
        let mut display = composer();
        display.phase = ComposerPhase::WaitingUploads;
        display.attachments.push(AttachmentDisplay {
            id: "upload".into(),
            name: "Notes".into(),
            detail: "Local".into(),
            state: AttachmentState::Failed("Upload failed".into()),
            image_src: None,
        });
        rsx! { Composer { display, on_intent: |_| {}, on_attachments: |_| {} } }
    });
    assert!(html.contains(">Retry upload<"));
    assert!(html.contains(">Remove<"));
    assert!(!html.contains(">Send<"));
}

#[test]
fn failed_attachment_blocks_ready_composer_until_retry_or_removal() {
    let mut display = composer();
    display.text = "kept draft".into();
    display.attachments.push(AttachmentDisplay {
        id: "failed".into(),
        name: "notes.pdf".into(),
        detail: "Local".into(),
        state: AttachmentState::Failed("network".into()),
        image_src: None,
    });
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
    let html = render(|| {
        let request = HumanRequest {
            id: "approval".into(),
            agent_name: "Atlas".into(),
            eligible: true,
            content: RequestContent::ToolApproval {
                preview: "Tool: read\nPreview: <redacted>".into(),
            },
            state: RequestState::Pending,
        };
        rsx! { RequestView { request, on_intent: |_| {} } }
    });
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
    let html = render(|| {
        let request = HumanRequest {
            id: "protected".into(),
            agent_name: "Atlas".into(),
            eligible: true,
            content: RequestContent::Protected {
                label: "Issue tracker".into(),
            },
            state: RequestState::Pending,
        };
        rsx! { RequestView { request, on_intent: |_| {} } }
    });
    assert!(html.contains("Provide securely"));
    assert!(html.contains("Protected credential request"));
    assert!(html.contains("aria-label=\"Refuse to answer\""));
    assert!(!html.contains("Minimize request"));
    assert!(!html.contains("<input"));
    assert!(!html.contains("<textarea"));
}

#[test]
fn request_failure_keeps_draft_and_resolved_shared_request_is_readonly() {
    let html = render(|| {
        let request = HumanRequest {
            id: "request".into(),
            agent_name: "Atlas".into(),
            eligible: true,
            content: RequestContent::Questions(vec![QuestionDisplay {
                prompt: "Which layout?".into(),
                options: vec!["Compact".into()],
                draft: "My custom answer".into(),
                withheld: Vec::new(),
            }]),
            state: RequestState::Failed("Answer not accepted".into()),
        };
        rsx! { RequestView { request, on_intent: |_| {} } }
    });
    assert!(html.contains("My custom answer"));
    assert!(html.contains("Answer not accepted"));
    let resolved = render(|| {
        let request = HumanRequest {
            id: "resolved".into(),
            agent_name: "Atlas".into(),
            eligible: true,
            content: RequestContent::Questions(vec![QuestionDisplay {
                prompt: "Which layout?".into(),
                options: vec![],
                draft: "Local draft".into(),
                withheld: Vec::new(),
            }]),
            state: RequestState::Resolved {
                answered_by: "Alex".into(),
                answers: vec!["Accepted elsewhere".into()],
            },
        };
        rsx! { RequestView { request, on_intent: |_| {} } }
    });
    assert!(resolved.contains("Accepted elsewhere"));
    assert!(resolved.contains("Answered by Alex"));
    assert!(!resolved.contains("Submit answer"));
    assert!(!resolved.contains("Local draft"));
}

#[test]
fn withheld_option_renders_disabled_and_cannot_be_submitted() {
    fn request(draft: &str) -> HumanRequest {
        HumanRequest {
            id: "grant".into(),
            agent_name: "Atlas".into(),
            eligible: true,
            content: RequestContent::Questions(vec![QuestionDisplay {
                prompt: "Grant access to acme/api?".into(),
                options: vec!["Approve".into(), "Deny".into()],
                draft: draft.into(),
                withheld: vec!["Approve".into()],
            }]),
            state: RequestState::Pending,
        }
    }
    let html = render(|| rsx! { RequestView { request: request(""), on_intent: |_| {} } });
    let select = |label: &str| {
        let start = html.find(&format!("aria-label=\"{label}\"")).unwrap();
        let tag_start = html[..start].rfind("<button").unwrap();
        let tag_end = start + html[start..].find('>').unwrap();
        html[tag_start..tag_end].to_string()
    };
    assert!(select("Approve").contains("disabled"), "{html}");
    assert!(!select("Deny").contains("disabled"), "{html}");
    assert!(html.contains("Refuse to answer"));
    assert!(!request("Approve").can_submit());
    assert!(!request(" approve ").can_submit());
    assert!(request("Deny").can_submit());
}

#[test]
fn ask_full_question_answer_and_snapshot_context_are_inspectable() {
    let html = render(|| {
        let block = ActivityBlock {
            id: "activity".into(),
            events: vec![ActivityEvent {
                tool_call_id: None,
                id: "ask".into(),
                arrival_label: "Atlas asked Juniper".into(),
                detail: ActivityDetail::Ask(AgentAsk {
                    failure: None,
                    open_id: None,
                    continue_id: None,
                    asker: "Atlas".into(),
                    respondent: "Juniper".into(),
                    question: "Complete question?".into(),
                    answer: Some("Complete answer".into()),
                    delivery: AskDelivery::Snapshot,
                    presentation: AskPresentation::SeparateQuestion {
                        answer_follows: false,
                    },
                }),
            }],
        };
        rsx! { ActivityView { block } }
    });
    for text in [
        "Complete question?",
        "Complete answer",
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
        let mut display = conversation();
        display.reconnecting = true;
        display.scroll = ScrollState::Reading { unseen: 7 };
        display.history = HistoryState::Ready {
            has_older: true,
            loading_older: true,
        };
        let mut draft = composer();
        draft.sync = DraftSync::Failed("Sync unavailable".into());
        rsx! { Conversation { display, on_intent: |_| {} } Composer { display: draft, on_intent: |_| {}, on_attachments: |_| {} } }
    });
    for text in [
        "Reconnecting…",
        "Jump to latest · 7 new",
        "Loading older…",
        "Draft kept on this device",
        "Draft",
    ] {
        assert!(html.contains(text), "{text}");
    }
    assert!(!html.contains("Synced"));
}

#[test]
fn escaped_long_text_cannot_inject_markup() {
    let html = render(|| {
        let mut display = conversation();
        display.entries.push(TranscriptEntry::Assistant {
            id: "escape".into(),
            text: "<script>never()</script>".into(),
            attachments: vec![],
            streaming: false,
        });
        rsx! { Conversation { display, on_intent: |_| {} } }
    });
    assert!(html.contains("&#60;script&#62;never()&#60;/script&#62;"));
    assert!(!html.contains("<script"));
    assert!(!html.contains("</script"));
}

#[test]
fn readonly_composer_and_ineligible_question_are_natively_disabled() {
    let html = render(|| {
        let mut display = composer();
        display.readonly = true;
        let request = HumanRequest {
            id: "ineligible".into(),
            agent_name: "Atlas".into(),
            eligible: false,
            content: RequestContent::Questions(vec![QuestionDisplay {
                prompt: "Which?".into(),
                options: vec!["Compact".into()],
                draft: "Draft".into(),
                withheld: Vec::new(),
            }]),
            state: RequestState::Pending,
        };
        rsx! { Composer { display, on_intent: |_| {}, on_attachments: |_| {} } RequestView { request, on_intent: |_| {} } }
    });
    assert!(html.contains("readonly"));
    assert!(html.contains("<fieldset class=\"cv-question\" disabled"));
    assert!(html.contains("Waiting for an eligible person"));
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
    let html = render(|| {
        let block = ActivityBlock {
            id: "system".into(),
            events: vec![event("Context compacted")],
        };
        rsx! { ActivityView { block } }
    });
    assert!(html.contains("class=\"cv-activity-chevron\""));
    assert!(!html.contains("◇"));
    assert!(html.contains("Runtime"));
    assert!(!html.contains("cv-assistant"));
}

#[test]
fn unavailable_sent_file_has_no_download_or_preview_action() {
    let html = render(|| {
        let mut display = conversation();
        let mut message = message("viewer");
        message.attachments.push(AttachmentDisplay {
            id: "missing".into(),
            name: "old-notes.txt".into(),
            detail: "Retained reference".into(),
            state: AttachmentState::Unavailable,
            image_src: None,
        });
        display.entries.push(TranscriptEntry::Human(message));
        rsx! { Conversation { display, on_intent: |_| {} } }
    });
    assert!(html.contains("old-notes.txt"));
    assert!(html.contains("Unavailable"));
    assert!(!html.contains("Download"));
    assert!(!html.contains("Preview"));
}

#[test]
fn controlled_attachment_preview_uses_common_named_dialog() {
    let html = render(|| {
        let attachment = AttachmentDisplay {
            id: "image".into(),
            name: "fixture.svg".into(),
            detail: String::new(),
            state: AttachmentState::Ready,
            image_src: Some("/fixture.svg".into()),
        };
        rsx! { AttachmentPreview { id: "preview-test", attachment, on_close: |_| {} } }
    });
    assert!(html.contains("<dialog"));
    assert!(html.contains("aria-labelledby=\"preview-test-title\""));
    assert!(html.contains("alt=\"fixture.svg\""));
    assert!(html.contains("Close fixture.svg"));
}

#[test]
fn request_anchor_supports_programmatic_focus_without_an_extra_tab_stop() {
    let html = render(|| {
        let request = HumanRequest {
            id: "request-anchor".into(),
            agent_name: "Atlas".into(),
            eligible: true,
            content: RequestContent::Questions(vec![QuestionDisplay {
                prompt: "Which layout?".into(),
                options: vec![],
                draft: String::new(),
                withheld: Vec::new(),
            }]),
            state: RequestState::Pending,
        };
        rsx! { RequestView { request, on_intent: |_| {} } }
    });
    assert_eq!(html.matches(" id=\"request-anchor\"").count(), 1);
    assert!(html.contains("tabindex=\"-1\""));
    assert!(html.contains("Request from Atlas"));
}

#[test]
fn queue_successor_anchors_and_announcement_survive_until_the_queue_is_empty() {
    let html = render(|| {
        let mut display = conversation();
        display.queue.push(QueuedMessage {
            can_delete: false,
            message: HumanMessage {
                id: "queued-focus".into(),
                ..message("viewer")
            },
            state: QueueState::Queued,
            can_send_now: true,
        });
        rsx! { Conversation { display, composer_focus_id: Some("composer-focus-text".to_string()), on_intent: |_| {} } }
    });
    assert!(html.contains("id=\"history-test-queue-queued-focus\""));
    assert!(html.contains("data-queue-id=\"queued-focus\""));
    assert!(html.contains("data-conversation-id=\"history-test\""));
    assert!(html.contains("aria-label=\"Queued message from Person\""));
    assert!(html.contains("tabindex=\"-1\""));
    assert!(html.contains("class=\"cv-sr-only cv-queue-status\" role=\"status\" aria-live=\"polite\" aria-atomic=\"true\""));
    let empty = render(|| rsx! { Conversation { display: conversation(), on_intent: |_| {} } });
    assert!(empty.contains("cv-queue-status"));
    assert!(!empty.contains("data-queue-id"));
}

#[test]
fn request_outcome_has_a_persistent_atomic_polite_status_region() {
    for resolved in [false, true] {
        // Separate roots keep render helper's fn signature and test both states.
        fn pending() -> Element {
            request_status(false)
        }
        fn answered() -> Element {
            request_status(true)
        }
        fn request_status(resolved: bool) -> Element {
            let request = HumanRequest {
                id: "focus-request".into(),
                agent_name: "Atlas".into(),
                eligible: true,
                content: RequestContent::Questions(vec![QuestionDisplay {
                    prompt: "Proceed?".into(),
                    options: vec![],
                    draft: "Yes".into(),
                    withheld: Vec::new(),
                }]),
                state: if resolved {
                    RequestState::Resolved {
                        answered_by: "Alex".into(),
                        answers: vec!["Yes".into()],
                    }
                } else {
                    RequestState::Pending
                },
            };
            rsx! { RequestView { request, on_intent: |_| {} } }
        }
        let html = render(if resolved { answered } else { pending });
        assert!(html.contains("id=\"focus-request\" tabindex=\"-1\""));
        assert!(html.contains("class=\"cv-muted cv-request-status\" role=\"status\" aria-live=\"polite\" aria-atomic=\"true\""));
        assert_eq!(html.contains("Answered by Alex"), resolved);
    }
}

#[test]
fn ask_context_and_arrival_are_supplied_not_inferred_from_answer_presence() {
    let html = render(|| {
        let presentations = [
            AskPresentation::ContextQuestion,
            AskPresentation::ContextAnswer,
            AskPresentation::SeparateQuestion {
                answer_follows: false,
            },
            AskPresentation::SeparateQuestion {
                answer_follows: true,
            },
            AskPresentation::SeparateAnswer,
        ];
        let events = presentations
            .into_iter()
            .enumerate()
            .map(|(index, presentation)| ActivityEvent {
                tool_call_id: None,
                id: format!("ask-{index}"),
                arrival_label: format!("Arrival {index}"),
                detail: ActivityDetail::Ask(AgentAsk {
                    failure: None,
                    open_id: None,
                    continue_id: None,
                    asker: "Atlas".into(),
                    respondent: "Juniper".into(),
                    question: "Full question".into(),
                    answer: Some("Full answer".into()),
                    delivery: AskDelivery::Snapshot,
                    presentation,
                }),
            })
            .collect();
        rsx! { ActivityView { block: ActivityBlock { id: "trace".into(), events } } }
    });
    assert_eq!(html.matches("class=\"cv-ask-owned").count(), 2);
    assert_eq!(html.matches("class=\"cv-ask-body\"").count(), 3);
    assert_eq!(html.matches("class=\"cv-ask-slot\"").count(), 2);
    assert!(html.contains("Its later answer appears at the point it arrived."));
    assert!(!html.contains("Awaiting answer"));
    assert!(html.contains("Separate answer"));
    for index in 0..5 {
        assert!(html.contains(&format!("Arrival {index}")));
    }
}

#[test]
fn copy_is_an_optional_capability_and_streaming_responses_do_not_offer_it() {
    fn display() -> ConversationDisplay {
        let mut display = conversation();
        display.entries = vec![
            TranscriptEntry::Human(message("other")),
            TranscriptEntry::Assistant {
                id: "settled".into(),
                text: "Settled reply".into(),
                attachments: vec![],
                streaming: false,
            },
            TranscriptEntry::Assistant {
                id: "streaming".into(),
                text: "Partial reply".into(),
                attachments: vec![],
                streaming: true,
            },
        ];
        display
    }
    let absent = render(|| rsx! { Conversation { display: display(), on_intent: |_| {} } });
    assert!(!absent.contains("Copy message"));
    let supported =
        render(|| rsx! { Conversation { display: display(), on_intent: |_| {}, on_copy: |_| {} } });
    assert_eq!(supported.matches("aria-label=\"Copy message\"").count(), 2);
    assert!(!supported.contains("Fork"));
    assert!(!supported.contains("Regenerate"));
    assert!(!supported.contains("aria-label=\"Edit\""));
}

#[test]
fn singleton_activity_has_one_direct_disclosure_and_group_keeps_each_event() {
    fn activity(count: usize) -> ActivityBlock {
        ActivityBlock {
            id: "events".into(),
            events: (0..count)
                .map(|index| ActivityEvent {
                    tool_call_id: None,
                    id: format!("event-{index}"),
                    arrival_label: format!("Arrival {index}"),
                    detail: ActivityDetail::System {
                        origin: "Runtime".into(),
                        detail: format!("Detail {index}"),
                    },
                })
                .collect(),
        }
    }
    let one = render(|| rsx! { ActivityView { block: activity(1) } });
    assert_eq!(one.matches("<details").count(), 1);
    assert_eq!(one.matches("<summary").count(), 1);
    assert_eq!(one.matches(">Arrival 0…</span>").count(), 1);
    assert!(one.contains("Detail 0"));
    let group = render(|| rsx! { ActivityView { block: activity(2) } });
    assert_eq!(group.matches("<details").count(), 3);
    assert_eq!(group.matches("<summary").count(), 3);
    assert!(group.contains("Detail 0") && group.contains("Detail 1"));
}

#[test]
fn singleton_promotion_retains_open_event_without_cross_block_leaks() {
    fn block(id: &str, count: usize) -> ActivityBlock {
        ActivityBlock {
            id: id.into(),
            events: (0..count)
                .map(|index| ActivityEvent {
                    tool_call_id: None,
                    id: format!("{id}-{index}"),
                    arrival_label: "Arrival".into(),
                    detail: ActivityDetail::System {
                        origin: "Runtime".into(),
                        detail: "Detail".into(),
                    },
                })
                .collect(),
        }
    }
    let mut state = super::views::ActivityPromotion::default();
    assert_eq!(state.update(&block("a", 1), false), None);
    assert_eq!(state.update(&block("a", 2), true), Some("a-0".into()));
    assert_eq!(state.update(&block("a", 3), false), Some("a-0".into()));
    assert_eq!(state.update(&block("b", 2), true), None);
    assert_eq!(state.update(&block("b", 1), false), None);
    assert_eq!(state.update(&block("b", 2), false), None);
}

#[test]
fn parent_bounded_history_is_explicit_without_changing_its_focus_identity() {
    let default = render(|| rsx! { Conversation { display: conversation(), on_intent: |_| {} } });
    let filled = render(
        || rsx! { Conversation { display: conversation(), fill_parent: true, on_intent: |_| {} } },
    );
    assert!(!default.contains("cv-fill-parent"));
    assert!(filled.contains("ui-conversation cv-fill-parent"));
    assert_eq!(filled.matches("class=\"cv-transcript\"").count(), 1);
    assert!(filled.contains("aria-label=\"Message history\""));
}

#[test]
fn conversation_renders_safe_markdown_and_code_actions_for_both_senders() {
    let html = render(|| {
        let mut display = conversation();
        let mut human = message("viewer");
        human.text = "**Human** [safe](https://example.com)".into();
        display.entries = vec![
            TranscriptEntry::Human(human),
            TranscriptEntry::Assistant {
                id: "assistant".into(),
                text: "**Answer**\n\n| Name | Value |\n| --- | --- |\n| key | value |\n\n```rust\nlet answer = 42;\n```\n\n[unsafe](javascript:alert(1))\n\n<script>alert(1)</script>".into(),
                attachments: vec![], streaming: false,
            },
        ];
        rsx! { Conversation { display, on_intent: |_| {} } }
    });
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
    let priority = render(|| {
        let mut display = composer();
        display.agent_working = true;
        rsx! { Composer { display, on_intent: |_| {}, on_attachments: |_| {} } }
    });
    assert!(priority.contains("type=\"checkbox\" checked"));
    assert!(priority.contains("aria-label=\"Send\""));
    assert!(!priority.contains("aria-label=\"Queue\""));
    let normal = render(|| {
        let mut display = composer();
        display.agent_working = true;
        display.priority = false;
        rsx! { Composer { display, on_intent: |_| {}, on_attachments: |_| {} } }
    });
    assert!(normal.contains("aria-label=\"Queue\""));
    assert!(!normal.contains("type=\"checkbox\" checked"));
}

#[test]
fn submitting_announcement_does_not_add_a_layout_row() {
    fn root() -> Element {
        let mut display = composer();
        display.phase = ComposerPhase::Submitting;
        rsx! { Composer { display, on_intent: |_| {}, on_attachments: |_| {} } }
    }
    let html = render(root);
    assert!(html.contains("role=\"status\" class=\"cv-sr-only\">Sending…"));
}

#[test]
fn failed_snapshot_ask_has_truthful_terminal_state_and_continue_action() {
    let html = render(|| {
        rsx! {
            ActivityView {
                block: ActivityBlock { id:"failed-ask".into(), events:vec![ActivityEvent {
                tool_call_id: None,
                    id:"failed-event".into(), arrival_label:"Ask failed".into(),
                    detail:ActivityDetail::Ask(AgentAsk {
                    failure: None,
                        open_id: None,
                        continue_id:Some("canonical-callback".into()), asker:"Alex".into(), respondent:"Agent".into(),
                        question:"Question".into(), answer:None, delivery:AskDelivery::Snapshot,
                        presentation:AskPresentation::SeparateFailure,
                    }),
                }] },
                on_intent: |_| {},
            }
        }
    });
    assert!(html.contains("Ask failed"));
    assert!(html.contains("Continue in new agent"));
    assert!(html.contains("did not complete"));
    assert!(!html.contains("Separate answer"));
    assert!(!html.contains("Waiting for a separate answer"));
}

#[test]
fn unknown_upload_length_is_indeterminate_not_an_invented_zero_percent() {
    let html = render(|| {
        rsx! {
            Composer {
                display: ComposerDisplay {
                    attachments: vec![AttachmentDisplay { id:"unknown".into(), name:"pending.png".into(),
                        detail:"10 bytes".into(), state:AttachmentState::Uploading { percent:None }, image_src:None }],
                    ..composer()
                },
                on_intent: |_| {}, on_attachments: |_| {},
            }
        }
    });
    let progress = html
        .split("<progress")
        .nth(1)
        .unwrap()
        .split('>')
        .next()
        .unwrap();
    assert!(!progress.contains("value="), "{progress}");
    assert!(html.contains("Uploading…"));
    assert!(!html.contains("0%"));
}

#[test]
fn controlled_queue_delete_is_per_item_and_not_clear_all_or_edit() {
    let html = render(|| {
        let mut display = conversation();
        display.queue.push(QueuedMessage {
            can_delete: true,
            message: message("agent"),
            state: QueueState::Queued,
            can_send_now: false,
        });
        rsx! { Conversation { display, on_intent: |_| {} } }
    });
    assert!(html.contains(">Delete<"));
    assert!(!html.contains(">Clear all<"));
    assert!(!html.contains("aria-label=\"Edit\""));
    assert!(!html.contains(">Send now<"));
}

#[test]
fn composer_height_has_a_keyboard_handle_and_explicit_return_to_autogrow() {
    let html = render(|| {
        let mut display = composer();
        display.manual_height = Some(120.0);
        rsx! { Composer { display, on_intent: |_| {}, on_attachments: |_| {} } }
    });
    assert!(html.contains("aria-label=\"Composer height\""));
    assert!(html.contains("Arrow Up/Down"));
    assert!(html.contains(">Auto size<"));
}

#[test]
fn working_is_a_bottom_status_before_any_token_or_tool_text() {
    let html = render(|| {
        let mut display = conversation();
        display.working = true;
        rsx! { Conversation { display, on_intent: |_| {} } }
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
    let html = render(|| {
        let mut display = conversation();
        display.working = true;
        display.compacting = Some(CompactingInfo {
            token_count: Some(143_263),
        });
        rsx! { Conversation { display, on_intent: |_| {} } }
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
    let html = render(|| {
        let mut display = conversation();
        display.compacting = Some(CompactingInfo::default());
        rsx! { Conversation { display, on_intent: |_| {} } }
    });
    assert!(html.contains(">Compacting<"));
    assert!(!html.contains("tokens"));
    assert!(!html.contains("cv-working-idle"));
}

#[test]
fn compacting_glyph_keeps_the_working_box_and_lets_the_light_through_the_ink() {
    let css = include_str!("../../../assets/ui-conversation.css");
    let rule = |selector: &str| {
        let start = css.find(&format!("{selector} {{")).unwrap();
        css[start..start + css[start..].find('}').unwrap()].to_owned()
    };
    // A sized glyph shifts the label when the status flips to compacting.
    assert!(!css.contains(".cv-compacting-glyph {"));
    // The amber fallback colour must not hide the background-clip sheen.
    let sheen = rule("  .saturn-ui .ui-conversation .cv-working-ink.cv-compacting-ink");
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
    let html = render(|| {
        let mut display = conversation();
        display.entries = vec![
            TranscriptEntry::Human(message("other")),
            TranscriptEntry::Assistant {
                id: "reply".into(),
                text: "Markdown **still bold**".into(),
                streaming: false,
                attachments: vec![],
            },
        ];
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
fn composer_resize_handle_has_no_visible_extend_glyph_but_retains_keyboard_label() {
    let html = render(
        || rsx! { Composer { display: composer(), on_intent: |_| {}, on_attachments: |_| {} } },
    );
    assert!(html.contains("aria-label=\"Composer height\""));
    assert!(!html.contains('⠿'));
    assert!(html.contains("Arrow Up/Down"));
}

#[test]
fn assistant_text_file_starts_collapsed_with_download_and_leaves_pdf_alone() {
    let html = render(|| {
        let mut display = conversation();
        display.entries.push(TranscriptEntry::Assistant {
            id: "files".into(),
            streaming: false,
            text: "[File: notes.TXT (text/plain)] [File: report.pdf (application/pdf)]".into(),
            attachments: vec![],
        });
        rsx! { Conversation { display, on_intent: |_| {} } }
    });
    assert!(html.contains("aria-label=\"Preview notes.TXT\""), "{html}");
    assert!(html.contains("aria-expanded=\"false\""));
    assert!(html.contains("download=\"notes.TXT\""));
    assert!(!html.contains("Copy text"));
    assert!(html.contains("Download report.pdf") && !html.contains("Preview report.pdf"));
}

#[test]
fn attachment_substitution_preserves_markdown_structure_and_literal_contexts() {
    let html = render(|| {
        let mut display = conversation();
        display.entries.push(TranscriptEntry::Assistant {
            id: "formatting".into(), streaming: false,
            text: "`[attachment:99]`\n\n```text\n[File: photo.png (image/png)]\n```\n\n**Before [attachment:1] after**\n\n- item [File: photo.png (image/png)] end\n\n| Column |\n| --- |\n| cell [attachment:1] end |\n\n[[attachment:1]](https://example.com)\n\n[unsafe](javascript:alert(1)) <b>[attachment:1]</b>".into(),
            attachments: vec![AttachmentDisplay { id: "file:photo.png".into(), name: "photo.png".into(), detail: "image/png".into(), state: AttachmentState::Ready, image_src: Some("/api/v1/files/photo.png".into()) }],
        });
        rsx! { Conversation { display, on_intent: |_| {} } }
    });
    assert!(html.contains("[attachment:99]</code>"), "{html}");
    assert!(html.contains("[File: photo.png (image/png)]"));
    let strong = html
        .split("<strong")
        .nth(1)
        .unwrap()
        .split("</strong>")
        .next()
        .unwrap();
    assert!(
        strong.contains("Before")
            && strong.contains("cv-sent-attachment")
            && strong.contains("after"),
        "{html}"
    );
    let item = html
        .split("<li")
        .nth(1)
        .unwrap()
        .split("</li>")
        .next()
        .unwrap();
    assert!(item.contains("cv-sent-attachment") && item.contains("item") && item.contains("end"));
    let cell = html
        .split("<td")
        .nth(1)
        .unwrap()
        .split("</td>")
        .next()
        .unwrap();
    assert!(cell.contains("cv-sent-attachment"));
    let link = html
        .split("<a ")
        .nth(1)
        .unwrap()
        .split("</a>")
        .next()
        .unwrap();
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
    fn automatic() -> Element {
        rsx! { Conversation { display:conversation(), older_asks:page(None), on_intent:move |_|{} } }
    }
    fn retry() -> Element {
        rsx! { Conversation { display:conversation(), older_asks:page(Some("Read failed".into())), on_intent:move |_|{} } }
    }
    let html = render(automatic);
    assert!(!html.contains("Load older asks"));
    assert!(!html.contains("Retry loading older asks"));
    let html = render(retry);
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
    display.attachments.push(AttachmentDisplay {
        id: "local".into(),
        name: "draft.png".into(),
        detail: "image/png".into(),
        image_src: None,
        state: AttachmentState::Ready,
    });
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
    let html = render(|| {
        let mut display = side_ask();
        display.continuing = true;
        display.draft = "Draft follow-up".into();
        display.turns.push(AskTurnDisplay {
            callback_id: "second".into(),
            question: "Follow-up".into(),
            answer: Some("Second answer".into()),
            failure: None,
        });
        rsx! { InlineAsk { display, conversation_id: "history", on_intent: |_| {} } }
    });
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
    let html = render(|| {
        let mut display = side_ask();
        display.promoted = Some(AskPromotion {
            id: "visible".into(),
            title: "Atlas (continued)".into(),
        });
        rsx! { InlineAsk { display, conversation_id: "history", on_intent: |_| {} } }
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
    let html = render(|| {
        let mut display = side_ask();
        display.collapsed = true;
        rsx! { InlineAsk { display, conversation_id: "history", on_intent: |_| {} } }
    });
    assert!(html.contains("Expand side question"));
    assert!(!html.contains("Full question"));
}

#[test]
fn canonical_dates_share_message_actions_without_inventing_unknown_or_stream_dates() {
    fn display() -> ConversationDisplay {
        let mut display = conversation();
        display.entries = vec![
            TranscriptEntry::Human(message("viewer")),
            TranscriptEntry::Assistant {
                id: "saved".into(),
                text: "Saved reply".into(),
                attachments: vec![],
                streaming: false,
            },
            TranscriptEntry::Assistant {
                id: "unknown".into(),
                text: "Old wire".into(),
                attachments: vec![],
                streaming: false,
            },
            TranscriptEntry::Assistant {
                id: "stream".into(),
                text: "Partial".into(),
                attachments: vec![],
                streaming: true,
            },
        ];
        for id in ["human-1", "saved", "stream"] {
            display.recorded_dates.insert(
                id.into(),
                RecordedMessageDate {
                    label: "Sun, Oct 25, 11:48 PM".into(),
                    datetime: "2026-10-25T23:48:00.000Z".into(),
                },
            );
        }
        display
    }
    let html = render(
        || rsx! { Conversation { display: display(), on_intent: |_| {}, on_copy: |_| {}, can_fork: true } },
    );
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
    let mut display = conversation();
    display.working = working;
    display.entries = vec![
        TranscriptEntry::Human(message("viewer")),
        TranscriptEntry::Request(HumanRequest {
            id: "request".into(),
            agent_name: "Atlas".into(),
            eligible: true,
            content: RequestContent::Protected {
                label: "Issue tracker".into(),
            },
            state: RequestState::Pending,
        }),
    ];
    let mut dom = VirtualDom::new_with_props(
        |display: ConversationDisplay| rsx! { Conversation { display, on_intent: |_| {} } },
        display,
    );
    dom.rebuild_in_place();
    dioxus_ssr::render(&dom)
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
    let html = render(|| rsx! { Conversation { display: conversation(), on_intent: |_| {} } });
    assert!(!html.contains("cv-working"));
    assert!(!html.contains("Working…"));
}

#[test]
fn ordinary_request_has_distinct_refuse_and_minimize_controls() {
    fn request(state: RequestState) -> HumanRequest {
        HumanRequest {
            id: "same-callback".into(),
            agent_name: "Agent".into(),
            eligible: true,
            content: RequestContent::Questions(vec![QuestionDisplay {
                prompt: "Choose a path".into(),
                options: vec![],
                draft: "Kept answer".into(),
                withheld: Vec::new(),
            }]),
            state,
        }
    }
    let pending = render(
        || rsx! { RequestView { request: request(RequestState::Pending), on_intent: |_| {} } },
    );
    assert!(pending.contains("aria-label=\"Refuse to answer\""));
    assert!(pending.contains("aria-label=\"Minimize request\""));
    assert!(pending.contains("Kept answer"));
    assert!(pending.contains("data-request-id=\"same-callback\""));
    let declining = render(
        || rsx! { RequestView { request: request(RequestState::Declining), on_intent: |_| {} } },
    );
    assert!(declining.contains("Declining request…"));
    assert!(!declining.contains("Submitting answer…"));
    assert!(!declining.contains("Answered by"));
    assert!(declining.contains("class=\"cv-request-decline\" aria-label=\"Refuse to answer\" title=\"Refuse to answer\" disabled"));
}

#[test]
fn one_composer_tab_counts_only_minimized_ordinary_questions() {
    let html = render(|| {
        let question = QuestionDisplay {
            prompt: "Minimized prompt".into(),
            options: vec![],
            draft: "Deferred draft".into(),
            withheld: vec![],
        };
        let request = HumanRequest {
            id: "batch".into(),
            agent_name: "Atlas".into(),
            eligible: true,
            content: RequestContent::Questions(vec![question.clone(), question.clone()]),
            state: RequestState::Minimized,
        };
        let mut display = conversation();
        display.entries.extend([
            TranscriptEntry::Request(request.clone()),
            TranscriptEntry::Request(HumanRequest {
                id: "single".into(),
                content: RequestContent::Questions(vec![question.clone()]),
                ..request.clone()
            }),
            TranscriptEntry::Request(HumanRequest {
                id: "protected".into(),
                content: RequestContent::Protected {
                    label: "Protected prompt".into(),
                },
                state: RequestState::Pending,
                ..request.clone()
            }),
            TranscriptEntry::Request(HumanRequest {
                id: "open".into(),
                content: RequestContent::Questions(vec![QuestionDisplay {
                    prompt: "Open prompt".into(),
                    ..question
                }]),
                state: RequestState::Pending,
                ..request
            }),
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
fn inline_ask_answer_renders_safe_markdown_and_keeps_question_literal() {
    let html = render(|| {
        let mut display = side_ask();
        display.turns[0].question = "Is **this** literal?".into();
        display.turns[0].answer = Some(
            "Use **bold** and `code`\n\n- First\n- Second\n\n[Docs](https://example.com) [Unsafe](javascript:alert%281%29)\n\n<script>bad()</script>"
                .into(),
        );
        rsx! { InlineAsk { display, conversation_id: "history", on_intent: |_| {} } }
    });
    assert!(html.contains("Is **this** literal?"));
    assert!(html.contains(">bold</span></strong>"));
    assert!(!html.contains("**bold**"));
    assert!(html.contains("<ul") && html.contains(">First</span>"));
    assert!(html.contains("href=\"https://example.com\""));
    assert!(!html.contains("href=\"javascript:"));
    assert!(!html.contains("<script>"));
}

#[test]
fn agent_error_notice_shows_cause_and_retry() {
    fn root() -> Element {
        rsx! {
            AgentErrorNotice {
                error: AgentErrorDisplay { message: Some("provider 529: overloaded".into()), drops_history: false, can_retry: true },
                on_retry: |_| {},
            }
        }
    }
    let html = render(root);
    assert!(html.contains("role=\"alert\""));
    assert!(html.contains(AGENT_ERROR_TITLE));
    assert!(html.contains("provider 529: overloaded"));
    assert!(html.contains(">Retry</button>"));
}

#[test]
fn agent_error_notice_falls_back_and_flags_lossy_retry() {
    fn uncaptured() -> Element {
        rsx! {
            AgentErrorNotice {
                error: AgentErrorDisplay { message: None, drops_history: false, can_retry: false },
                on_retry: |_| {},
            }
        }
    }
    fn lossy() -> Element {
        rsx! {
            AgentErrorNotice {
                error: AgentErrorDisplay { message: Some("halt".into()), drops_history: true, can_retry: true },
                on_retry: |_| {},
            }
        }
    }
    let html = render(uncaptured);
    assert!(html.contains("Cause not captured."));
    assert!(!html.contains("<button"));
    assert!(render(lossy).contains(">Retry (drops old history)</button>"));
}

#[test]
fn priority_delivery_keeps_send_label_and_lock_without_busy_chrome() {
    let html = render(|| {
        let mut display = composer();
        display.agent_working = true;
        display.priority = true;
        display.phase = ComposerPhase::Delivering;
        rsx! { Composer { display, on_intent: |_| {}, on_attachments: |_| {} } }
    });
    let button = html
        .split("class=\"cv-send\"")
        .nth(1)
        .unwrap()
        .split('>')
        .next()
        .unwrap();
    assert!(button.contains("aria-label=\"Send\"") && button.contains("title=\"Send\""));
    assert!(button.contains("disabled=true") && button.contains("aria-busy=\"false\""));
    assert!(!html.contains("Sending…"));
}

#[test]
fn ordinary_delivering_answer_keeps_submit_disabled_without_spinner() {
    let html = render(|| {
        rsx! {
            RequestView {
                request: HumanRequest {
                    id:"ordinary".into(), agent_name:"Atlas".into(), eligible:true,
                    content:RequestContent::Questions(vec![QuestionDisplay {
                        prompt:"Question".into(), options:vec![], draft:"Answer".into(), withheld:vec![],
                    }]), state:RequestState::Delivering,
                }, on_intent: |_| {},
            }
        }
    });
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
    fn assistant(streaming: bool) -> String {
        let html = if streaming {
            render(|| {
                let mut display = conversation();
                display.entries = vec![TranscriptEntry::Assistant {
                    id: "reply".into(),
                    text: "Reading the file".into(),
                    attachments: vec![],
                    streaming: true,
                }];
                rsx! { Conversation { display, on_intent: |_| {}, on_copy: |_| {} } }
            })
        } else {
            render(|| {
                let mut display = conversation();
                display.entries = vec![TranscriptEntry::Assistant {
                    id: "reply".into(),
                    text: "Reading the file".into(),
                    attachments: vec![],
                    streaming: false,
                }];
                rsx! { Conversation { display, on_intent: |_| {}, on_copy: |_| {} } }
            })
        };
        let start = html.find("<article").unwrap();
        let end = html[start..].find("</article>").unwrap() + start;
        html[start..end].to_owned()
    }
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
    let css = include_str!("../../../assets/ui-conversation.css");
    let rule = |selector: &str| {
        let start = css.find(&format!("{selector} {{")).unwrap();
        css[start..start + css[start..].find('}').unwrap()].to_owned()
    };
    assert!(rule(".saturn-ui .ui-conversation .cv-message-actions").contains("position: absolute"));
    assert!(
        !rule(".saturn-ui .ui-conversation .cv-assistant > .cv-message-status")
            .contains("position")
    );
}

fn queued(id: &str) -> QueuedMessage {
    QueuedMessage {
        can_delete: false,
        message: HumanMessage {
            id: id.into(),
            ..message("viewer")
        },
        state: QueueState::Queued,
        can_send_now: false,
    }
}

#[test]
fn queued_messages_render_as_ghost_bubbles_after_history_without_separator() {
    let html = render(|| {
        let mut display = conversation();
        display
            .entries
            .push(TranscriptEntry::Human(message("viewer")));
        display.queue.push(queued("queued-a"));
        rsx! { Conversation { display, on_intent: |_| {} } }
    });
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
    let queued_html = render(|| {
        let mut display = conversation();
        display.queue.push(queued("m1"));
        rsx! { Conversation { display, on_intent: |_| {} } }
    });
    assert_eq!(queued_html.matches("data-message-id=\"m1\"").count(), 1);
    assert!(queued_html.contains("data-queue-id=\"m1\""));
    let processed = render(|| {
        let mut display = conversation();
        display.entries.push(TranscriptEntry::Human(HumanMessage {
            id: "m1".into(),
            ..message("viewer")
        }));
        rsx! { Conversation { display, on_intent: |_| {} } }
    });
    assert_eq!(processed.matches("data-message-id=\"m1\"").count(), 1);
    assert!(processed.contains("data-entry-id=\"m1\""));
    assert!(!processed.contains("data-queue-id"));
    assert!(!processed.contains("class=\"cv-entry cv-queue\""));
}

#[test]
fn clear_all_needs_two_queued_messages() {
    let one = render(|| {
        let mut display = conversation();
        display.queue.push(queued("a"));
        rsx! { Conversation { display, can_clear_queue: true, on_intent: |_| {} } }
    });
    assert!(!one.contains(">Clear all<"));
    let two = render(|| {
        let mut display = conversation();
        display.queue.push(queued("a"));
        display.queue.push(queued("b"));
        rsx! { Conversation { display, can_clear_queue: true, on_intent: |_| {} } }
    });
    assert!(two.contains(">Clear all<"));
}

#[test]
fn queue_css_has_no_separator_and_dims_only_the_bubble() {
    let css = include_str!("../../../assets/ui-conversation.css");
    let shell = include_str!("../../../assets/ui-shell.css");
    for line in css.lines().chain(shell.lines()) {
        if line.contains(".cv-queue") {
            assert!(!line.contains("border-top"), "{line}");
        }
    }
    let item = css
        .lines()
        .find(|l| l.contains(".cv-queue-item {"))
        .unwrap();
    assert!(!item.contains("opacity"));
    let bubble = css
        .lines()
        .find(|l| l.contains(".cv-queue-item .cv-human-bubble .cv-prose"))
        .unwrap();
    assert!(bubble.contains("opacity"));
}

#[test]
fn queued_messages_render_in_send_order() {
    let html = render(|| {
        let mut display = conversation();
        display.queue.push(queued("first"));
        display.queue.push(queued("second"));
        rsx! { Conversation { display, on_intent: |_| {} } }
    });
    assert!(
        html.find("data-queue-id=\"first\"").unwrap()
            < html.find("data-queue-id=\"second\"").unwrap()
    );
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
            display.entries.push(TranscriptEntry::Assistant {
                id: text.to_owned(),
                text: text.to_owned(),
                streaming,
                attachments: vec![],
            });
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
    let html = render(|| {
        let mut display = conversation();
        for id in ["first", "second"] {
            display.entries.push(TranscriptEntry::Request(HumanRequest {
                id: id.into(),
                agent_name: "Atlas".into(),
                eligible: true,
                content: RequestContent::Questions(
                    (1..=2)
                        .map(|number| QuestionDisplay {
                            prompt: format!("{id} question {number}"),
                            options: vec![],
                            draft: format!("{id} draft {number}"),
                            withheld: vec![],
                        })
                        .collect(),
                ),
                state: RequestState::Pending,
            }));
        }
        rsx! { Conversation { display, on_intent: |_| {} } }
    });
    assert_eq!(html.matches("cv-answer-input").count(), 1);
    assert!(html.contains("Batch 1 of 2"));
    assert!(html.contains("Question 2 of 2: first question 2"));
    assert!(html.contains("first draft 1"));
    assert!(!html.contains("first draft 2"));
    assert!(!html.contains("second draft"));
}
