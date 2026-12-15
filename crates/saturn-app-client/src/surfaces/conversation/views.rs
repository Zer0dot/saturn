use super::*;
use crate::ui::markdown::render_markdown;
use crate::ui::{ActionButton, ButtonTone, DialogFrame, Feedback, FeedbackState};
use dioxus::prelude::*;

#[component]
fn Styles() -> Element {
    rsx! { document::Stylesheet { href: asset!("/assets/ui-conversation.css") } }
}

#[component]
pub fn Conversation(
    display: ConversationDisplay,
    #[props(default)] visible_stream: Option<Signal<Option<String>>>,
    #[props(default)] older_asks: Option<OlderAsksDisplay>,
    on_intent: EventHandler<ConversationIntent>,
    #[props(default)] can_fork: bool,
    #[props(default)] can_clear_queue: bool,
    #[props(default)] composer_focus_id: Option<String>,
    #[props(default)] fill_parent: bool,
    #[props(default)] on_copy: Option<EventHandler<MessageCopyRequest>>,
    #[props(default)] copy_feedback: Option<MessageCopyFeedback>,
    #[props(default)] integration_embeds: Option<Callback<Vec<String>, Element>>,
) -> Element {
    let focus_scope = use_hook(|| {
        std::rc::Rc::new(std::cell::RefCell::new(
            super::focus::ConversationFocusScope::default(),
        ))
    });
    let focus_scope_key = focus_scope.borrow_mut().key(&display.id);
    let queue_id = format!("{}-queue", display.id);
    // Capture before the controlled patch; use_effect restores after the patch.
    let queue_focus = super::focus::QueueFocus::capture(&queue_id);
    let announcements = use_hook(|| {
        std::rc::Rc::new(std::cell::RefCell::new(
            super::focus::QueueAnnouncement::default(),
        ))
    });
    let mut queue_notice = use_signal(String::new);
    use_effect(use_reactive(
        (
            &display.queue,
            &queue_focus,
            &queue_id,
            &composer_focus_id,
            &display.id,
        ),
        move |(queue, focus, queue_id, composer_focus_id, history_id)| {
            let ids: Vec<String> = queue
                .iter()
                .map(|queued| queued.message.id.clone())
                .collect();
            focus.restore(&ids, &queue_id, composer_focus_id.as_deref(), &history_id);
            if let Some(message) = announcements.borrow_mut().update(&history_id, &ids) {
                queue_notice.set(message);
            }
        },
    ));
    let scroll = use_hook(super::scroll::ScrollController::default);
    let older = use_hook(|| {
        std::rc::Rc::new(std::cell::RefCell::new(
            super::scroll::OlderLoader::default(),
        ))
    });
    let ask_loader = use_hook(|| {
        std::rc::Rc::new(std::cell::RefCell::new(
            super::scroll::OlderLoader::default(),
        ))
    });
    let effect_asks = ask_loader.clone();
    let effect_older = older.clone();
    let effect_scroll = scroll.clone();
    use_effect(use_reactive(
        (
            &display.id,
            &display.history,
            &display.older_cursor,
            &matches!(display.scroll, ScrollState::Following),
            &older_asks,
        ),
        move |(id, history, older_cursor, following, older_asks)| {
            if !matches!(history, HistoryState::Ready { .. }) {
                effect_scroll.suspend();
                return;
            }
            effect_scroll.observe(&id, on_intent);
            if let Some(following) = effect_scroll.apply(&id, following) {
                on_intent.call(ConversationIntent::ReadingPositionChanged {
                    conversation_id: id.clone(),
                    following,
                });
            }
            let ready = matches!(
                history,
                HistoryState::Ready {
                    has_older: true,
                    loading_older: false
                }
            );
            if effect_older.borrow_mut().admit(
                &id,
                older_cursor.as_ref(),
                ready,
                effect_scroll.near_start(&id),
            ) {
                on_intent.call(ConversationIntent::LoadOlder);
            }
            if let Some(page) = older_asks.as_ref() {
                if effect_asks.borrow_mut().admit(
                    &id,
                    Some(&page.cursor),
                    page.ready(),
                    effect_scroll.near_start(&id),
                ) {
                    on_intent.call(ConversationIntent::LoadOlderAsks);
                }
            }
        },
    ));
    let scroll_asks = older_asks.clone();
    let scroll_id = display.id.clone();
    let jump_id = display.id.clone();
    let user_scroll = scroll.clone();
    let auto_older_ready = matches!(
        display.history,
        HistoryState::Ready {
            has_older: true,
            loading_older: false
        }
    );
    let auto_older_cursor = display.older_cursor.clone();
    let reading_ready = matches!(display.history, HistoryState::Ready { .. });
    let minimized = display.minimized_requests();
    let mut display = display;
    display.entries.retain(|entry| {
        !matches!(entry, TranscriptEntry::Request(request) if request.minimized_question_count().is_some())
    });
    use_request_tab_focus(&display, &minimized);
    let latest_assistant = display.entries.iter().rev().find_map(|entry| match entry {
        TranscriptEntry::Assistant {
            id,
            text,
            streaming: false,
            ..
        } if !text.is_empty() => Some(id.clone()),
        _ => None,
    });
    // Pending requests trail the transcript. The working status sits above them
    // in a slot that stays reserved while they show, so the agent starting or
    // stopping never moves a request the user is answering.
    let request_tail = display
        .entries
        .iter()
        .rposition(|entry| !matches!(entry, TranscriptEntry::Request(_)))
        .map_or(0, |last| last + 1);
    let trailing_requests = request_tail < display.entries.len();
    rsx! {
        Styles {}
        section { class: if fill_parent { "ui-conversation cv-fill-parent" } else { "ui-conversation" }, "data-conversation-id": display.id.clone(), "data-conversation-focus-scope": focus_scope_key, aria_label: format!("Conversation with {}", display.agent_name),
            if display.reconnecting {
                div { class: "cv-connection", role: "status", "Reconnecting…" }
            }
            div { class: "cv-scrollport",
            div { class: "cv-transcript", id: display.id.clone(), tabindex: "0", aria_label: "Message history",
                onscroll: move |_| {
                    if !reading_ready { return; }
                    if older.borrow_mut().admit(&scroll_id, auto_older_cursor.as_ref(), auto_older_ready, user_scroll.near_start(&scroll_id)) {
                        on_intent.call(ConversationIntent::LoadOlder);
                    }
                    if let Some(page) = scroll_asks.as_ref() {
                        if ask_loader.borrow_mut().admit(&scroll_id, Some(&page.cursor), page.ready(), user_scroll.near_start(&scroll_id)) {
                            on_intent.call(ConversationIntent::LoadOlderAsks);
                        }
                    }
                    if let Some(at_bottom) = user_scroll.scrolled(&scroll_id) {
                        on_intent.call(ConversationIntent::ReadingPositionChanged { conversation_id: scroll_id.clone(), following: at_bottom });
                    }
                },
                div { class: "cv-transcript-content",
                match &display.history {
                    HistoryState::Loading => rsx! { p { role: "status", class: "cv-muted", "Loading conversation…" } },
                    HistoryState::Failed(error) => rsx! {
                        Feedback { state: FeedbackState::Error(error.clone()) }
                        ActionButton { label: "Try loading again", onclick: move |_| on_intent.call(ConversationIntent::RetryHistory) }
                    },
                    HistoryState::Ready { has_older: true, loading_older } => rsx! {
                        div { class: "cv-older cv-history-start",
                            ActionButton { label: if *loading_older { "Loading older…" } else { "Load older messages" }, busy: *loading_older,
                                onclick: move |_| on_intent.call(ConversationIntent::LoadOlder) }
                        }
                    },
                    _ => rsx! {},
                }
                if let Some(page) = older_asks.as_ref() {
                    if page.loading {
                        p { class: "cv-older-asks cv-muted", role: "status", "Loading older asks…" }
                    } else if let Some(error) = page.error.as_ref() {
                        div { class: "cv-older-asks", role: "alert",
                            p { "{error}" }
                            ActionButton { label: "Retry loading older asks", onclick: move |_| on_intent.call(ConversationIntent::LoadOlderAsks) }
                        }
                    }
                }
                if display.entries.is_empty() && minimized.is_empty() && display.queue.is_empty() && matches!(display.history, HistoryState::Ready { .. }) {
                    p { class: "cv-empty", "Start a conversation" }
                }
                for (index, entry) in display.entries.iter().enumerate() {
                    div { key: "{display.id}:{entry.id()}", class: if matches!(entry, TranscriptEntry::Human(_) | TranscriptEntry::LocalHuman { .. } | TranscriptEntry::Assistant { .. }) { "cv-entry cv-message-entry" } else if matches!(entry, TranscriptEntry::Ask(_)) { "cv-entry cv-ask-entry" } else if matches!(entry, TranscriptEntry::Scene { .. }) { "cv-entry chat-scene-entry" } else if matches!(entry, TranscriptEntry::IntegrationEmbeds { .. }) { "cv-entry chat-integration-entry" } else { "cv-entry" }, "data-entry-id": entry.id(),
                        if index == request_tail {
                            WorkingStatus { working: display.working, compacting: display.compacting }
                        }
                        match entry {
                            TranscriptEntry::Human(message) => rsx! {
                                HumanMessageView { message: message.clone(), viewer_id: display.viewer_id.clone(), mode: EditMode::RewindRerun, on_intent,
                                    copy_request: Some(MessageCopyRequest { conversation_id: display.id.clone(), message_id: message.id.clone(), text: message.text.clone() }),
                                    copy_feedback: copy_feedback.clone(), on_copy, fork: can_fork,
                                    recorded_date: display.recorded_dates.get(entry.id()).cloned(),
                                }
                            },
                            TranscriptEntry::LocalHuman { message, unconfirmed } => {
                                let id = message.id.clone();
                                rsx! {
                                    HumanMessageView { message: message.clone(), viewer_id: display.viewer_id.clone(), mode: EditMode::RewindRerun, on_intent }
                                    if *unconfirmed {
                                        div { class: "cv-failed-send",
                                            Feedback { state: FeedbackState::Error("Delivery not confirmed. Check the conversation before retrying.".into()) }
                                            ActionButton { label: "Dismiss", onclick: move |_| on_intent.call(ConversationIntent::DismissFailedSend(id.clone())) }
                                        }
                                    }
                                }
                            },
                            TranscriptEntry::Assistant { id, text, streaming, attachments } => rsx! {
                                AssistantMessageView { text: text.clone(), visible_stream: if *streaming { visible_stream } else { None }, agent_name: display.agent_name.clone(), streaming: *streaming, latest: latest_assistant.as_ref() == Some(id),
                                    copy_request: MessageCopyRequest { conversation_id: display.id.clone(), message_id: id.clone(), text: text.clone() },
                                    copy_feedback: copy_feedback.clone(), on_copy,
                                    attachments: attachments.clone(), on_intent, fork: can_fork,
                                    recorded_date: display.recorded_dates.get(entry.id()).cloned(),
                                }
                            },
                            TranscriptEntry::Ask(ask) => rsx! { InlineAsk { display: ask.clone(), conversation_id: display.id.clone(), on_intent, on_copy, copy_feedback: copy_feedback.clone() } },
                            TranscriptEntry::Activity(block) => rsx! { ActivityView { block: block.clone(), on_intent: Some(on_intent) } },
                            TranscriptEntry::Scene { agent_id, scene, .. } => rsx! { SceneRow { agent_id: agent_id.clone(), scene: scene.clone() } },
                            TranscriptEntry::IntegrationEmbeds { integration_ids, .. } => integration_embeds.map(|render| render.call(integration_ids.clone())).unwrap_or_else(|| rsx! {}),
                            TranscriptEntry::Request(request) => rsx! { RequestView { request: request.clone(), on_intent } },
                            TranscriptEntry::FailedSend { id, text, error } => {
                                let id = id.clone();
                                rsx! { article { class: "cv-failed-send", aria_label: "Failed message",
                                    div { class: "cv-prose cv-markdown", {render_markdown(text)} }
                                    Feedback { state: FeedbackState::Error(error.clone()) }
                                    ActionButton { label: "Dismiss", onclick: move |_| on_intent.call(ConversationIntent::DismissFailedSend(id.clone())) }
                                } }
                            },
                        }
                    }
                }
                if (display.working || display.compacting.is_some()) && !trailing_requests {
                    WorkingStatus { working: display.working, compacting: display.compacting }
                }
                if !display.queue.is_empty() {
                section { class: "cv-entry cv-queue", id: queue_id.clone(), aria_label: "Queued messages",
                    h2 { class: "cv-sr-only", "Queued · {display.queue.len()}" }
                    for queued in &display.queue {
                        div { class: "cv-queue-item", key: "{queued.message.id}", id: format!("{queue_id}-{}", queued.message.id),
                            "data-queue-id": queued.message.id.clone(), tabindex: "-1", role: "group",
                            aria_label: format!("Queued message from {}", queued.message.sender_name),
                            if queued.state == QueueState::Claimed {
                                p { class: "cv-muted", role: "status", "Processing" }
                                HumanMessageView { message: HumanMessage { can_edit: false, edit: None, ..queued.message.clone() },
                                    viewer_id: display.viewer_id.clone(), mode: EditMode::Queued, on_intent }
                            } else {
                                HumanMessageView { message: queued.message.clone(), viewer_id: display.viewer_id.clone(), mode: EditMode::Queued, on_intent }
                                if (queued.message.sender_id == display.viewer_id || queued.can_delete) && queued.message.edit.is_none() {
                                    div { class: "cv-actions",
                                        ActionButton { label: if queued.message.sender_id == display.viewer_id { "Remove" } else { "Delete" }, onclick: {
                                            let id = queued.message.id.clone();
                                            move |_| on_intent.call(ConversationIntent::RemoveQueued(id.clone()))
                                        } }
                                        if queued.can_send_now {
                                            ActionButton { label: "Send now", onclick: {
                                                let id = queued.message.id.clone();
                                                move |_| on_intent.call(ConversationIntent::SendNow(id.clone()))
                                            } }
                                        }
                                    }
                                }
                            }
                        }
                    }
                    if can_clear_queue && display.queue.len() > 1 {
                        div { class: "cv-actions",
                            ActionButton { label: "Clear all", onclick: move |_| on_intent.call(ConversationIntent::ClearQueue) }
                        }
                    }
                }
                }
                }
            }
            if let ScrollState::Reading { unseen } = display.scroll {
                div { class: "cv-jump",
                    ActionButton { label: if unseen > 0 { format!("Jump to latest · {unseen} new") } else { "Jump to latest".into() },
                        onclick: move |_| {
                            scroll.jump(&jump_id);
                            on_intent.call(ConversationIntent::JumpLatest);
                        } }
                }
            }
            }
            div { class: "cv-sr-only cv-queue-status", role: "status", aria_live: "polite", aria_atomic: "true", "{queue_notice}" }
        }
    }
}

#[component]
fn HumanMessageView(
    message: HumanMessage,
    viewer_id: String,
    mode: EditMode,
    on_intent: EventHandler<ConversationIntent>,
    #[props(default)] copy_request: Option<MessageCopyRequest>,
    #[props(default)] copy_feedback: Option<MessageCopyFeedback>,
    #[props(default)] on_copy: Option<EventHandler<MessageCopyRequest>>,
    #[props(default)] fork: bool,
    #[props(default)] recorded_date: Option<RecordedMessageDate>,
) -> Element {
    let editable = message.editable_by(&viewer_id);
    let mut restore_focus = use_signal(|| false);
    let id = message.id.clone();
    let input_id = format!("{id}-edit");
    let info_id = format!("{id}-rewind");
    let save = message.save_intent(mode);
    rsx! {
        article { class: "cv-human", "data-message-id": message.id.clone(), aria_label: format!("Message from {}", message.sender_name),
            if editable && message.edit.is_some() {
                if let Some(edit) = &message.edit {
                    div { class: "cv-inline-edit",
                        label { class: "cv-muted", r#for: input_id.clone(), "Edit message" }
                        textarea { id: input_id, class: "cv-input", value: edit.draft.clone(), disabled: edit.state == EditState::Saving,
                            aria_describedby: if mode == EditMode::RewindRerun { Some(info_id.clone()) } else { None },
                            onmounted: move |event| async move { let _ = event.set_focus(true).await; },
                            oninput: {
                                let id = id.clone();
                                move |event| on_intent.call(ConversationIntent::EditDraft { message_id: id.clone(), text: event.value() })
                            },
                            onkeydown: {
                                let id = id.clone();
                                let saving = edit.state == EditState::Saving;
                                move |event| if event.key() == Key::Escape && !saving && !event.is_composing() {
                                    event.prevent_default();
                                    event.stop_propagation();
                                    on_intent.call(ConversationIntent::CancelEdit(id.clone()));
                                }
                            },
                        }
                        DraftStatus { sync: edit.sync.clone() }
                        match &edit.state {
                            EditState::Saving => rsx! { Feedback { state: FeedbackState::Saving } },
                            EditState::Failed(error) => rsx! { Feedback { state: FeedbackState::Error(error.clone()) } },
                            EditState::RewoundRerunFailed(error) => rsx! { Feedback { state: FeedbackState::Error(format!("Conversation rewound; rerun failed. {error}")) } },
                            _ => rsx! {},
                        }
                        div { class: "cv-edit-footer",
                            if mode == EditMode::RewindRerun {
                                details { class: "cv-rewind-info", id: info_id.clone(),
                                    summary { aria_label: "About editing sent messages", "ⓘ" }
                                    p { "Save rewinds and reruns this agent. Files and external actions are not undone. Unrelated queued messages stay queued." }
                                }
                            }
                            div { class: "cv-actions",
                                ActionButton { label: "Cancel", disabled: edit.state == EditState::Saving, onclick: {
                                    let id = id.clone();
                                    move |_| on_intent.call(ConversationIntent::CancelEdit(id.clone()))
                                } }
                                ActionButton { label: "Save", tone: ButtonTone::Primary, busy: edit.state == EditState::Saving, disabled: save.is_none(),
                                    onclick: move |_| if let Some(intent) = &save { on_intent.call(intent.clone()); } }
                            }
                        }
                    }
                }
            } else {
                div { class: "cv-human-bubble",
                    MessageBody { text: message.text.clone(), attachments: message.attachments.clone(), on_intent }
                }
                if editable {
                    div { class: if mode == EditMode::Queued { "cv-queued-edit" } else { "cv-message-actions" },
                    if mode == EditMode::RewindRerun {
                        {message_date(recorded_date)}
                    }
                    if mode == EditMode::RewindRerun && !message.text.is_empty() {
                        if let (Some(request), Some(on_copy)) = (copy_request.clone(), on_copy) {
                            {message_copy_button(request, copy_feedback, on_copy)}
                        }
                    }
                    button { r#type: "button", class: "cv-edit-button", id: format!("{id}-edit-button"), aria_label: "Edit", title: "Edit",
                        onmounted: move |event| async move {
                            if restore_focus() {
                                restore_focus.set(false);
                                let _ = event.set_focus(true).await;
                            }
                        },
                        onclick: move |_| {
                            restore_focus.set(true);
                            on_intent.call(ConversationIntent::BeginEdit(id.clone()));
                        },
                        if mode == EditMode::Queued { "Edit" } else {
                            svg { view_box: "0 0 24 24", fill: "none", "aria-hidden": "true",
                                path { d: "M15 5l4 4M4 20l4-1L20 7a2.8 2.8 0 0 0-4-4L4 15l-1 5Z", stroke: "currentColor", stroke_width: "1.6", stroke_linecap: "round", stroke_linejoin: "round" }
                            }
                        }
                    }
                    if fork { {fork_button(message.id.clone(), on_intent)} }
                    }
                } else if mode == EditMode::RewindRerun {
                    div { class: "cv-message-actions",
                        {message_date(recorded_date)}
                        if !message.text.is_empty() {
                            if let (Some(request), Some(on_copy)) = (copy_request.clone(), on_copy) {
                                {message_copy_button(request, copy_feedback, on_copy)}
                            }
                        }
                        if fork { {fork_button(message.id.clone(), on_intent)} }
                    }
                }
            }
        }
    }
}

#[component]
fn AssistantMessageView(
    visible_stream: Option<Signal<Option<String>>>,
    text: String,
    agent_name: String,
    streaming: bool,
    latest: bool,
    copy_request: MessageCopyRequest,
    copy_feedback: Option<MessageCopyFeedback>,
    on_copy: Option<EventHandler<MessageCopyRequest>>,
    attachments: Vec<AttachmentDisplay>,
    on_intent: EventHandler<ConversationIntent>,
    fork: bool,
    #[props(default)] recorded_date: Option<RecordedMessageDate>,
) -> Element {
    let text = visible_stream.and_then(|stream| stream()).unwrap_or(text);
    rsx! {
        article { class: if latest { "cv-assistant cv-latest-assistant" } else { "cv-assistant" }, aria_label: agent_name,
            MessageBody { text: text.clone(), attachments, on_intent, streaming }
            if streaming {
                div { class: "cv-message-actions cv-message-status",
                    span { class: "cv-streaming", role: "status", "Writing…" }
                }
            }
            else {
                div { class: "cv-message-actions",
                    {message_date(recorded_date)}
                    if !text.is_empty() {
                        if let Some(on_copy) = on_copy {
                            {message_copy_button(copy_request.clone(), copy_feedback, on_copy)}
                        }
                    }
                    if fork { {fork_button(copy_request.message_id, on_intent)} }
                }
            }
        }
    }
}

fn message_date(date: Option<RecordedMessageDate>) -> Element {
    rsx! {
        if let Some(date) = date {
            time { class: "cv-message-date", datetime: date.datetime.clone(), title: date.datetime,
                "{date.label}"
            }
        }
    }
}

fn fork_button(id: String, on_intent: EventHandler<ConversationIntent>) -> Element {
    rsx! {
        button { r#type: "button", class: "cv-fork-button", aria_label: "Fork from here", title: "Fork from here",
            onclick: move |_| on_intent.call(ConversationIntent::ForkFrom(id.clone())),
            svg { view_box: "0 0 24 24", fill: "none", stroke: "currentColor", stroke_width: "2", stroke_linecap: "round", stroke_linejoin: "round", "aria-hidden": "true",
                line { x1: "6", y1: "3", x2: "6", y2: "15" }
                circle { cx: "18", cy: "6", r: "3" }
                circle { cx: "6", cy: "18", r: "3" }
                path { d: "M18 9a9 9 0 0 1-9 9" }
            }
            "Fork From"
        }
    }
}

fn message_copy_button(
    request: MessageCopyRequest,
    feedback: Option<MessageCopyFeedback>,
    on_copy: EventHandler<MessageCopyRequest>,
) -> Element {
    let phase = feedback
        .as_ref()
        .filter(|feedback| feedback.request == request)
        .map(|feedback| feedback.phase)
        .unwrap_or_default();
    let label = match phase {
        MessageCopyPhase::Ready => "Copy message",
        MessageCopyPhase::Copying => "Copying…",
        MessageCopyPhase::Copied => "Copied",
        MessageCopyPhase::Failed => "Copy failed — retry",
    };
    rsx! {
        button { r#type: "button", class: "cv-edit-button cv-copy-button", aria_label: "Copy message", title: label,
            aria_busy: (phase == MessageCopyPhase::Copying).to_string(),
            onclick: move |_| { if phase != MessageCopyPhase::Copying { on_copy.call(request.clone()); } },
            svg { view_box: "0 0 24 24", fill: "none", "aria-hidden": "true", stroke: "currentColor", stroke_width: "1.6", stroke_linecap: "round", stroke_linejoin: "round",
                if phase == MessageCopyPhase::Copied { path { d: "M5 12l4 4L19 6" } }
                else { rect { x: "8", y: "8", width: "12", height: "12", rx: "2" } path { d: "M16 8V4a1 1 0 0 0-1-1H4a1 1 0 0 0-1 1v11a1 1 0 0 0 1 1h4" } }
            }
            span { class: "cv-sr-only", role: "status", aria_live: "polite", if phase != MessageCopyPhase::Ready { "{label}" } }
        }
    }
}

#[component]
fn MessageBody(
    #[props(default)] streaming: bool,
    text: String,
    attachments: Vec<AttachmentDisplay>,
    on_intent: EventHandler<ConversationIntent>,
) -> Element {
    let used = std::cell::RefCell::new(std::collections::HashSet::new());
    let rendered = if streaming && attachments.is_empty() {
        // Reparse the whole prefix: a later fence, table delimiter or reference
        // definition can still change earlier blocks. Only diff changed blocks;
        // don't put one-use stream prefixes in the shared history cache.
        let blocks = crate::ui::markdown::parse_markdown(&text);
        rsx! {
            for (index, block) in blocks.into_iter().enumerate() {
                StreamingBlock { key: "{index}", index, block: std::rc::Rc::new(block), on_intent }
            }
        }
    } else {
        crate::ui::markdown::render_markdown_with_text(&text, &|text| {
            message_run(text, &attachments, &used, on_intent)
        })
    };
    let trailing = attachments
        .into_iter()
        .filter(|file| !used.borrow().contains(&file.id))
        .collect::<Vec<_>>();
    rsx! {
        div { class: "cv-prose cv-markdown",
            {rendered}
            for attachment in trailing {
                SentAttachment { attachment, on_intent }
            }
        }
    }
}

#[component]
fn StreamingBlock(
    index: usize,
    block: std::rc::Rc<crate::ui::markdown::MdNode>,
    on_intent: EventHandler<ConversationIntent>,
) -> Element {
    crate::ui::markdown::render_block(
        &block,
        index,
        Some(&|text| message_run(text, &[], &Default::default(), on_intent)),
    )
}

fn message_run(
    text: &str,
    attachments: &[AttachmentDisplay],
    used: &std::cell::RefCell<std::collections::HashSet<String>>,
    on_intent: EventHandler<ConversationIntent>,
) -> Element {
    // Check the decoded text run, so escaped/entity markers still work.
    if !text.is_empty() && !text.contains("[File: ") && !text.contains("[attachment:") {
        return rsx! { "{text}" };
    }
    let parts = super::content::parts(text, attachments, &mut used.borrow_mut());
    rsx! {
        for part in parts {
            match part {
                super::content::Part::Text(text) => rsx! { "{text}" },
                super::content::Part::File(attachment) => rsx! { SentAttachment { attachment, on_intent } },
            }
        }
    }
}

#[component]
fn SentAttachment(
    attachment: AttachmentDisplay,
    on_intent: EventHandler<ConversationIntent>,
) -> Element {
    let id = attachment.id.clone();
    let mut failed_src = use_signal(|| None::<String>);
    let unavailable = attachment.state == AttachmentState::Unavailable
        || failed_src().is_some_and(|src| attachment.image_src.as_ref() == Some(&src));
    if attachment.state == AttachmentState::Ready && attachment.image_src.is_none() {
        if let Some(preview) = crate::ui::text_attachment(&attachment.name, None) {
            return preview;
        }
    }
    rsx! {
        span { class: "cv-attachment cv-sent-attachment",
            if unavailable {
                span { "{attachment.name}" }
                span { class: "cv-muted", "Unavailable" }
            } else if let Some(src) = &attachment.image_src {
                button { r#type: "button", class: "cv-image-button", aria_label: format!("Preview {}", attachment.name),
                    onclick: move |_| on_intent.call(ConversationIntent::PreviewAttachment(id.clone())),
                    img { src: src.clone(), alt: attachment.name.clone(),
                        onerror: { let src = src.clone(); move |_| failed_src.set(Some(src.clone())) }
                    }
                }
            } else {
                ActionButton { label: format!("Download {}", attachment.name),
                    onclick: move |_| on_intent.call(ConversationIntent::DownloadAttachment(id.clone())) }
            }
            span { class: "cv-muted", "{attachment.detail}" }
        }
    }
}

#[component]
fn DraftStatus(sync: DraftSync) -> Element {
    let state = match sync {
        DraftSync::Synced => FeedbackState::Idle,
        DraftSync::Syncing => FeedbackState::Saving,
        DraftSync::Failed(error) => {
            FeedbackState::Error(format!("Draft kept on this device. {error}"))
        }
        DraftSync::LocalUploads => FeedbackState::Idle,
    };
    rsx! { Feedback { state } }
}

/// Selected agent's halt cause, rendered directly above the composer.
#[component]
pub fn AgentErrorNotice(error: AgentErrorDisplay, on_retry: EventHandler<()>) -> Element {
    let message = error
        .message
        .clone()
        .unwrap_or_else(|| AGENT_ERROR_UNCAPTURED.to_owned());
    let label = if error.drops_history {
        "Retry (drops old history)"
    } else {
        "Retry"
    };
    rsx! {
        Styles {}
        section { class: "ui-conversation cv-agent-error", role: "alert", aria_label: "Agent error",
            div { class: "cv-agent-error-body",
                p { class: "cv-agent-error-title", {AGENT_ERROR_TITLE} }
                p { class: "cv-agent-error-message", {message} }
            }
            if error.can_retry {
                ActionButton { label, onclick: move |_| on_retry.call(()) }
            }
        }
    }
}

fn request_tab_id(conversation_id: &str) -> String {
    format!("{conversation_id}-request-tab")
}

fn use_request_tab_focus(display: &ConversationDisplay, minimized: &[MinimizedRequest]) {
    use super::focus::FocusSnapshot;
    let previous =
        use_hook(|| std::rc::Rc::new(std::cell::RefCell::new(Vec::<MinimizedRequest>::new())));
    let restored = previous.borrow().iter().find_map(|request| {
        display.entries.iter().find_map(|entry| match entry {
            TranscriptEntry::Request(visible) if visible.id == request.id => {
                Some(visible.id.clone())
            }
            _ => None,
        })
    });
    *previous.borrow_mut() = minimized.to_vec();
    let minimized_focus = minimized.iter().find_map(|request| {
        let focus = FocusSnapshot::within(&request.id);
        focus.was_focused().then_some(focus)
    });
    let tab_id = request_tab_id(&display.id);
    let tab_focus = FocusSnapshot::within_scope(&tab_id, Some(&display.id));
    use_effect(use_reactive(
        (
            &minimized_focus,
            &tab_id,
            &tab_focus,
            &restored,
            &display.id,
        ),
        move |(minimized_focus, tab_id, tab_focus, restored, history_id)| {
            if let Some(focus) = minimized_focus {
                focus.restore(std::slice::from_ref(&tab_id), Some(&tab_id));
            }
            if let Some(id) = restored {
                tab_focus.reveal(std::slice::from_ref(&id));
            } else {
                tab_focus.restore(std::slice::from_ref(&history_id), None);
            }
        },
    ));
}

#[component]
pub fn MinimizedRequestTab(
    conversation_id: String,
    requests: Vec<MinimizedRequest>,
    on_intent: EventHandler<ConversationIntent>,
) -> Element {
    let count: usize = requests.iter().map(|request| request.questions).sum();
    if count == 0 {
        return rsx! {};
    }
    let noun = if count == 1 { "question" } else { "questions" };
    let label = format!("Restore {count} minimized {noun}");
    rsx! {
        button { id: request_tab_id(&conversation_id), class: "cv-request-tab", r#type: "button",
            aria_label: label.clone(), title: label, aria_controls: conversation_id,
            onclick: move |_| {
                for request in &requests {
                    on_intent.call(ConversationIntent::RestoreRequest(request.id.clone()));
                }
            },
            svg { width: "12", height: "12", view_box: "0 0 12 12", "aria-hidden": "true",
                path { d: "M2.5 7.5 6 4l3.5 3.5", fill: "none", stroke: "currentColor", stroke_width: "1.5", stroke_linecap: "round", stroke_linejoin: "round" }
            }
            "{count}"
        }
    }
}

#[component]
pub fn Composer(
    display: ComposerDisplay,
    #[props(default)] request_tab: Option<Element>,
    #[props(default)] submit_disabled: bool,
    #[props(default)] commands: Vec<SlashCommand>,
    #[props(default)] ask_available: bool,
    #[props(default)] command_target: Option<String>,
    #[props(default = "Message…".into())] placeholder: String,
    on_intent: EventHandler<ComposerIntent>,
    on_attachments: EventHandler<AttachmentSelection>,
) -> Element {
    let locked = display.readonly || display.phase != ComposerPhase::Ready;
    let is_ask = ask_question(&display.text).is_some();
    let can_submit = !submit_disabled && display.can_submit_command(ask_available);
    let mut choice = use_signal(|| None::<usize>);
    let mut pointer_active = use_signal(|| false);
    let mut dismissed = use_signal(|| None::<String>);
    let mut matches = slash_matches(&display.text, &commands, ask_available);
    matches.reverse();
    let highlighted = super::commands::token(&display.text, &commands, ask_available);
    let show_menu = !locked
        && slash_query(&display.text).is_some()
        && dismissed.read().as_ref() != Some(&display.text);
    let selected = choice()
        .unwrap_or(matches.len().saturating_sub(1))
        .min(matches.len().saturating_sub(1));
    let menu_id = format!("{}-commands", display.id);
    let options = matches.clone();
    let menu_text = display.text.clone();
    let active_option = (show_menu && !matches.is_empty()).then(|| format!("{menu_id}-{selected}"));
    let focus_owner = display.height_owner.clone();
    let input_id = format!("{}-text", display.id);
    let files_id = format!("{}-files", display.id);
    let scroll_input = input_id.clone();
    let resize_input = input_id.clone();
    let mirror_input = input_id.clone();
    let reveal_menu = menu_id.clone();
    use_effect(use_reactive((&active_option,), move |(active_option,)| {
        super::commands::reveal(&reveal_menu, active_option.as_deref());
    }));
    use_effect(use_reactive(
        (&display.text, &display.height_owner),
        move |_| {
            super::commands::sync_scroll(&mirror_input);
        },
    ));
    let ask_blocked = if is_ask && !ask_available {
        Some("Select an existing agent to Ask.")
    } else if is_ask && !display.attachments.is_empty() {
        Some("Snapshot Ask does not support attachments. Remove them or keep this as a normal message.")
    } else {
        None
    };
    let sizing = sizing::use_sizing(
        input_id.clone(),
        display.height_owner.clone(),
        display.text.clone(),
        display.manual_height,
        locked,
        on_intent,
    );
    #[cfg(target_arch = "wasm32")]
    super::caret::use_caret(input_id.clone(), &display);
    let keyboard_sizing = sizing.clone();
    rsx! {
        Styles {}
        section { class: if highlighted.is_some_and(|(_, _, known)| known) { "ui-conversation cv-composer cv-valid-command" } else { "ui-conversation cv-composer" }, aria_label: "Message composer",
            ondragover: move |event| if !locked { event.prevent_default(); },
            ondrop: move |event| {
                event.prevent_default();
                if !locked {
                    let files = event.data_transfer().files();
                    if !files.is_empty() { on_attachments.call(AttachmentSelection::Files { source: AttachmentSource::Drop, files }); }
                }
            },
            {request_tab}
            if show_menu {
                div { id: menu_id.clone(), role: "listbox", aria_label: "Commands", class: "cv-command-menu",
                    "data-compact": (matches.len() == 1).to_string(),
                    "data-pointer-active": pointer_active().to_string(),
                    onmousemove: move |_| pointer_active.set(true),
                    onmouseleave: move |_| pointer_active.set(false),
                    if matches.len() != 1 {
                        div { class: "cv-command-heading", role: "presentation",
                            if let Some(target) = command_target { "Commands for {target}" } else { "Commands and skills" }
                        }
                    }
                    div { id: format!("{menu_id}-options"), class: "cv-command-options", role: "presentation",
                        if matches.is_empty() { p { class: "cv-command-empty", "No matching commands" } }
                        for (index, command) in matches.iter().enumerate() {
                            button { key: "{command.name}", id: format!("{menu_id}-{index}"), r#type: "button", role: "option",
                                class: "cv-command", aria_selected: (index == selected).to_string(),
                                onmousedown: move |event| event.prevent_default(),
                                onclick: { let name = command.name.clone(); move |_| { choice.set(None); on_intent.call(ComposerIntent::DraftChanged(format!("/{name} "))); } },
                                b { "/{command.name}" } span { "{command.description}" }
                                em { if command.name == "ask" { "Command" } else { "Skill" } }
                            }
                        }
                    }
                    if matches.len() != 1 {
                        div { class: "cv-command-footer", role: "presentation", "↑ ↓ navigate · Enter select · Esc dismiss" }
                    }
                }
            }
            if !display.attachments.is_empty() {
                div { class: "cv-attachments", aria_label: "Draft attachments",
                    for attachment in &display.attachments {
                        DraftAttachment { attachment: attachment.clone(), readonly: display.readonly || matches!(display.phase, ComposerPhase::Submitting | ComposerPhase::Delivering), on_intent }
                    }
                }
            }
            button { r#type: "button", class: "cv-resize", aria_label: "Composer height",
                title: "Drag up to resize; Arrow Up/Down to resize; double-click for auto size",
                disabled: locked,
                onmousedown: move |event| { event.prevent_default(); sizing.start(event.client_coordinates().y); },
                onkeydown: move |event| if keyboard_sizing.keyboard(&event.key()) { event.prevent_default(); event.stop_propagation(); },
                ondoubleclick: move |_| if !locked { on_intent.call(ComposerIntent::SetHeight(None)); },
            }
            if display.manual_height.is_some() {
                button { r#type: "button", class: "cv-auto-size", disabled: locked, onclick: move |_| on_intent.call(ComposerIntent::SetHeight(None)), "Auto size" }
            }
            label { class: "cv-sr-only", r#for: input_id.clone(), "Message" }
            div { class: if highlighted.is_some() { "cv-composer-input cv-command-mode" } else { "cv-composer-input" },
            if let Some((token, rest, known)) = highlighted {
                pre { id: format!("{input_id}-mirror"), class: "cv-composer-text cv-command-mirror", aria_hidden: "true",
                    span { class: if known { "cv-command-token cv-command-known" } else { "cv-command-token" }, "{token}" }
                    "{rest}"
                    // Preserve the native textarea's final empty line when scrolling.
                    "\u{200b}"
                }
            }
            textarea { id: input_id, class: "cv-input cv-composer-text", placeholder, rows: "1", value: display.text,
                "aria-description": ask_blocked,
                onscroll: move |_| super::commands::sync_scroll(&scroll_input),
                // Wrapping can add a scrollbar without scrolling. Observe the content box,
                // including changes from panel resizes that do not resize the window.
                onresize: move |_| super::commands::sync_scroll(&resize_input),
                "data-composer-owner": focus_owner,
                readonly: locked,
                aria_controls: show_menu.then(|| menu_id.clone()), aria_expanded: show_menu.to_string(), aria_activedescendant: active_option,
                oninput: move |event| if !locked { choice.set(None); pointer_active.set(false); dismissed.set(None); on_intent.call(ComposerIntent::DraftChanged(event.value())); },
                onpaste: move |event| if !locked { on_attachments.call(AttachmentSelection::Paste(event)); },
                onkeydown: move |event| {
                    if show_menu && !event.is_composing() && !(event.key() == Key::Enter && event.modifiers().shift()) && matches!(event.key(), Key::ArrowDown | Key::ArrowUp | Key::Enter | Key::Tab | Key::Escape) {
                        event.prevent_default(); event.stop_propagation();
                        pointer_active.set(false);
                        match event.key() {
                            Key::Escape => dismissed.set(Some(menu_text.clone())),
                            Key::ArrowDown if !options.is_empty() => choice.set(Some((selected + 1) % options.len())),
                            Key::ArrowUp if !options.is_empty() => choice.set(Some((selected + options.len() - 1) % options.len())),
                            Key::Enter | Key::Tab => if let Some(command) = options.get(selected) { on_intent.call(ComposerIntent::DraftChanged(format!("/{} ", command.name))); },
                            _ => {},
                        }
                        return;
                    }
                    if event.key() == Key::Escape && !event.is_composing() {
                        event.prevent_default();
                        event.stop_propagation();
                        on_intent.call(ComposerIntent::Dismiss);
                    } else if event.key() == Key::Enter && !event.modifiers().shift() && !event.is_composing() {
                        event.prevent_default();
                        if can_submit { on_intent.call(ComposerIntent::Submit); }
                    }
                },
            }
            }
            div { class: "cv-composer-footer",
                label { class: if locked { "cv-file-picker cv-disabled" } else { "cv-file-picker" },
                    r#for: files_id.clone(), title: "Attach files",
                    span { class: "cv-sr-only", "Attach files" }
                    svg { view_box: "0 0 24 24", fill: "none", "aria-hidden": "true",
                        path { d: "m8 12 6-6a3 3 0 0 1 4 4l-8 8a5 5 0 0 1-7-7l8-8", stroke: "currentColor", stroke_width: "1.5", stroke_linecap: "round", stroke_linejoin: "round" }
                    }
                    input { id: files_id, class: "cv-file-input", r#type: "file", multiple: true, disabled: locked,
                        onchange: move |event| {
                            let files = event.files();
                            if !files.is_empty() { on_attachments.call(AttachmentSelection::Files { source: AttachmentSource::Picker, files }); }
                        }
                    }
                }
                div { class: "cv-actions",
                    label { class: "cv-priority", title: "Priority interrupts current work; turn off to queue normally",
                        input { r#type: "checkbox", checked: display.priority && !is_ask, disabled: locked || is_ask,
                            onchange: move |event| if !locked { on_intent.call(ComposerIntent::SetPriority(event.checked())); }
                        }
                        "Priority"
                    }
                    if display.phase == ComposerPhase::WaitingUploads {
                        ActionButton { label: "Cancel", onclick: move |_| on_intent.call(ComposerIntent::CancelUploadWait) }
                    } else {
                        button { r#type: "button", class: "cv-send",
                            aria_label: if display.phase == ComposerPhase::Submitting { "Sending…" } else if is_ask { "Ask" } else if display.agent_working && !display.priority { "Queue" } else { "Send" },
                            title: if is_ask { "Ask without interrupting" } else if display.agent_working && !display.priority { "Queue" } else { "Send" },
                            disabled: !can_submit, aria_busy: (display.phase == ComposerPhase::Submitting).to_string(),
                            onclick: move |_| on_intent.call(ComposerIntent::Submit),
                            svg { view_box: "0 0 24 24", fill: "none", "aria-hidden": "true",
                                path { d: "M12 18V6M7 11l5-5 5 5", stroke: "currentColor", stroke_width: "1.5", stroke_linecap: "round", stroke_linejoin: "round" }
                            }
                        }
                    }
                }
            }
            if display.phase == ComposerPhase::WaitingUploads {
                span { role: "status", class: "cv-muted cv-upload-wait-status", "Waiting for uploads" }
            } else if display.phase == ComposerPhase::Submitting {
                span { role: "status", class: "cv-sr-only", "Sending…" }
            }
            DraftStatus { sync: display.sync.clone() }
            if display.sync == DraftSync::LocalUploads {
                span { class: "cv-muted", "Uploads in progress on this device" }
            }
        }
    }
}

#[component]
fn DraftAttachment(
    attachment: AttachmentDisplay,
    readonly: bool,
    on_intent: EventHandler<ComposerIntent>,
) -> Element {
    let id = attachment.id.clone();
    rsx! {
        div { class: "cv-attachment cv-draft-attachment",
            if let Some(src) = attachment.image_src {
                button { r#type: "button", class: "cv-image-button", aria_label: format!("Preview {}", attachment.name),
                    onclick: {
                        let id = id.clone();
                        move |_| on_intent.call(ComposerIntent::PreviewAttachment(id.clone()))
                    },
                    img { src, alt: attachment.name.clone() }
                }
            }
            div { class: "cv-attachment-copy",
                strong { "{attachment.name}" }
                span { class: "cv-muted", "{attachment.detail}" }
                match &attachment.state {
                    AttachmentState::Uploading { percent } => rsx! {
                        progress { max: "100", value: percent.map(|value| value.min(100).to_string()), aria_label: format!("Uploading {}", attachment.name) }
                        span { class: "cv-muted", if let Some(percent) = percent { "{percent}%" } else { "Uploading…" } }
                    },
                    AttachmentState::Failed(error) => rsx! { Feedback { state: FeedbackState::Error(error.clone()) } },
                    AttachmentState::Unavailable => rsx! { span { class: "cv-muted", "Unavailable" } },
                    AttachmentState::Ready => rsx! { span { class: "cv-muted", "Uploaded" } },
                }
            }
            div { class: "cv-actions",
                if matches!(attachment.state, AttachmentState::Failed(_)) {
                    ActionButton { label: "Retry upload", disabled: readonly, onclick: {
                        let id = id.clone();
                        move |_| on_intent.call(ComposerIntent::RetryUpload(id.clone()))
                    } }
                }
                ActionButton { label: "Remove", disabled: readonly,
                    onclick: move |_| on_intent.call(ComposerIntent::RemoveAttachment(id.clone())) }
            }
        }
    }
}

#[derive(Default)]
pub(super) struct ActivityPromotion {
    block_id: String,
    singleton: Option<String>,
    opened_event: Option<String>,
}

impl ActivityPromotion {
    pub(super) fn update(&mut self, block: &ActivityBlock, open: bool) -> Option<String> {
        if self.block_id != block.id {
            *self = Self {
                block_id: block.id.clone(),
                ..Self::default()
            };
        }
        if block.events.len() == 1 {
            self.singleton = Some(block.events[0].id.clone());
            self.opened_event = None;
        } else if let Some(singleton) = self.singleton.take() {
            self.opened_event = block
                .events
                .iter()
                .find(|event| event.id == singleton && open)
                .map(|event| event.id.clone());
        }
        self.opened_event.clone()
    }
}

#[derive(Default)]
pub(super) struct ActivityLabelTransition {
    block_id: String,
    event_id: String,
    pub(super) current: String,
    pub(super) previous: Option<String>,
    pub(super) revision: u64,
}

impl ActivityLabelTransition {
    pub(super) fn update(&mut self, block_id: &str, event_id: &str, label: String) {
        if self.block_id != block_id {
            *self = Self {
                block_id: block_id.into(),
                event_id: event_id.into(),
                current: label,
                ..Self::default()
            };
        } else {
            if self.current != label {
                if self.event_id != event_id {
                    self.previous = Some(std::mem::replace(&mut self.current, label));
                    self.revision = self.revision.wrapping_add(1);
                } else {
                    self.current = label;
                }
            }
            self.event_id = event_id.into();
        }
    }
}

#[component]
pub fn ActivityView(
    block: ActivityBlock,
    #[props(default)] on_intent: Option<EventHandler<ConversationIntent>>,
) -> Element {
    let transition =
        use_hook(|| std::rc::Rc::new(std::cell::RefCell::new(ActivityLabelTransition::default())));
    transition.borrow_mut().update(
        &block.id,
        block
            .events
            .last()
            .map(|event| event.id.as_str())
            .unwrap_or_default(),
        activity_summary(&block.events),
    );
    let transition = transition.borrow();
    let node_id = use_hook(|| format!("cv-activity-{}", dioxus::dioxus_core::current_scope_id().0));
    let promotion =
        use_hook(|| std::rc::Rc::new(std::cell::RefCell::new(ActivityPromotion::default())));
    // The outer details stays mounted as a singleton becomes a group, keeping
    // open state and focus; an open event is expanded inside the new group.
    let opened_event = promotion
        .borrow_mut()
        .update(&block, super::focus::activity_open(&node_id));
    rsx! {
        Styles {}
        details { class: "ui-conversation cv-activity", id: node_id,
            summary { span { class: "cv-activity-chevron", aria_hidden: "true" }
                span { class: "cv-inline-tool-label",
                    if let Some(previous) = &transition.previous {
                        span { key: "previous-{transition.revision}", class: "cv-inline-tool-previous", aria_hidden: "true", "{previous}" }
                    }
                    // A keyed template root is required to restart the incoming animation.
                    for revision in [transition.revision] {
                        span { key: "current-{revision}", class: if transition.previous.is_some() { "cv-inline-tool-current cv-inline-tool-enter" } else { "cv-inline-tool-current" },
                            "data-tool-label": transition.current.clone(), "{transition.current}"
                        }
                    }
                }
            }
            if let [event] = block.events.as_slice() {
                ActivityEventBody { event: event.clone(), on_intent }
            } else {
                div { class: "cv-activity-list",
                    for event in &block.events {
                        div { class: "cv-activity-event", key: "{event.id}",
                            details { class: if matches!(event.detail, ActivityDetail::Ask(_)) { "cv-ask" } else { "" },
                                open: (opened_event.as_deref() == Some(event.id.as_str())).then_some(true),
                                summary { "{event.arrival_label}" }
                                ActivityEventBody { event: event.clone(), on_intent }
                            }
                        }
                    }
                }
            }
        }
    }
}

#[component]
fn ActivityEventBody(
    event: ActivityEvent,
    on_intent: Option<EventHandler<ConversationIntent>>,
) -> Element {
    match event.detail {
        ActivityDetail::Tool {
            name,
            status,
            detail,
        } => rsx! {
            div { class: "cv-activity-detail", aria_label: format!("{name} · {status}"),
                {crate::ui::markdown::render_detail(format!("{name} · {status}"), detail)}
            }
        },
        ActivityDetail::System { origin, detail } => rsx! {
            p { class: "cv-activity-detail", aria_label: origin, "{detail}" }
        },
        ActivityDetail::Ask(ask) => rsx! { AgentAskBody { ask, on_intent } },
    }
}

#[component]
fn AgentAskBody(ask: AgentAsk, on_intent: Option<EventHandler<ConversationIntent>>) -> Element {
    let view_id = ask.open_id.as_ref().or(ask.continue_id.as_ref());
    match ask.presentation {
        AskPresentation::ContextQuestion => rsx! {
            div { class: "cv-ask-owned cv-ask-question", "{ask.question}" }
        },
        AskPresentation::ContextAnswer => rsx! {
            div { class: "cv-ask-owned cv-ask-answer", "{ask.answer.as_deref().unwrap_or_default()}" }
        },
        AskPresentation::SeparateQuestion { answer_follows } => rsx! {
            div { class: "cv-ask-body",
                div { class: "cv-ask-route", "{ask.asker} → {ask.respondent} · Separate question" }
                div { class: "cv-ask-question", "{ask.question}" }
                div { class: "cv-ask-slot",
                    if answer_follows { "Question recorded here. Its later answer appears at the point it arrived." }
                    else if let Some(answer) = &ask.answer { div { class: "cv-ask-answer", "{answer}" } }
                    else { "Waiting for a separate answer." }
                }
                if let (Some(callback), Some(on_intent)) = (&ask.open_id, on_intent) {
                    ActionButton { label: "View Ask", onclick: { let callback = callback.clone(); move |_| on_intent.call(ConversationIntent::OpenAsk(callback.clone())) } }
                }
                if ask.delivery == AskDelivery::Snapshot {
                    div { class: "cv-ask-context", "Snapshot Ask · based on {ask.respondent}’s context through receipt. This exchange wasn’t added to {ask.respondent}’s conversation context." }
                }
            }
        },
        AskPresentation::SeparateAnswer | AskPresentation::SeparateFailure => rsx! {
            div { class: "cv-ask-body", "data-callback-id": view_id.cloned(),
                if ask.presentation == AskPresentation::SeparateFailure {
                    div { class: "cv-ask-route", "{ask.respondent} → {ask.asker} · Ask failed" }
                    p { class: "cv-muted", {ask.failure.as_deref().unwrap_or("The ask did not complete")} }
                    if ask.continue_id.is_some() {
                        p { class: "cv-muted", "The read-only-context ask did not complete. Its retained history can be continued in a new agent." }
                    }
                } else {
                    div { class: "cv-ask-route", "{ask.respondent} → {ask.asker} · Separate answer" }
                    div { class: "cv-ask-answer", "{ask.answer.as_deref().unwrap_or_default()}" }
                }
                if let (Some(callback), Some(on_intent)) = (view_id, on_intent) {
                    ActionButton { label: "View Ask", onclick: { let callback = callback.clone(); move |_| on_intent.call(ConversationIntent::OpenAsk(callback.clone())) } }
                }
                if let (Some(callback), Some(on_intent)) = (&ask.continue_id, on_intent) {
                    ActionButton { label: "Continue here", onclick: { let callback = callback.clone(); move |_| on_intent.call(ConversationIntent::ContinueAskHere(callback.clone())) } }
                    ActionButton { label:"Continue in new agent", onclick: { let callback = callback.clone(); move |_| on_intent.call(ConversationIntent::ContinueAsk(callback.clone())) } }
                }
                if ask.delivery == AskDelivery::Snapshot {
                    div { class: "cv-ask-context", "Snapshot Ask · this exchange wasn’t added to {ask.respondent}’s conversation context." }
                }
            }
        },
    }
}

/// The agent's working status. Idle, it keeps its height as an empty slot.
#[component]
fn WorkingStatus(working: bool, compacting: Option<CompactingInfo>) -> Element {
    let active = working || compacting.is_some();
    rsx! {
        div { class: if active { "cv-working" } else { "cv-working cv-working-idle" }, role: "status", aria_live: "polite",
            if let Some(info) = compacting {
                crate::surfaces::compacting::CompactingGlyph {}
                span { class: "cv-working-label cv-compacting-label",
                    span { class: "cv-working-ink cv-compacting-ink", style: crate::surfaces::cassini::initial_ink_style(), "Compacting" }
                    if let Some(tokens) = info.tokens_label() {
                        span { class: "cv-compacting-tokens",
                            span { class: "cv-sr-only", ", " }
                            span { aria_hidden: "true", " · " }
                            "{tokens} tokens"
                        }
                    }
                }
            } else if working {
                span { class: "cv-working-planet", aria_hidden: "true",
                    crate::surfaces::cassini::CassiniOrbit {}
                }
                span { class: "cv-working-label", span { class: "cv-working-ink", style: crate::surfaces::cassini::initial_ink_style(), "Working…" } }
            }
        }
    }
}

#[component]
pub fn RequestView(request: HumanRequest, on_intent: EventHandler<ConversationIntent>) -> Element {
    let id = request.id.clone();
    let focus = super::focus::FocusSnapshot::within(&id);
    use_effect(use_reactive(
        (&id, &focus, &request.state, &request.eligible),
        move |(id, focus, _, _)| focus.restore(&[id], None),
    ));
    let blocked = !request.eligible
        || matches!(
            request.state,
            RequestState::Delivering
                | RequestState::Submitting
                | RequestState::Declining
                | RequestState::Resolved { .. }
        );
    let answered = matches!(request.state, RequestState::Resolved { .. });
    let tool_approval = matches!(request.content, RequestContent::ToolApproval { .. });
    let ordinary = matches!(request.content, RequestContent::Questions(_));
    let minimize_id = id.clone();
    let decline_id = id.clone();
    let can_submit = request.can_submit();
    if request.minimized_question_count().is_some() {
        return rsx! {};
    }
    rsx! {
        Styles {}
        section { class: "ui-conversation cv-request",
            id: request.id.clone(), "data-request-id": request.id.clone(), tabindex: "-1", aria_label: format!("Request from {}", request.agent_name),
            div { class: "cv-request-header",
                h3 { if tool_approval { "Tool approval · {request.agent_name}" } else if answered { "Answered" } else { "{request.agent_name} needs you" } }
                if !tool_approval && !answered {
                    div { class: "cv-request-controls",
                        if ordinary {
                            button { r#type: "button", class: "cv-request-minimize", aria_label: "Minimize request", title: "Minimize request", disabled: blocked,
                                onclick: move |_| on_intent.call(ConversationIntent::MinimizeRequest(minimize_id.clone())), "−" }
                        }
                        button { r#type: "button", class: "cv-request-decline", aria_label: "Refuse to answer", title: "Refuse to answer", disabled: blocked,
                            onclick: move |_| on_intent.call(ConversationIntent::DeclineRequest(decline_id.clone())), "×" }
                    }
                }
            }
            match &request.content {
                RequestContent::ToolApproval { preview } => {
                    let allow_id = id.clone();
                    rsx! {
                        pre { class: "cv-tool-approval-preview", "{preview}" }
                        if !answered {
                            div { class: "cv-actions",
                                ActionButton { label: "Allow once", disabled: blocked,
                                    onclick: move |_| on_intent.call(ConversationIntent::DecideToolApproval { request_id: allow_id.clone(), decision: ToolApprovalChoice::AllowOnce }) }
                                ActionButton { label: "Deny", disabled: blocked,
                                    onclick: move |_| on_intent.call(ConversationIntent::DecideToolApproval { request_id: id.clone(), decision: ToolApprovalChoice::Deny }) }
                            }
                        }
                    }
                },
                RequestContent::Protected { label } => rsx! {
                    p { "{label}" }
                    div { class: "cv-protected", "Protected credential request" }
                    if !answered {
                        ActionButton { label: "Provide securely", disabled: blocked,
                            onclick: move |_| on_intent.call(ConversationIntent::OpenProtectedRequest(id.clone())) }
                    }
                },
                RequestContent::Questions(questions) => rsx! {
                    for (index, question) in questions.iter().enumerate() {
                        fieldset { class: "cv-question", disabled: blocked,
                            legend { class: "cv-sr-only", "{crate::ui::markdown::markdown_to_plain(&question.prompt)}" }
                            div { class: "cv-request-markdown cv-question-prompt", {render_markdown(&question.prompt)} }
                            if let RequestState::Resolved { answers, .. } = &request.state {
                                p { class: "cv-answer", "{answers.get(index).cloned().unwrap_or_default()}" }
                            } else {
                                div { class: "cv-options",
                                    for option in &question.options {
                                        div { class: "cv-option",
                                            div { class: "cv-request-markdown cv-option-content", {render_markdown(option)} }
                                            // A sibling selection target keeps Markdown links and code-copy
                                            // controls out of a nested button and preserves the raw answer.
                                            button { r#type: "button", class: "cv-option-select",
                                                aria_label: crate::ui::markdown::markdown_to_plain(option),
                                                aria_pressed: (question.draft == *option).to_string(),
                                                disabled: question.withholds(option),
                                                onclick: {
                                                    let id = id.clone();
                                                    let option = option.clone();
                                                    move |_| on_intent.call(ConversationIntent::AnswerDraft { request_id: id.clone(), question: index, text: option.clone() })
                                                },
                                            }
                                        }
                                    }
                                }
                                label { class: "cv-sr-only", r#for: format!("{id}-answer-{index}"), "Answer: {crate::ui::markdown::markdown_to_plain(&question.prompt)}" }
                                textarea { id: format!("{id}-answer-{index}"), class: "cv-input cv-answer-input", placeholder: "Your answer…", value: question.draft.clone(),
                                    onkeydown: {
                                        let id = id.clone();
                                        move |event: KeyboardEvent| {
                                            if event.key() == Key::Enter && answer_shortcut(event.modifiers().ctrl(), event.modifiers().shift() || event.modifiers().alt() || event.modifiers().meta(), event.is_auto_repeating(), event.is_composing()) {
                                                event.prevent_default(); event.stop_propagation();
                                                if can_submit { on_intent.call(ConversationIntent::SubmitAnswer(id.clone())); }
                                            }
                                        }
                                    },
                                    oninput: {
                                        let id = id.clone();
                                        move |event| on_intent.call(ConversationIntent::AnswerDraft { request_id: id.clone(), question: index, text: event.value() })
                                    }
                                }
                            }
                        }
                    }
                    if !answered {
                        div { class: "cv-actions",
                            ActionButton { label: "Submit answer", tone: ButtonTone::Primary,
                                disabled: !can_submit,
                                busy: request.state == RequestState::Submitting,
                                onclick: move |_| on_intent.call(ConversationIntent::SubmitAnswer(id.clone())) }
                        }
                    }
                },
            }
            match &request.state {
                RequestState::Failed(error) => rsx! { Feedback { state: FeedbackState::Error(error.clone()) } },
                _ => rsx! {},
            }
            div { class: "cv-muted cv-request-status", role: "status", aria_live: "polite", aria_atomic: "true",
                match &request.state {
                    RequestState::Submitting if tool_approval => rsx! { "Submitting decision…" },
                    RequestState::Submitting => rsx! { "Submitting answer…" },
                    RequestState::Declining => rsx! { "Declining request…" },
                    RequestState::Resolved { answered_by, .. } => rsx! { "Answered by {answered_by}" },
                    _ if !request.eligible => rsx! { "Waiting for an eligible person" },
                    _ => rsx! {},
                }
            }
        }
    }
}

#[component]
pub fn AttachmentPreview(
    id: String,
    attachment: AttachmentDisplay,
    on_close: EventHandler<()>,
) -> Element {
    let mut failed_src = use_signal(|| None::<String>);
    let unavailable = attachment.state == AttachmentState::Unavailable
        || failed_src().is_some_and(|src| attachment.image_src.as_ref() == Some(&src));
    rsx! {
        Styles {}
        DialogFrame { id, title: attachment.name.clone(), on_close,
            div { class: "ui-conversation cv-preview-image",
                if unavailable {
                    p { class: "cv-muted", "File unavailable" }
                } else if let Some(src) = attachment.image_src {
                    img { src: src.clone(), alt: attachment.name,
                        onerror: move |_| failed_src.set(Some(src.clone()))
                    }
                }
            }
        }
    }
}
