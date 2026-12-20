use dioxus::prelude::*;

#[derive(Clone, PartialEq)]
pub struct ConversationDisplay {
    pub older_cursor: Option<OlderCursor>,
    pub working: bool,
    /// Outranks `working` in the status row while history is being compacted.
    pub compacting: Option<CompactingInfo>,
    pub id: String,
    pub agent_name: String,
    pub viewer_id: String,
    pub entries: Vec<TranscriptEntry>,
    pub recorded_dates: std::collections::HashMap<String, RecordedMessageDate>,
    pub queue: Vec<QueuedMessage>,
    pub history: HistoryState,
    pub reconnecting: bool,
    pub scroll: ScrollState,
}

impl ConversationDisplay {
    pub fn minimized_requests(&self) -> Vec<MinimizedRequest> {
        self.entries
            .iter()
            .filter_map(|entry| match entry {
                TranscriptEntry::Request(request) => {
                    request
                        .minimized_question_count()
                        .map(|questions| MinimizedRequest {
                            id: request.id.clone(),
                            questions,
                        })
                }
                _ => None,
            })
            .collect()
    }
}

#[derive(Clone, PartialEq)]
pub struct MinimizedRequest {
    pub(super) id: String,
    pub(super) questions: usize,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CompactingInfo {
    pub token_count: Option<u64>,
}

impl CompactingInfo {
    /// Compact token count such as `143k`; `None` when the count is unknown.
    pub fn tokens_label(self) -> Option<String> {
        let count = self.token_count?;
        let tenths = (count + 50_000) / 100_000;
        Some(match count {
            0..1_000 => count.to_string(),
            1_000..999_500 => format!("{}k", (count + 500) / 1_000),
            _ if tenths % 10 == 0 => format!("{}M", tenths / 10),
            _ => format!("{}.{}M", tenths / 10, tenths % 10),
        })
    }
}

/// Canonical persisted history metadata; never inferred from optimistic or stream rows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecordedMessageDate {
    pub label: String,
    pub datetime: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OlderCursor {
    pub session: u64,
    pub revision: u64,
    pub generation: u64,
    pub before_seq: Option<i64>,
    pub offset: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OlderAsksDisplay {
    pub cursor: OlderCursor,
    pub boundary: Option<String>,
    pub has_older: bool,
    pub loading: bool,
    pub error: Option<String>,
}

impl OlderAsksDisplay {
    pub fn ready(&self) -> bool {
        self.has_older && !self.loading && self.error.is_none()
    }
}

#[derive(Clone, PartialEq)]
pub enum HistoryState {
    Loading,
    Ready {
        has_older: bool,
        loading_older: bool,
    },
    Failed(String),
}

#[derive(Clone, PartialEq)]
pub enum ScrollState {
    Following,
    Reading { unseen: usize },
}

#[derive(Clone, PartialEq)]
pub enum TranscriptEntry {
    Human(HumanMessage),
    LocalHuman {
        message: HumanMessage,
        unconfirmed: bool,
    },
    Assistant {
        id: String,
        text: String,
        streaming: bool,
        attachments: Vec<AttachmentDisplay>,
    },
    Activity(ActivityBlock),
    Scene {
        id: String,
        agent_id: String,
        scene: super::ScenePublication,
    },
    IntegrationEmbeds {
        id: String,
        integration_ids: Vec<String>,
    },
    Ask(AskExchangeDisplay),
    Request(HumanRequest),
    FailedSend {
        id: String,
        text: String,
        error: String,
    },
}

impl TranscriptEntry {
    pub fn id(&self) -> &str {
        match self {
            Self::Human(message) | Self::LocalHuman { message, .. } => &message.id,
            Self::Assistant { id, .. }
            | Self::Scene { id, .. }
            | Self::IntegrationEmbeds { id, .. }
            | Self::FailedSend { id, .. } => id,
            Self::Activity(block) => &block.id,
            Self::Ask(ask) => &ask.id,
            Self::Request(request) => &request.id,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct MessageCopyRequest {
    pub conversation_id: String,
    pub message_id: String,
    pub text: String,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum MessageCopyPhase {
    #[default]
    Ready,
    Copying,
    Copied,
    Failed,
}

#[derive(Clone, PartialEq)]
pub struct MessageCopyFeedback {
    pub request: MessageCopyRequest,
    pub phase: MessageCopyPhase,
}

#[derive(Clone, PartialEq)]
pub struct HumanMessage {
    pub id: String,
    pub sender_id: String,
    pub sender_name: String,
    pub text: String,
    pub attachments: Vec<AttachmentDisplay>,
    pub edit: Option<InlineEdit>,
    pub can_edit: bool,
}

#[derive(Clone, PartialEq)]
pub struct QueuedMessage {
    /// Operator-authorized non-human item deletion; independent of Clear all.
    pub can_delete: bool,
    pub message: HumanMessage,
    pub state: QueueState,
    pub can_send_now: bool,
}

#[derive(Clone, Copy, PartialEq)]
pub enum QueueState {
    Queued,
    Claimed,
    Pending,
    Checking,
    Unconfirmed,
}

impl QueueState {
    pub fn status(self) -> Option<&'static str> {
        match self {
            Self::Queued => None,
            Self::Claimed => Some("Processing"),
            Self::Pending => Some("Pending"),
            Self::Checking => Some("Checking history…"),
            Self::Unconfirmed => {
                Some("Delivery not confirmed. Check the conversation before retrying.")
            }
        }
    }
}

#[derive(Clone, PartialEq)]
pub struct InlineEdit {
    pub draft: String,
    pub state: EditState,
    pub sync: DraftSync,
}

#[derive(Clone, PartialEq)]
pub enum EditState {
    Ready,
    Saving,
    Failed(String),
    RewoundRerunFailed(String),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum EditMode {
    Queued,
    RewindRerun,
}

impl HumanMessage {
    pub fn editable_by(&self, viewer_id: &str) -> bool {
        self.can_edit && self.sender_id == viewer_id
    }

    pub fn save_intent(&self, mode: EditMode) -> Option<ConversationIntent> {
        let edit = self.edit.as_ref()?;
        if edit.state == EditState::Saving {
            return None;
        }
        if edit.draft == self.text {
            Some(ConversationIntent::CancelEdit(self.id.clone()))
        } else if edit.draft.trim().is_empty() && self.attachments.is_empty() {
            None
        } else {
            Some(ConversationIntent::SaveEdit {
                message_id: self.id.clone(),
                text: edit.draft.clone(),
                mode,
            })
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SlashCommand {
    pub name: String,
    pub description: String,
}

pub fn ask_question(text: &str) -> Option<&str> {
    let text = text.trim_start();
    text.strip_prefix("/ask")
        .filter(|tail| tail.is_empty() || tail.starts_with(char::is_whitespace))
        .map(str::trim)
}

pub fn slash_query(text: &str) -> Option<&str> {
    text.strip_prefix('/')
        .filter(|query| !query.contains(char::is_whitespace))
}

pub fn slash_matches(
    text: &str,
    skills: &[SlashCommand],
    ask_available: bool,
) -> Vec<SlashCommand> {
    let Some(query) = slash_query(text) else {
        return Vec::new();
    };
    let mut commands = Vec::new();
    if ask_available {
        commands.push(SlashCommand {
            name: "ask".into(),
            description: "Ask a side question without interrupting".into(),
        });
    }
    commands.extend(skills.iter().filter(|skill| skill.name != "ask").cloned());
    commands.retain(|command| {
        command.name.to_lowercase().contains(&query.to_lowercase())
            || command
                .description
                .to_lowercase()
                .contains(&query.to_lowercase())
    });
    commands
}

/// Shown while the selected agent's status is errored.
#[derive(Clone, PartialEq, Debug)]
pub struct AgentErrorDisplay {
    /// Server-captured cause; `None` renders [`AGENT_ERROR_UNCAPTURED`].
    pub message: Option<String>,
    /// Compaction halt: retrying discards the oldest history.
    pub drops_history: bool,
    pub can_retry: bool,
}

pub const AGENT_ERROR_TITLE: &str = "LLM error — agent halted";
pub const AGENT_ERROR_UNCAPTURED: &str = "Cause not captured. Retry re-runs the queued message; if it fails again, check the agent's last inbox entry and the LLM provider's status.";

#[derive(Clone, PartialEq)]
pub struct ComposerDisplay {
    pub height_owner: String,
    pub manual_height: Option<f64>,
    pub id: String,
    pub text: String,
    pub attachments: Vec<AttachmentDisplay>,
    pub phase: ComposerPhase,
    pub sync: DraftSync,
    pub agent_working: bool,
    pub priority: bool,
    pub readonly: bool,
}

impl ComposerDisplay {
    pub fn can_submit_command(&self, ask_available: bool) -> bool {
        self.can_submit()
            && ask_question(&self.text).is_none_or(|question| {
                ask_available && !question.is_empty() && self.attachments.is_empty()
            })
    }

    pub fn can_submit(&self) -> bool {
        !self.readonly
            && self.phase == ComposerPhase::Ready
            && !self
                .attachments
                .iter()
                .any(|file| matches!(file.state, AttachmentState::Failed(_)))
            && (!self.text.trim().is_empty() || !self.attachments.is_empty())
    }
}

#[derive(Clone, Copy, PartialEq)]
pub enum ComposerPhase {
    Ready,
    WaitingUploads,
    Delivering,
    Submitting,
}

#[derive(Clone, PartialEq)]
pub enum DraftSync {
    Synced,
    Syncing,
    Failed(String),
    LocalUploads,
}

#[derive(Clone, PartialEq)]
pub struct AttachmentDisplay {
    pub id: String,
    pub name: String,
    pub detail: String,
    pub state: AttachmentState,
    pub image_src: Option<String>,
}

#[derive(Clone, PartialEq)]
pub enum AttachmentState {
    Uploading { percent: Option<u8> },
    Ready,
    Failed(String),
    Unavailable,
}

#[derive(Clone, PartialEq)]
pub struct ActivityBlock {
    pub id: String,
    pub events: Vec<ActivityEvent>,
}

#[derive(Clone, PartialEq)]
pub struct ActivityEvent {
    pub tool_call_id: Option<String>,
    pub id: String,
    pub arrival_label: String,
    pub detail: ActivityDetail,
}

#[derive(Clone, PartialEq)]
pub enum ActivityDetail {
    Tool {
        name: String,
        status: String,
        detail: String,
    },
    System {
        origin: String,
        detail: String,
    },
    Ask(AgentAsk),
}

#[derive(Clone, PartialEq)]
pub struct AgentAsk {
    pub failure: Option<String>,
    pub open_id: Option<String>,
    pub continue_id: Option<String>,
    pub asker: String,
    pub respondent: String,
    pub question: String,
    pub answer: Option<String>,
    pub delivery: AskDelivery,
    pub presentation: AskPresentation,
}

#[derive(Clone, PartialEq)]
pub struct AskExchangeDisplay {
    pub id: String,
    pub exchange_id: String,
    pub respondent: String,
    pub turns: Vec<AskTurnDisplay>,
    pub collapsed: bool,
    pub continuing: bool,
    pub draft: String,
    pub busy: bool,
    pub loaded: bool,
    pub error: Option<String>,
    pub promoted: Option<AskPromotion>,
}

impl AskExchangeDisplay {
    pub fn pending(&self) -> bool {
        self.turns
            .last()
            .is_none_or(|turn| turn.answer.is_none() && turn.failure.is_none())
    }

    pub fn can_continue(&self) -> bool {
        self.loaded && !self.busy && !self.pending() && self.promoted.is_none()
    }
}

#[derive(Clone, PartialEq)]
pub struct AskTurnDisplay {
    pub callback_id: String,
    pub question: String,
    pub answer: Option<String>,
    pub failure: Option<String>,
}

#[derive(Clone, PartialEq)]
pub struct AskPromotion {
    pub id: String,
    pub title: String,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum AskPresentation {
    ContextQuestion,
    ContextAnswer,
    SeparateQuestion { answer_follows: bool },
    SeparateAnswer,
    SeparateFailure,
}

#[derive(Clone, Copy, PartialEq)]
pub enum AskDelivery {
    Snapshot,
    Stateful,
}

#[derive(Clone, PartialEq)]
pub struct HumanRequest {
    pub id: String,
    pub agent_name: String,
    pub eligible: bool,
    pub content: RequestContent,
    pub state: RequestState,
}

#[derive(Clone, PartialEq)]
pub enum RequestContent {
    Questions(Vec<QuestionDisplay>),
    ToolApproval {
        preview: String,
    },
    /// No credential value can enter this display model.
    Protected {
        label: String,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolApprovalChoice {
    AllowOnce,
    Deny,
}

impl HumanRequest {
    pub(super) fn minimized_question_count(&self) -> Option<usize> {
        match &self.content {
            RequestContent::Questions(questions)
                if self.eligible
                    && self.state == RequestState::Minimized
                    && !questions.is_empty() =>
            {
                Some(questions.len())
            }
            _ => None,
        }
    }

    pub fn can_submit(&self) -> bool {
        self.eligible
            && matches!(self.state, RequestState::Pending | RequestState::Failed(_))
            && matches!(&self.content, RequestContent::Questions(questions)
                if !questions.is_empty() && questions.iter().all(|question| question.complete()))
    }
}

pub fn answer_shortcut(control: bool, modified: bool, repeat: bool, composing: bool) -> bool {
    control && !modified && !repeat && !composing
}

#[derive(Clone, PartialEq)]
pub struct QuestionDisplay {
    pub prompt: String,
    pub options: Vec<String>,
    pub draft: String,
    /// Options this person can't choose: shown disabled, never submitted.
    pub withheld: Vec<String>,
}

impl QuestionDisplay {
    /// Whether `answer` picks a withheld option (trimmed, case-insensitive).
    pub fn withholds(&self, answer: &str) -> bool {
        self.withheld
            .iter()
            .any(|option| option.trim().eq_ignore_ascii_case(answer.trim()))
    }
}

#[derive(Clone, PartialEq)]
pub enum RequestState {
    Pending,
    Minimized,
    Delivering,
    Submitting,
    Declining,
    Failed(String),
    Resolved {
        answered_by: String,
        answers: Vec<String>,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub enum ConversationIntent {
    LoadOlder,
    LoadOlderAsks,
    RetryHistory,
    JumpLatest,
    ReadingPositionChanged {
        conversation_id: String,
        following: bool,
    },
    BeginEdit(String),
    EditDraft {
        message_id: String,
        text: String,
    },
    CancelEdit(String),
    SaveEdit {
        message_id: String,
        text: String,
        mode: EditMode,
    },
    RemoveQueued(String),
    ClearQueue,
    ContinueAsk(String),
    ContinueAskHere(String),
    ToggleAsk(String),
    AskFollowupDraft {
        exchange_id: String,
        text: String,
    },
    SubmitAskFollowup(String),
    RefreshAsk(String),
    OpenAskPromotion(String),
    NewAsk,
    OpenAsk(String),
    ForkFrom(String),
    SendNow(String),
    DismissFailedSend(String),
    AnswerDraft {
        request_id: String,
        question: usize,
        text: String,
    },
    SubmitAnswer(String),
    DeclineRequest(String),
    DecideToolApproval {
        request_id: String,
        decision: ToolApprovalChoice,
    },
    MinimizeRequest(String),
    RestoreRequest(String),
    OpenProtectedRequest(String),
    PreviewAttachment(String),
    DownloadAttachment(String),
}

#[derive(Clone, Debug, PartialEq)]
pub enum ComposerIntent {
    Dismiss,
    DraftChanged(String),
    SetHeight(Option<f64>),
    SetPriority(bool),
    Submit,
    CancelUploadWait,
    RetryUpload(String),
    RemoveAttachment(String),
    PreviewAttachment(String),
}

#[derive(Clone, Copy, PartialEq)]
pub enum AttachmentSource {
    Picker,
    Drop,
    Paste,
}

#[derive(Clone)]
pub enum AttachmentSelection {
    Files {
        source: AttachmentSource,
        files: Vec<dioxus::html::FileData>,
    },
    Paste(ClipboardEvent),
}

pub fn activity_summary(events: &[ActivityEvent]) -> String {
    use unicode_segmentation::UnicodeSegmentation;
    let Some(event) = events.last() else {
        return String::new();
    };
    let label = if event.arrival_label.trim().is_empty() {
        match &event.detail {
            ActivityDetail::Tool { name, .. } if !name.trim().is_empty() => name.as_str(),
            ActivityDetail::Tool { .. } => "Tool activity",
            ActivityDetail::System { .. } => "Runtime update",
            ActivityDetail::Ask(_) => "Side question",
        }
    } else {
        &event.arrival_label
    };
    let label = label.trim().trim_end_matches(['.', '…']).trim_end();
    let label: String = label.graphemes(true).take(95).collect();
    format!("{label}…")
}

#[cfg(test)]
mod answer_shortcut_tests {
    use super::*;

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
    fn submit_requires_every_answer_and_current_eligible_pending_form() {
        let mut request = HumanRequest {
            id: "callback-a".into(),
            agent_name: "Agent".into(),
            eligible: true,
            state: RequestState::Pending,
            content: RequestContent::Questions(vec![
                QuestionDisplay {
                    prompt: "First".into(),
                    options: vec![],
                    draft: "Answer".into(),
                    withheld: Vec::new(),
                },
                QuestionDisplay {
                    prompt: "Second".into(),
                    options: vec![],
                    draft: " ".into(),
                    withheld: Vec::new(),
                },
            ]),
        };
        assert!(!request.can_submit());
        if let RequestContent::Questions(questions) = &mut request.content {
            questions[1].draft = "Second answer".into();
        }
        assert!(request.can_submit());
        request.state = RequestState::Failed("Retry".into());
        assert!(request.can_submit());
        request.eligible = false;
        assert!(!request.can_submit());
        request.eligible = true;
        request.state = RequestState::Submitting;
        assert!(!request.can_submit());
        request.state = RequestState::Resolved {
            answered_by: "Other".into(),
            answers: vec![],
        };
        assert!(!request.can_submit());
        request.state = RequestState::Pending;
        request.content = RequestContent::Protected {
            label: "Protected".into(),
        };
        assert!(!request.can_submit());
        request.content = RequestContent::Questions(vec![]);
        assert!(!request.can_submit());
    }
}
