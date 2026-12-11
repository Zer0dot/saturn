//! Deterministic gallery-only state, never a runtime or persistence adapter.
use super::*;
use crate::ui::{ActionButton, ToggleField};
use dioxus::prelude::*;

#[derive(Default)]
pub struct ClipboardFixture {
    sequence: u64,
    pub feedback: Option<MessageCopyFeedback>,
}

impl ClipboardFixture {
    fn begin(&mut self, request: MessageCopyRequest) -> u64 {
        self.sequence = self.sequence.wrapping_add(1);
        self.feedback = Some(MessageCopyFeedback {
            request,
            phase: MessageCopyPhase::Copying,
        });
        self.sequence
    }

    fn finish(&mut self, sequence: u64, succeeded: bool) {
        if sequence == self.sequence {
            if let Some(feedback) = &mut self.feedback {
                feedback.phase = if succeeded {
                    MessageCopyPhase::Copied
                } else {
                    MessageCopyPhase::Failed
                };
            }
        }
    }
}

pub fn copy_fixture_message(mut state: Signal<ClipboardFixture>, request: MessageCopyRequest) {
    let sequence = state.write().begin(request.clone());
    #[cfg(target_arch = "wasm32")]
    {
        use wasm_bindgen::JsCast;
        let promise = web_sys::window().and_then(|window| {
            js_sys::Reflect::get(window.navigator().as_ref(), &"clipboard".into())
                .ok()?
                .dyn_into::<web_sys::Clipboard>()
                .ok()
                .map(|clipboard| clipboard.write_text(&request.text))
        });
        if let Some(promise) = promise {
            spawn(async move {
                let succeeded = wasm_bindgen_futures::JsFuture::from(promise).await.is_ok();
                if let Ok(mut state) = state.try_write() {
                    state.finish(sequence, succeeded);
                }
            });
        } else {
            state.write().finish(sequence, false);
        }
    }
    #[cfg(not(target_arch = "wasm32"))]
    state.write().finish(sequence, false);
}

#[derive(Clone, PartialEq)]
pub struct ConversationFixture {
    pub conversation: ConversationDisplay,
    pub composer: ComposerDisplay,
    scenario: String,
    output: String,
    fail_send: bool,
    fail_edit: bool,
    fail_answer: bool,
    next_id: usize,
    attachment_preview: Option<AttachmentDisplay>,
}

fn human(id: &str, text: &str) -> HumanMessage {
    HumanMessage {
        id: id.into(),
        sender_id: "viewer".into(),
        sender_name: "You".into(),
        text: text.into(),
        attachments: vec![],
        edit: None,
        can_edit: true,
    }
}

fn ask(answer: Option<&str>) -> ActivityEvent {
    ActivityEvent {
        tool_call_id: None,
        id: "ask-1".into(),
        arrival_label: "Atlas asked Juniper a question".into(),
        detail: ActivityDetail::Ask(AgentAsk {
            failure: None,
            open_id: None,
            continue_id: None,
            asker: "Atlas".into(),
            respondent: "Juniper".into(),
            question: "Which checks should we run before the handoff?".into(),
            answer: answer.map(str::to_owned),
            delivery: AskDelivery::Snapshot,
            presentation: if answer.is_some() {
                AskPresentation::ContextAnswer
            } else {
                AskPresentation::ContextQuestion
            },
        }),
    }
}

fn request() -> HumanRequest {
    HumanRequest {
        id: "request-1".into(),
        agent_name: "Atlas".into(),
        eligible: true,
        content: RequestContent::Questions(vec![
            QuestionDisplay {
                prompt: "Which layout should I use?".into(),
                options: vec!["Compact".into(), "Comfortable".into()],
                draft: String::new(),
                withheld: Vec::new(),
            },
            QuestionDisplay {
                prompt: "Anything else to keep in mind?".into(),
                options: vec![],
                draft: String::new(),
                withheld: Vec::new(),
            },
        ]),
        state: RequestState::Pending,
    }
}

fn upload(id: &str, name: &str, state: AttachmentState) -> AttachmentDisplay {
    AttachmentDisplay {
        id: id.into(),
        name: name.into(),
        detail: "Local fixture · 24 KB".into(),
        state,
        image_src: None,
    }
}

impl ConversationFixture {
    pub fn new(scenario: &str) -> Self {
        let entries = vec![
            TranscriptEntry::Human(human("message-1", "Compare the two layouts and give me a recommendation.")),
            TranscriptEntry::Activity(ActivityBlock { id: "activity-1".into(), events: vec![
                ActivityEvent { tool_call_id: None, id: "tool-1".into(), arrival_label: "Read layout notes".into(), detail: ActivityDetail::Tool { name: "read_file".into(), status: "Complete".into(), detail: "Two layout fixtures inspected.".into() } },
                ask(None),
                ActivityEvent { tool_call_id: None, id: "system-1".into(), arrival_label: "Instructions updated".into(), detail: ActivityDetail::System { origin: "Configuration".into(), detail: "Canvas instructions were applied.".into() } },
                ActivityEvent { tool_call_id: None, id: "scout-1".into(), arrival_label: "Attached accessibility review".into(), detail: ActivityDetail::System { origin: "Skill Scout".into(), detail: "Attached accessibility review.".into() } },
            ] }),
            TranscriptEntry::Assistant { id: "assistant-1".into(), text: "The compact layout is a better starting point. It keeps the conversation in focus while leaving room for the controls you use most.\n\nI’ll check the narrow-window behavior before the handoff.".into(), attachments: vec![], streaming: false },
            TranscriptEntry::Activity(ActivityBlock { id: "activity-2".into(), events: vec![ActivityEvent {
                tool_call_id: None,
                id: "answer-1".into(), arrival_label: "Juniper answered Atlas".into(), detail: ask(Some("Run the keyboard path, narrow viewport, reduced-motion check and long-content cases.")).detail,
            }] }),
        ];
        let mut fixture = Self {
            conversation: ConversationDisplay {
                older_cursor: None,
                working: false,
                compacting: None,
                id: "conversation-fixture-history".into(),
                agent_name: "Atlas".into(),
                viewer_id: "viewer".into(),
                entries,
                recorded_dates: Default::default(),
                queue: vec![
                    QueuedMessage {
                        can_delete: false,
                        message: human("queued-1", "Please include a narrow-window screenshot."),
                        state: QueueState::Queued,
                        can_send_now: true,
                    },
                    QueuedMessage {
                        can_delete: false,
                        message: human("queued-2", "Keep the existing shortcuts."),
                        state: QueueState::Queued,
                        can_send_now: true,
                    },
                ],
                history: HistoryState::Ready {
                    has_older: true,
                    loading_older: false,
                },
                reconnecting: false,
                scroll: ScrollState::Following,
            },
            composer: ComposerDisplay {
                height_owner: "fixture".into(),
                manual_height: None,
                id: "conversation-fixture-composer".into(),
                text: String::new(),
                attachments: vec![],
                phase: ComposerPhase::Ready,
                sync: DraftSync::Synced,
                agent_working: true,
                priority: true,
                readonly: false,
            },
            scenario: scenario.into(),
            output: "Local fixture · no runtime requests or saved data".into(),
            fail_send: false,
            fail_edit: false,
            fail_answer: false,
            next_id: 10,
            attachment_preview: None,
        };
        match scenario {
            "Requests" => {
                fixture.conversation.queue.clear();
                fixture
                    .conversation
                    .entries
                    .push(TranscriptEntry::Request(request()));
                fixture
                    .conversation
                    .entries
                    .push(TranscriptEntry::Request(HumanRequest {
                        id: "credential-1".into(),
                        agent_name: "Atlas".into(),
                        eligible: true,
                        content: RequestContent::Protected {
                            label: "Connect the issue tracker".into(),
                        },
                        state: RequestState::Pending,
                    }));
            }
            "Uploads" => {
                fixture.composer.text = "Use these notes.".into();
                fixture.composer.attachments = vec![
                    upload(
                        "upload-1",
                        "layout-notes.txt",
                        AttachmentState::Uploading { percent: Some(46) },
                    ),
                    AttachmentDisplay {
                        image_src: Some(asset!("/assets/favicon.svg").to_string()),
                        ..upload("upload-2", "fixture-image.svg", AttachmentState::Ready)
                    },
                ];
                fixture.composer.sync = DraftSync::LocalUploads;
            }
            "Reading / reconnect" => {
                fixture.conversation.scroll = ScrollState::Reading { unseen: 3 };
                fixture.conversation.reconnecting = true;
                fixture.composer.text = "Keep this draft while reconnecting.".into();
                fixture.composer.sync = DraftSync::Failed("Sync unavailable.".into());
            }
            "Failures" => {
                fixture.fail_send = true;
                fixture.fail_edit = true;
                fixture.fail_answer = true;
                fixture.composer.text = "This send will fail in the fixture.".into();
                fixture
                    .conversation
                    .entries
                    .push(TranscriptEntry::Request(request()));
                fixture
                    .conversation
                    .entries
                    .push(TranscriptEntry::FailedSend {
                        id: "failed-1".into(),
                        text: "A failed submission".into(),
                        error: "Message was not confirmed. Connection closed.".into(),
                    });
            }
            "Claimed / other sender" => {
                fixture.conversation.queue[0].state = QueueState::Claimed;
                fixture.conversation.queue[1].message.sender_id = "someone-else".into();
                fixture.conversation.queue[1].message.sender_name = "Alex".into();
            }
            "Empty" => {
                fixture.conversation.entries.clear();
                fixture.conversation.queue.clear();
                fixture.composer.agent_working = false;
                fixture.conversation.history = HistoryState::Ready {
                    has_older: false,
                    loading_older: false,
                };
            }
            "Loading" => {
                fixture.conversation.entries.clear();
                fixture.conversation.queue.clear();
                fixture.conversation.history = HistoryState::Loading;
            }
            "History error" => {
                fixture.conversation.entries.clear();
                fixture.conversation.queue.clear();
                fixture.conversation.history =
                    HistoryState::Failed("History could not be loaded.".into());
            }
            "Long content" => {
                fixture
                    .conversation
                    .entries
                    .push(TranscriptEntry::Assistant {
                        id: "long-1".into(),
                        text: format!(
                            "{}\n\n{}",
                            "Long content remains readable without widening the chat. ".repeat(30),
                            "unbroken_path_".repeat(35)
                        ),
                        attachments: vec![],
                        streaming: true,
                    });
                fixture
                    .conversation
                    .entries
                    .push(TranscriptEntry::Human(HumanMessage {
                        attachments: vec![upload(
                            "unavailable-1",
                            "archived-notes.txt",
                            AttachmentState::Unavailable,
                        )],
                        ..human(
                            "message-2",
                            "Inspect the retained file when it is available.",
                        )
                    }));
            }
            _ => {}
        }
        fixture
    }

    pub fn set_submission_failure(&mut self, failed: bool) {
        self.fail_send = failed;
    }

    pub fn select_attachments(&mut self, selection: AttachmentSelection) {
        let names = selected_names(selection);
        if !names.is_empty() {
            for name in names {
                let id = self.id("upload");
                self.composer.attachments.push(upload(
                    &id,
                    &name,
                    AttachmentState::Uploading { percent: Some(20) },
                ));
            }
            self.composer.sync = DraftSync::LocalUploads;
        }
    }

    fn id(&mut self, prefix: &str) -> String {
        self.next_id += 1;
        format!("{prefix}-{}", self.next_id)
    }

    fn message_mut(&mut self, id: &str) -> Option<(&mut HumanMessage, EditMode)> {
        for entry in &mut self.conversation.entries {
            if let TranscriptEntry::Human(message) = entry {
                if message.id == id {
                    return Some((message, EditMode::RewindRerun));
                }
            }
        }
        self.conversation
            .queue
            .iter_mut()
            .find(|queued| queued.message.id == id && queued.state == QueueState::Queued)
            .map(|queued| (&mut queued.message, EditMode::Queued))
    }

    fn request_mut(&mut self, id: &str) -> Option<&mut HumanRequest> {
        self.conversation
            .entries
            .iter_mut()
            .find_map(|entry| match entry {
                TranscriptEntry::Request(request) if request.id == id => Some(request),
                _ => None,
            })
    }

    pub fn conversation_intent(&mut self, intent: ConversationIntent) {
        self.output = format!("Fixture intent: {intent:?}");
        match intent {
            ConversationIntent::BeginEdit(id) => {
                if let Some((message, _)) = self.message_mut(&id) {
                    if message.editable_by("viewer") { message.edit = Some(InlineEdit { draft: message.text.clone(), state: EditState::Ready, sync: DraftSync::Synced }); }
                }
            }
            ConversationIntent::EditDraft { message_id, text } => {
                if let Some((message, _)) = self.message_mut(&message_id) {
                    if let Some(edit) = &mut message.edit { edit.draft = text; edit.state = EditState::Ready; }
                }
            }
            ConversationIntent::CancelEdit(id) => {
                if let Some((message, _)) = self.message_mut(&id) { message.edit = None; }
            }
            ConversationIntent::SaveEdit { message_id, text, mode } => {
                let failed = self.fail_edit;
                if let Some((message, actual_mode)) = self.message_mut(&message_id) {
                    if !message.editable_by("viewer") || actual_mode != mode || text == message.text { return; }
                    if failed {
                        if let Some(edit) = &mut message.edit {
                            edit.state = if mode == EditMode::RewindRerun { EditState::RewoundRerunFailed("Model unavailable.".into()) } else { EditState::Failed("Queue update failed.".into()) };
                        }
                    } else { message.text = text; message.edit = None; }
                } else { return; }
                if mode == EditMode::RewindRerun {
                    if let Some(index) = self.conversation.entries.iter().position(|entry| entry.id() == message_id) {
                        self.conversation.entries.truncate(index + 1);
                    }
                    if !failed {
                        let id = self.id("rerun");
                        self.conversation.entries.push(TranscriptEntry::Assistant { id, text: "Fixture rerun from the edited message.".into(), attachments: vec![], streaming: false });
                    }
                }
            }
            ConversationIntent::RemoveQueued(id) => self.conversation.queue.retain(|queued| !(queued.message.id == id && queued.message.sender_id == "viewer" && queued.state == QueueState::Queued)),
            ConversationIntent::SendNow(id) => {
                if let Some(index) = self.conversation.queue.iter().position(|queued| queued.message.id == id && queued.state == QueueState::Queued && queued.can_send_now && queued.message.sender_id == "viewer") {
                    let queued = self.conversation.queue.remove(index);
                    self.conversation.entries.push(TranscriptEntry::Human(queued.message));
                }
            }
            ConversationIntent::DismissFailedSend(id) => self.conversation.entries.retain(|entry| !matches!(entry, TranscriptEntry::FailedSend { id: entry_id, .. } if *entry_id == id)),
            ConversationIntent::JumpLatest => self.conversation.scroll = ScrollState::Following,
            ConversationIntent::ReadingPositionChanged { conversation_id, following } => {
                if self.conversation.id == conversation_id {
                    self.conversation.scroll = if following { ScrollState::Following }
                        else if let ScrollState::Reading { unseen } = self.conversation.scroll { ScrollState::Reading { unseen } }
                        else { ScrollState::Reading { unseen: 0 } };
                }
            }
            ConversationIntent::LoadOlder | ConversationIntent::LoadOlderAsks => {
                let id = self.id("older");
                self.conversation.entries.insert(0, TranscriptEntry::Assistant { id, text: "An older retained message.".into(), attachments: vec![], streaming: false });
                self.conversation.history = HistoryState::Ready { has_older: false, loading_older: false };
            }
            ConversationIntent::RetryHistory => { self.conversation.history = HistoryState::Ready { has_older: false, loading_older: false }; }
            ConversationIntent::AnswerDraft { request_id, question, text } => {
                if let Some(request) = self.request_mut(&request_id) {
                    if request.eligible && matches!(request.state, RequestState::Pending | RequestState::Failed(_)) {
                        if let RequestContent::Questions(questions) = &mut request.content {
                            if let Some(question) = questions.get_mut(question) { question.draft = text; }
                        }
                    }
                }
            }
            action @ (ConversationIntent::MinimizeRequest(_) | ConversationIntent::RestoreRequest(_)) => {
                let (id, minimize) = match action {
                    ConversationIntent::MinimizeRequest(id) => (id, true),
                    ConversationIntent::RestoreRequest(id) => (id, false),
                    _ => unreachable!(),
                };
                if let Some(request) = self.request_mut(&id) {
                    if request.eligible && matches!(request.content, RequestContent::Questions(_))
                        && matches!(request.state, RequestState::Pending | RequestState::Failed(_) | RequestState::Minimized)
                    {
                        request.state = if minimize { RequestState::Minimized } else { RequestState::Pending };
                    }
                }
            }
            ConversationIntent::DeclineRequest(id) => {
                self.conversation.entries.retain(|entry| !matches!(entry, TranscriptEntry::Request(request)
                    if request.id == id && request.eligible
                    && matches!(request.state, RequestState::Pending | RequestState::Failed(_) | RequestState::Minimized)));
                self.output = "Refusal preview · no runtime callback was submitted".into();
            }
            ConversationIntent::SubmitAnswer(id) => {
                let fail = self.fail_answer;
                if let Some(request) = self.request_mut(&id) {
                    if !request.can_submit() { return; }
                    if let RequestContent::Questions(questions) = &request.content {
                        if questions.iter().any(|question| question.draft.trim().is_empty()) { return; }
                        request.state = if fail { RequestState::Failed("Answer not accepted. Draft kept.".into()) }
                            else { RequestState::Resolved { answered_by: "You".into(), answers: questions.iter().map(|question| question.draft.clone()).collect() } };
                    }
                }
            }
            ConversationIntent::DecideToolApproval { .. } => {},
            ConversationIntent::OpenProtectedRequest(_) => self.output = "Protected flow placeholder · no credential is collected or stored in this preview".into(),
            ConversationIntent::PreviewAttachment(id) => {
                self.attachment_preview = self.conversation.entries.iter().find_map(|entry| match entry {
                    TranscriptEntry::Human(message) => message.attachments.iter().find(|file| file.id == id).cloned(), _ => None,
                });
            }
            ConversationIntent::ClearQueue => self.conversation.queue.clear(),
            ConversationIntent::ForkFrom(id) => self.output = format!("Fork intent for {id} · local fixture"),
            ConversationIntent::OpenAsk(id) => self.output = format!("Open retained Ask {id}"),
            ConversationIntent::ContinueAsk(id) => self.output = format!("Continue intent for {id} · local fixture; no agent created"),
            ConversationIntent::ContinueAskHere(_)
            | ConversationIntent::ToggleAsk(_)
            | ConversationIntent::AskFollowupDraft { .. }
            | ConversationIntent::SubmitAskFollowup(_)
            | ConversationIntent::RefreshAsk(_)
            | ConversationIntent::OpenAskPromotion(_)
            | ConversationIntent::NewAsk => self.output = "Side Ask intent · local fixture".into(),
            ConversationIntent::DownloadAttachment(id) => self.output = format!("Download intent for {id} · local fixture; no download request"),
        }
    }

    fn resolve_elsewhere(&mut self) {
        if let Some(request) = self.request_mut("request-1") {
            if !matches!(request.state, RequestState::Resolved { .. }) {
                request.state = RequestState::Resolved {
                    answered_by: "Alex".into(),
                    answers: vec!["Comfortable".into(), "Keep the shortcuts.".into()],
                };
            }
        }
    }

    pub fn composer_intent(&mut self, intent: ComposerIntent) {
        self.output = format!("Fixture intent: {intent:?}");
        match intent {
            ComposerIntent::SetHeight(height) => self.composer.manual_height = height,
            ComposerIntent::DraftChanged(text) => self.composer.text = text,
            ComposerIntent::SetPriority(priority) => self.composer.priority = priority,
            ComposerIntent::Submit if self.composer.can_submit() => {
                if self
                    .composer
                    .attachments
                    .iter()
                    .any(|file| file.state != AttachmentState::Ready)
                {
                    self.composer.phase = ComposerPhase::WaitingUploads;
                } else {
                    self.submit();
                }
            }
            ComposerIntent::CancelUploadWait => self.composer.phase = ComposerPhase::Ready,
            ComposerIntent::RetryUpload(id) => {
                if let Some(file) = self
                    .composer
                    .attachments
                    .iter_mut()
                    .find(|file| file.id == id)
                {
                    file.state = AttachmentState::Uploading { percent: Some(10) };
                }
            }
            ComposerIntent::RemoveAttachment(id) => {
                self.composer.attachments.retain(|file| file.id != id);
                self.submit_waiting_if_ready();
            }
            ComposerIntent::PreviewAttachment(id) => {
                self.attachment_preview = self
                    .composer
                    .attachments
                    .iter()
                    .find(|file| file.id == id)
                    .cloned();
            }
            _ => {}
        }
    }

    pub fn submit_waiting_if_ready(&mut self) {
        if self.composer.text.trim().is_empty() && self.composer.attachments.is_empty() {
            self.composer.phase = ComposerPhase::Ready;
            return;
        }
        if self.composer.phase == ComposerPhase::WaitingUploads
            && self
                .composer
                .attachments
                .iter()
                .all(|file| file.state == AttachmentState::Ready)
        {
            self.submit();
        }
    }

    fn submit(&mut self) {
        let id = self.id("sent");
        let text = std::mem::take(&mut self.composer.text);
        let attachments = std::mem::take(&mut self.composer.attachments);
        self.composer.phase = ComposerPhase::Ready;
        self.composer.sync = DraftSync::Synced;
        if self.fail_send {
            self.conversation.entries.push(TranscriptEntry::FailedSend {
                id,
                text,
                error: "Submission was not confirmed. Connection closed.".into(),
            });
        } else {
            let message = HumanMessage {
                attachments,
                ..human(&id, &text)
            };
            if self.composer.agent_working {
                self.conversation.queue.push(QueuedMessage {
                    can_delete: false,
                    message,
                    state: QueueState::Queued,
                    can_send_now: true,
                });
            } else {
                self.conversation
                    .entries
                    .push(TranscriptEntry::Human(message));
            }
        }
    }

    fn append_activity(&mut self, answer: bool) {
        let id = self.id("event");
        let mut event = if answer {
            ActivityEvent {
                tool_call_id: None,
                id,
                arrival_label: "Juniper answered Atlas".into(),
                detail: ask(Some("All four checks passed in the fixture.")).detail,
            }
        } else {
            ActivityEvent {
                tool_call_id: None,
                id,
                arrival_label: "Compacted context".into(),
                detail: ActivityDetail::System {
                    origin: "Runtime".into(),
                    detail: "Context compacted.".into(),
                },
            }
        };
        if answer && self.conversation.agent_name == "Juniper" {
            if let ActivityDetail::Ask(ask) = &mut event.detail {
                ask.presentation = AskPresentation::SeparateAnswer;
            }
        }
        if let Some(TranscriptEntry::Activity(block)) = self.conversation.entries.last_mut() {
            block.events.push(event);
        } else {
            let id = self.id("activity");
            self.conversation
                .entries
                .push(TranscriptEntry::Activity(ActivityBlock {
                    id,
                    events: vec![event],
                }));
        }
    }
}

/// Gallery picker: `(binding, effort)` where effort `""` is Default.
pub fn model_picker_fixture(binding: &str, effort: &str) -> ModelPickerDisplay {
    let row = |value: &str, title: &str, detail: Option<&str>, selected: bool| ModelPickerRow {
        value: value.into(),
        title: title.into(),
        detail: detail.map(String::from),
        selected,
    };
    let tiers = [
        ("cheap", "Fast", "flash-lite"),
        ("normal", "Normal", "gemini-4-neon"),
        ("powerful", "Powerful", "opus-9"),
    ];
    let label = tiers
        .iter()
        .find(|(value, _, _)| *value == binding)
        .map_or_else(
            || binding.to_string(),
            |(_, title, model)| format!("{title} · {model}"),
        );
    let mut efforts: Vec<_> = [("low", "Low"), ("medium", "Medium"), ("high", "High")]
        .iter()
        .map(|(value, title)| row(value, title, None, effort == *value))
        .collect();
    efforts.push(row("", "Default", None, effort.is_empty()));
    let models = |names: &[&str]| {
        names
            .iter()
            .map(|id| row(id, id, None, binding == *id))
            .collect()
    };
    ModelPickerDisplay {
        id: "conversation-fixture-model-picker".into(),
        label,
        effort: Some(
            efforts
                .iter()
                .find(|row| row.selected)
                .map_or("Default".into(), |row| row.title.clone()),
        ),
        tiers: tiers
            .iter()
            .map(|(value, title, model)| row(value, title, Some(model), binding == *value))
            .collect(),
        efforts,
        groups: vec![
            ModelPickerGroup {
                name: "Google".into(),
                models: models(&["gemini-4-neon", "flash-lite"]),
            },
            ModelPickerGroup {
                name: "Anthropic".into(),
                models: models(&["opus-9"]),
            },
            ModelPickerGroup {
                name: "OpenRouter".into(),
                models: models(&[
                    "thinkingmachines/inkling-2-mini-preview-0925",
                    "google/gemini-4-neon — Chat (experimental long context)",
                    "qwen/qwen-4",
                ]),
            },
        ],
        disabled: false,
    }
}
pub fn selected_names(selection: AttachmentSelection) -> Vec<String> {
    match selection {
        AttachmentSelection::Files { files, .. } => files.iter().map(|file| file.name()).collect(),
        AttachmentSelection::Paste(event) => {
            #[cfg(target_arch = "wasm32")]
            if let Some(files) = event
                .downcast::<web_sys::ClipboardEvent>()
                .and_then(|event| event.clipboard_data())
                .and_then(|data| data.files())
            {
                if files.length() > 0 {
                    event.prevent_default();
                    return (0..files.length())
                        .filter_map(|index| files.get(index))
                        .map(|file| file.name())
                        .collect();
                }
            }
            #[cfg(not(target_arch = "wasm32"))]
            let _ = event;
            vec![]
        }
    }
}

#[component]
pub fn ConversationPreview() -> Element {
    let mut fixture = use_signal(|| ConversationFixture::new("Working"));
    let clipboard = use_signal(ClipboardFixture::default);
    let mut picked = use_signal(|| ("normal".to_string(), String::new()));
    rsx! {
        document::Stylesheet { href: asset!("/assets/ui-conversation.css") }
        div { class: "ui-conversation cv-preview",
            h2 { "Conversation playground" }
            div { class: "cv-fixture-controls", aria_label: "Conversation fixture controls",
                div { class: "cv-fixture-field",
                    label { r#for: "conversation-fixture-scenario", "Scenario" }
                    select { id: "conversation-fixture-scenario", class: "ui-select", value: fixture.read().scenario.clone(), onchange: move |event| fixture.set(ConversationFixture::new(&event.value())),
                        for name in ["Working", "Requests", "Uploads", "Reading / reconnect", "Failures", "Claimed / other sender", "Empty", "Loading", "History error", "Long content"] {
                            option { value: name, "{name}" }
                        }
                    }
                }
                div { class: "cv-fixture-field",
                    label { r#for: "conversation-fixture-ask-agent", "Inspect Ask from" }
                    select { id: "conversation-fixture-ask-agent", class: "ui-select", value: fixture.read().conversation.agent_name.clone(), onchange: move |event| {
                        if event.value() == "Juniper" {
                            let mut fixture = fixture.write();
                            fixture.conversation.agent_name = "Juniper".into();
                            fixture.conversation.id = "conversation-fixture-juniper-history".into();
                            let mut event = ask(Some("Run the keyboard path, narrow viewport, reduced-motion check and long-content cases."));
                            if let ActivityDetail::Ask(ask) = &mut event.detail {
                                ask.presentation = AskPresentation::SeparateQuestion { answer_follows: false };
                            }
                            fixture.conversation.entries = vec![TranscriptEntry::Activity(ActivityBlock {
                                id: "juniper-ask-trace".into(), events: vec![event],
                            })];
                            fixture.conversation.queue.clear();
                        } else {
                            let scenario = fixture.read().scenario.clone();
                            fixture.set(ConversationFixture::new(&scenario));
                        }
                    },
                        option { value: "Atlas", "Atlas" } option { value: "Juniper", "Juniper" }
                    }
                }
                ActionButton { label: "Append activity", onclick: move |_| fixture.write().append_activity(false) }
                ActionButton { label: "Append Ask answer", onclick: move |_| fixture.write().append_activity(true) }
                ActionButton { label: "Append message", onclick: move |_| {
                    let mut fixture = fixture.write();
                    let id = fixture.id("assistant");
                    fixture.conversation.entries.push(TranscriptEntry::Assistant { id, text: "An intervening assistant message.".into(), attachments: vec![], streaming: false });
                    if let ScrollState::Reading { unseen } = &mut fixture.conversation.scroll { *unseen += 1; }
                } }
                ActionButton { label: "Read older", onclick: move |_| fixture.write().conversation.scroll = ScrollState::Reading { unseen: 0 } }
                ActionButton { label: "Complete uploads", onclick: move |_| {
                    let mut fixture = fixture.write();
                    for file in &mut fixture.composer.attachments { file.state = AttachmentState::Ready; }
                    fixture.submit_waiting_if_ready();
                } }
                ActionButton { label: "Fail upload", onclick: move |_| {
                    if let Some(file) = fixture.write().composer.attachments.first_mut() { file.state = AttachmentState::Failed("Upload interrupted.".into()); }
                } }
                ActionButton { label: "Resolve elsewhere", onclick: move |_| fixture.write().resolve_elsewhere() }
            }
            div { class: "cv-fixture-controls",
                ToggleField { id: "conversation-fixture-busy", label: "Agent working", checked: fixture.read().composer.agent_working,
                    onchange: move |value| fixture.write().composer.agent_working = value }
                ToggleField { id: "conversation-fixture-compacting", label: "Compacting", checked: fixture.read().conversation.compacting.is_some(),
                    onchange: move |value: bool| fixture.write().conversation.compacting = value.then_some(CompactingInfo { token_count: Some(143_263) }) }
                ToggleField { id: "conversation-fixture-send-failure", label: "Fail submission", checked: fixture.read().fail_send,
                    onchange: move |value| fixture.write().fail_send = value }
                ToggleField { id: "conversation-fixture-edit-failure", label: "Fail rerun", checked: fixture.read().fail_edit,
                    onchange: move |value| fixture.write().fail_edit = value }
                ToggleField { id: "conversation-fixture-answer-failure", label: "Fail answer", checked: fixture.read().fail_answer,
                    onchange: move |value| fixture.write().fail_answer = value }
            }
            Conversation { display: fixture.read().conversation.clone(), composer_focus_id: Some(format!("{}-text", fixture.read().composer.id)), on_intent: move |intent| fixture.write().conversation_intent(intent),
                copy_feedback: clipboard.read().feedback.clone(), on_copy: move |request| copy_fixture_message(clipboard, request) }
            Composer { display: fixture.read().composer.clone(), on_intent: move |intent| fixture.write().composer_intent(intent),
                request_tab: Some(rsx! { MinimizedRequestTab { conversation_id: fixture.read().conversation.id.clone(),
                    requests: fixture.read().conversation.minimized_requests(), on_intent: move |intent| fixture.write().conversation_intent(intent) } }),
                on_attachments: move |selection| fixture.write().select_attachments(selection)
            }
            ModelPicker { display: model_picker_fixture(&picked.read().0, &picked.read().1), on_intent: move |intent| {
                let mut picked = picked.write();
                match intent {
                    ModelPickerIntent::Tier(value) | ModelPickerIntent::Model(value) => picked.0 = value,
                    ModelPickerIntent::Effort(value) => picked.1 = value,
                }
            } }
            if let Some(attachment) = fixture.read().attachment_preview.clone() {
                AttachmentPreview { id: "conversation-fixture-image-preview", attachment,
                    on_close: move |_| fixture.write().attachment_preview = None }
            }
            output { class: "cv-fixture-output", aria_label: "Conversation fixture output", "{fixture.read().output}" }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gallery_activity_display_ids_do_not_invent_canonical_tool_calls() {
        let fixture = ConversationFixture::new("Working");
        let events: Vec<_> = fixture
            .conversation
            .entries
            .iter()
            .filter_map(|entry| match entry {
                TranscriptEntry::Activity(block) => Some(block.events.iter()),
                _ => None,
            })
            .flatten()
            .collect();
        for display_id in ["tool-1", "system-1", "scout-1", "answer-1"] {
            let event = events.iter().find(|event| event.id == display_id).unwrap();
            assert_eq!(event.tool_call_id, None);
        }
    }

    #[test]
    fn opening_and_cancelling_edit_preserves_history_and_unrelated_queue() {
        let mut fixture = ConversationFixture::new("Working");
        let original = fixture.conversation.clone();
        fixture.conversation_intent(ConversationIntent::BeginEdit("message-1".into()));
        assert_eq!(fixture.conversation.entries.len(), original.entries.len());
        fixture.conversation_intent(ConversationIntent::CancelEdit("message-1".into()));
        assert!(fixture.conversation == original);
    }

    #[test]
    fn rewind_and_failed_rerun_preserve_queue_and_edit_draft() {
        let mut fixture = ConversationFixture::new("Failures");
        let queue = fixture.conversation.queue.clone();
        fixture.conversation_intent(ConversationIntent::BeginEdit("message-1".into()));
        fixture.conversation_intent(ConversationIntent::EditDraft {
            message_id: "message-1".into(),
            text: "Revised".into(),
        });
        fixture.conversation_intent(ConversationIntent::SaveEdit {
            message_id: "message-1".into(),
            text: "Revised".into(),
            mode: EditMode::RewindRerun,
        });
        assert!(fixture.conversation.queue == queue);
        assert_eq!(fixture.conversation.entries.len(), 1);
        let TranscriptEntry::Human(message) = &fixture.conversation.entries[0] else {
            panic!()
        };
        assert_eq!(message.edit.as_ref().unwrap().draft, "Revised");
        assert!(matches!(
            message.edit.as_ref().unwrap().state,
            EditState::RewoundRerunFailed(_)
        ));
    }

    #[test]
    fn upload_wait_holds_on_failure_then_submits_once_all_files_ready() {
        let mut fixture = ConversationFixture::new("Uploads");
        let queued = fixture.conversation.queue.len();
        fixture.composer_intent(ComposerIntent::Submit);
        assert!(fixture.composer.phase == ComposerPhase::WaitingUploads);
        fixture.composer.attachments[0].state = AttachmentState::Failed("offline".into());
        fixture.submit_waiting_if_ready();
        assert_eq!(fixture.conversation.queue.len(), queued);
        for file in &mut fixture.composer.attachments {
            file.state = AttachmentState::Ready;
        }
        fixture.submit_waiting_if_ready();
        fixture.submit_waiting_if_ready();
        assert_eq!(fixture.conversation.queue.len(), queued + 1);
        assert!(fixture.composer.text.is_empty());
    }

    #[test]
    fn cancel_upload_wait_keeps_draft_and_never_submits_on_completion() {
        let mut fixture = ConversationFixture::new("Uploads");
        fixture.composer_intent(ComposerIntent::Submit);
        fixture.composer_intent(ComposerIntent::CancelUploadWait);
        let queue = fixture.conversation.queue.len();
        for file in &mut fixture.composer.attachments {
            file.state = AttachmentState::Ready;
        }
        fixture.submit_waiting_if_ready();
        assert_eq!(fixture.conversation.queue.len(), queue);
        assert_eq!(fixture.composer.text, "Use these notes.");
    }

    #[test]
    fn activities_join_only_latest_block_after_content_they_append() {
        let mut fixture = ConversationFixture::new("Working");
        let count = fixture.conversation.entries.len();
        fixture.append_activity(true);
        assert_eq!(fixture.conversation.entries.len(), count);
        fixture
            .conversation
            .entries
            .push(TranscriptEntry::Assistant {
                id: "intervening".into(),
                text: "Content".into(),
                attachments: vec![],
                streaming: false,
            });
        fixture.append_activity(true);
        assert_eq!(fixture.conversation.entries.len(), count + 2);
        assert_eq!(fixture.conversation.entries[count].id(), "intervening");
    }

    #[test]
    fn ordinary_request_preview_restores_draft_without_simulating_an_answer() {
        let mut fixture = ConversationFixture::new("Failures");
        fixture.conversation_intent(ConversationIntent::AnswerDraft {
            request_id: "request-1".into(),
            question: 0,
            text: "Kept draft".into(),
        });
        fixture.conversation_intent(ConversationIntent::MinimizeRequest("request-1".into()));
        assert!(fixture.request_mut("request-1").unwrap().state == RequestState::Minimized);
        fixture.conversation_intent(ConversationIntent::RestoreRequest("request-1".into()));
        let request = fixture.request_mut("request-1").unwrap();
        assert!(request.state == RequestState::Pending);
        assert!(
            matches!(&request.content, RequestContent::Questions(questions) if questions[0].draft == "Kept draft")
        );
        fixture.conversation_intent(ConversationIntent::DeclineRequest("request-1".into()));
        assert!(fixture.request_mut("request-1").is_none());
        assert!(fixture.output.contains("no runtime callback"));
    }

    #[test]
    fn resolved_shared_request_cannot_be_answered_again_and_failure_keeps_draft() {
        let mut fixture = ConversationFixture::new("Failures");
        for question in 0..2 {
            fixture.conversation_intent(ConversationIntent::AnswerDraft {
                request_id: "request-1".into(),
                question,
                text: "My answer".into(),
            });
        }
        fixture.conversation_intent(ConversationIntent::SubmitAnswer("request-1".into()));
        let request = fixture.request_mut("request-1").unwrap();
        assert!(matches!(request.state, RequestState::Failed(_)));
        let RequestContent::Questions(questions) = &request.content else {
            panic!()
        };
        assert_eq!(questions[0].draft, "My answer");
        request.state = RequestState::Resolved {
            answered_by: "Alex".into(),
            answers: vec!["Accepted".into()],
        };
        fixture.conversation_intent(ConversationIntent::SubmitAnswer("request-1".into()));
        assert!(
            matches!(&fixture.request_mut("request-1").unwrap().state, RequestState::Resolved { answered_by, .. } if answered_by == "Alex")
        );
    }
    #[test]
    fn removing_last_attachment_does_not_submit_an_empty_message() {
        let mut fixture = ConversationFixture::new("Uploads");
        fixture.composer.text.clear();
        fixture.composer_intent(ComposerIntent::Submit);
        let count = fixture.conversation.queue.len();
        fixture.composer_intent(ComposerIntent::RemoveAttachment("upload-2".into()));
        fixture.composer_intent(ComposerIntent::RemoveAttachment("upload-1".into()));
        assert_eq!(fixture.conversation.queue.len(), count);
        assert!(fixture.composer.phase == ComposerPhase::Ready);
    }

    #[test]
    fn claimed_and_other_sender_queued_messages_ignore_mutation_intents() {
        let mut fixture = ConversationFixture::new("Claimed / other sender");
        let before = fixture.conversation.queue.clone();
        for id in ["queued-1", "queued-2"] {
            fixture.conversation_intent(ConversationIntent::BeginEdit(id.into()));
            fixture.conversation_intent(ConversationIntent::RemoveQueued(id.into()));
            fixture.conversation_intent(ConversationIntent::SendNow(id.into()));
        }
        assert!(fixture.conversation.queue == before);
    }
    #[test]
    fn first_accepted_answer_is_not_replaced_by_a_later_fixture_resolution() {
        let mut fixture = ConversationFixture::new("Requests");
        for question in 0..2 {
            fixture.conversation_intent(ConversationIntent::AnswerDraft {
                request_id: "request-1".into(),
                question,
                text: "First accepted".into(),
            });
        }
        fixture.conversation_intent(ConversationIntent::SubmitAnswer("request-1".into()));
        fixture.resolve_elsewhere();
        assert!(
            matches!(&fixture.request_mut("request-1").unwrap().state, RequestState::Resolved { answered_by, .. } if answered_by == "You")
        );
    }
    #[test]
    fn clipboard_reports_failure_retry_and_ignores_an_older_completion() {
        let mut state = ClipboardFixture::default();
        let request = |conversation: &str, text: &str| MessageCopyRequest {
            conversation_id: conversation.into(),
            message_id: "message".into(),
            text: text.into(),
        };
        let first = state.begin(request("atlas", "one"));
        state.finish(first, false);
        assert_eq!(
            state.feedback.as_ref().unwrap().phase,
            MessageCopyPhase::Failed
        );
        let retry = state.begin(request("atlas", "one"));
        state.finish(retry, true);
        assert_eq!(
            state.feedback.as_ref().unwrap().phase,
            MessageCopyPhase::Copied
        );
        let old = state.begin(request("atlas", "one"));
        let current = state.begin(request("juniper", "two"));
        state.finish(old, true);
        assert_eq!(
            state.feedback.as_ref().unwrap().phase,
            MessageCopyPhase::Copying
        );
        assert_eq!(
            state.feedback.as_ref().unwrap().request.conversation_id,
            "juniper"
        );
        state.finish(current, true);
        assert_eq!(
            state.feedback.as_ref().unwrap().phase,
            MessageCopyPhase::Copied
        );
    }

    #[test]
    fn fixture_selects_have_labels_separate_from_option_text() {
        let mut dom = VirtualDom::new(ConversationPreview);
        dom.rebuild_in_place();
        let html = dioxus_ssr::render(&dom);
        assert!(html.contains("for=\"conversation-fixture-scenario\">Scenario</label>"));
        assert!(html.contains("id=\"conversation-fixture-scenario\""));
        assert!(html.contains("for=\"conversation-fixture-ask-agent\">Inspect Ask from</label>"));
        assert!(html.contains("id=\"conversation-fixture-ask-agent\""));
    }
}
