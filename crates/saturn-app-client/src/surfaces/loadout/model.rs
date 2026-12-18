use super::sections::ChangedSections;
use crate::surfaces::{EditorKind, EditorRequest};
use crate::ui::{EditorState, FeedbackState};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Choice {
    pub id: String,
    pub label: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ModelSelection {
    Inherit,
    Chat,
    Tier(String),
    Direct(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EffortSelection {
    Inherit,
    Explicit(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FallbackSelection {
    CanvasDefault,
    Tier(String),
    Disabled,
}

#[derive(Clone, PartialEq)]
pub struct ModelControls {
    pub selection: ModelSelection,
    pub tiers: Vec<Choice>,
    pub configurations: Vec<Choice>,
    pub effective: String,
    pub effort: EffortSelection,
    pub efforts: Vec<Choice>,
    pub inherited_effort: String,
    pub fallback: FallbackSelection,
}

#[derive(Clone, PartialEq)]
pub struct AttachedItem {
    pub id: String,
    pub name: String,
    pub detail: String,
    pub kind: EditorKind,
    pub human_pinned: bool,
    /// Schedules only: disabled server-side (`enabled == false`).
    pub paused: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PickerKind {
    Skills,
    Integrations,
}

#[derive(Clone, PartialEq)]
pub struct AttachmentPicker {
    pub kind: PickerKind,
    pub query: String,
    pub available: Vec<AttachedItem>,
    pub loading: bool,
    pub error: Option<String>,
}

impl AttachmentPicker {
    pub fn matches(&self, item: &AttachedItem) -> bool {
        let query = self.query.trim().to_lowercase();
        format!("{} {}", item.name, item.detail)
            .to_lowercase()
            .contains(&query)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scout {
    Skill,
    Tool,
    Approval,
}

impl Scout {
    pub const ALL: [Self; 3] = [Self::Skill, Self::Tool, Self::Approval];

    pub fn label(self) -> &'static str {
        match self {
            Self::Skill => "Skill Scout",
            Self::Tool => "Tool Scout",
            Self::Approval => "Approval Scout",
        }
    }

    pub fn slug(self) -> &'static str {
        match self {
            Self::Skill => "skill",
            Self::Tool => "tool",
            Self::Approval => "approval",
        }
    }
}

#[derive(Clone, Default, Debug, PartialEq, Eq)]
pub struct ScoutConfig<T> {
    pub model: T,
    pub effort: T,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Scouts<T> {
    pub skill: T,
    pub tool: T,
    pub approval: T,
}

impl<T> Scouts<T> {
    pub fn from_fn(mut f: impl FnMut(Scout) -> T) -> Self {
        Self {
            skill: f(Scout::Skill),
            tool: f(Scout::Tool),
            approval: f(Scout::Approval),
        }
    }
}

impl<T> std::ops::Index<Scout> for Scouts<T> {
    type Output = T;
    fn index(&self, scout: Scout) -> &T {
        match scout {
            Scout::Skill => &self.skill,
            Scout::Tool => &self.tool,
            Scout::Approval => &self.approval,
        }
    }
}

impl<T> std::ops::IndexMut<Scout> for Scouts<T> {
    fn index_mut(&mut self, scout: Scout) -> &mut T {
        match scout {
            Scout::Skill => &mut self.skill,
            Scout::Tool => &mut self.tool,
            Scout::Approval => &mut self.approval,
        }
    }
}

#[derive(Clone, PartialEq)]
pub struct LoadoutModel {
    pub instance_id: String,
    pub agent_id: String,
    pub name: String,
    pub role: String,
    pub model: ModelControls,
    pub scouts: Scouts<ModelControls>,
    pub instructions: String,
    pub saved_instructions: String,
    pub instruction_state: EditorState,
    pub skills: Vec<AttachedItem>,
    pub integrations: Vec<AttachedItem>,
    pub keep_workspace: bool,
    pub workspace_status: String,
    pub readonly: bool,
    pub saving: bool,
    pub loading: bool,
    pub feedback: FeedbackState,
    pub picker: Option<AttachmentPicker>,
    /// Sections whose staged fields differ from saved values (instructions
    /// are derived from `saved_instructions`).
    pub changed: ChangedSections,
}

#[derive(Clone, PartialEq)]
pub enum LoadoutIntent {
    Name(String),
    Role(String),
    Model(ModelSelection),
    Effort(EffortSelection),
    Fallback(FallbackSelection),
    ScoutModel(Scout, ModelSelection),
    ScoutEffort(Scout, EffortSelection),
    ScoutFallback(Scout, FallbackSelection),
    Instructions(String),
    ApplyInstructions,
    ResetInstructions,
    KeepWorkspace(bool),
    OpenPicker(PickerKind),
    SearchPicker(String),
    ClosePicker,
    Attach(String),
    Remove { kind: EditorKind, item_id: String },
    Edit(EditorRequest),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EditScope {
    Shared,
    AgentVariant,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommitMode {
    Create,
    Edit,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CredentialStatus {
    NotRequired,
    Configured,
    Pending,
    Unavailable,
}

impl CredentialStatus {
    pub fn label(&self) -> &'static str {
        match self {
            Self::NotRequired => "No credentials required",
            Self::Configured => "Credentials configured · write-only",
            Self::Pending => "Awaiting protected credentials",
            Self::Unavailable => "Credentials unavailable in this context",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SupportFile {
    pub path: String,
    pub content: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SkillDraft {
    pub body: String,
    pub files: Vec<SupportFile>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HttpDraft {
    pub name: String,
    pub url: String,
    pub method: String,
    pub headers: String,
    pub body_schema: String,
    pub tool_name: String,
    pub description: String,
    pub auth_kind: String,
    pub response_mode: String,
    pub max_response_bytes: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct McpDraft {
    pub name: String,
    pub command: String,
    pub arguments: String,
    pub credential_names: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScheduleTiming {
    Once,
    Repeat,
    UtcCron,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScheduleDraft {
    pub name: String,
    pub message: String,
    pub target: String,
    pub ephemeral: bool,
    pub timing: ScheduleTiming,
    pub local_datetime: String,
    pub local_time: String,
    pub repeat: String,
    pub timezone: String,
    pub utc_cron: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WatcherDraft {
    pub name: String,
    pub poll_command: String,
    pub interval_seconds: String,
    pub timeout_seconds: String,
    pub on_fire_message: String,
    pub ephemeral: bool,
    pub credential_names: String,
    pub http_poll: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EditorDraft {
    Skill(SkillDraft),
    Http(HttpDraft),
    Mcp(McpDraft),
    Schedule(ScheduleDraft),
    Watcher(WatcherDraft),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EditorField {
    Body,
    Name,
    Url,
    Method,
    Headers,
    BodySchema,
    ToolName,
    Description,
    AuthKind,
    ResponseMode,
    MaxResponseBytes,
    Command,
    Arguments,
    CredentialNames,
    Message,
    Target,
    LocalDateTime,
    LocalTime,
    Repeat,
    Timezone,
    UtcCron,
    Interval,
    Timeout,
    OnFireMessage,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ValidationIssue {
    pub field: String,
    pub message: String,
}

impl EditorDraft {
    pub fn kind(&self) -> EditorKind {
        match self {
            Self::Skill(_) => EditorKind::Skill,
            Self::Http(_) => EditorKind::Http,
            Self::Mcp(_) => EditorKind::Mcp,
            Self::Schedule(_) => EditorKind::Schedule,
            Self::Watcher(_) => EditorKind::Watcher,
        }
    }

    pub fn set_field(&mut self, field: EditorField, value: String) {
        use EditorField::*;
        let slot = match (self, field) {
            (Self::Skill(d), Body) => &mut d.body,
            (Self::Http(d), Name) => &mut d.name,
            (Self::Http(d), Url) => &mut d.url,
            (Self::Http(d), Method) => &mut d.method,
            (Self::Http(d), Headers) => &mut d.headers,
            (Self::Http(d), BodySchema) => &mut d.body_schema,
            (Self::Http(d), ToolName) => &mut d.tool_name,
            (Self::Http(d), Description) => &mut d.description,
            (Self::Http(d), AuthKind) => &mut d.auth_kind,
            (Self::Http(d), ResponseMode) => &mut d.response_mode,
            (Self::Http(d), MaxResponseBytes) => &mut d.max_response_bytes,
            (Self::Mcp(d), Name) => &mut d.name,
            (Self::Mcp(d), Command) => &mut d.command,
            (Self::Mcp(d), Arguments) => &mut d.arguments,
            (Self::Mcp(d), CredentialNames) => &mut d.credential_names,
            (Self::Schedule(d), Name) => &mut d.name,
            (Self::Schedule(d), Message) => &mut d.message,
            (Self::Schedule(d), Target) => &mut d.target,
            (Self::Schedule(d), LocalDateTime) => &mut d.local_datetime,
            (Self::Schedule(d), LocalTime) => &mut d.local_time,
            (Self::Schedule(d), Repeat) => &mut d.repeat,
            (Self::Schedule(d), Timezone) => &mut d.timezone,
            (Self::Schedule(d), UtcCron) => &mut d.utc_cron,
            (Self::Watcher(d), Name) => &mut d.name,
            (Self::Watcher(d), Command) => &mut d.poll_command,
            (Self::Watcher(d), Interval) => &mut d.interval_seconds,
            (Self::Watcher(d), Timeout) => &mut d.timeout_seconds,
            (Self::Watcher(d), OnFireMessage) => &mut d.on_fire_message,
            (Self::Watcher(d), CredentialNames) => &mut d.credential_names,
            _ => return,
        };
        *slot = value;
    }

    pub fn validate(&self) -> Vec<ValidationIssue> {
        let mut issues = Vec::new();
        let mut check = |valid: bool, field: &str, message: &str| {
            if !valid {
                issues.push(ValidationIssue {
                    field: field.into(),
                    message: message.into(),
                });
            }
        };
        match self {
            Self::Skill(d) => {
                check(
                    d.body.len() <= 1_048_576,
                    "Instructions",
                    "Use at most 1 MiB of text.",
                );
                let mut paths = std::collections::HashSet::new();
                for file in &d.files {
                    check(
                        valid_support_path(&file.path),
                        "Supporting files",
                        "Use relative text-file paths; SKILL.md and _saturn.yaml are reserved.",
                    );
                    check(
                        paths.insert(file.path.to_lowercase()),
                        "Supporting files",
                        "File paths must be unique.",
                    );
                    check(
                        file.content.len() <= 1_048_576,
                        "Supporting files",
                        "Each supporting file must be at most 1 MiB.",
                    );
                }
            }
            Self::Http(d) => {
                check(!d.name.trim().is_empty(), "Name", "Enter a name.");
                check(
                    valid_http_url(&d.url),
                    "URL",
                    "Enter an HTTP or HTTPS URL without embedded credentials.",
                );
                check(
                    ["GET", "POST", "PUT", "PATCH", "DELETE"].contains(&d.method.as_str()),
                    "Method",
                    "Choose a supported method.",
                );
                check(
                    json_object(&d.headers, true),
                    "Headers",
                    "Use a JSON object with text values.",
                );
                check(
                    json_object(&d.body_schema, false),
                    "Body schema",
                    "Use a JSON object.",
                );
                check(
                    valid_identifier(&d.tool_name, 64, true),
                    "Tool name",
                    "Use 1–64 letters, digits, underscores or hyphens.",
                );
                check(
                    ["none", "bearer", "bot", "api_key", "basic", "url_inline"]
                        .contains(&d.auth_kind.as_str()),
                    "Authentication",
                    "Choose an authentication kind.",
                );
                check(
                    ["inline", "private_artifact"].contains(&d.response_mode.as_str()),
                    "Response mode",
                    "Choose a response mode.",
                );
                check(
                    d.max_response_bytes
                        .parse::<usize>()
                        .is_ok_and(|v| (1..=2_097_152).contains(&v)),
                    "Response limit",
                    "Use 1–2097152 bytes.",
                );
            }
            Self::Mcp(d) => {
                check(
                    valid_identifier(&d.name, 32, true),
                    "Name",
                    "Use 1–32 letters, digits, underscores or hyphens.",
                );
                check(
                    !d.command.trim().is_empty(),
                    "Command",
                    "Enter the stdio executable.",
                );
                check(
                    serde_json::from_str::<Vec<String>>(&d.arguments).is_ok(),
                    "Arguments",
                    "Use a JSON array of strings.",
                );
                check(
                    valid_credential_names(&d.credential_names),
                    "Credential names",
                    "Use environment-variable names, one per line.",
                );
            }
            Self::Schedule(d) => {
                check(!d.name.trim().is_empty(), "Name", "Enter a name.");
                check(
                    !d.message.trim().is_empty(),
                    "Message",
                    "Enter the complete prompt delivered on fire.",
                );
                check(
                    !d.target.trim().is_empty(),
                    "Target",
                    "Choose a target agent.",
                );
                match d.timing {
                    ScheduleTiming::Once => check(
                        valid_local_datetime(&d.local_datetime),
                        "Date and time",
                        "Enter a local date and time.",
                    ),
                    ScheduleTiming::Repeat => {
                        check(
                            valid_time(&d.local_time),
                            "Local time",
                            "Enter a time in HH:MM format.",
                        );
                        check(
                            ["daily", "weekdays", "weekly-monday", "monthly-first"]
                                .contains(&d.repeat.as_str()),
                            "Repeat",
                            "Choose a repeat pattern.",
                        );
                    }
                    ScheduleTiming::UtcCron => check(
                        d.utc_cron.split_whitespace().count() == 6,
                        "UTC cron",
                        "Use six fields: second minute hour day month weekday.",
                    ),
                }
                if d.timing != ScheduleTiming::UtcCron {
                    check(
                        !d.timezone.trim().is_empty(),
                        "Timezone",
                        "Enter an IANA timezone, such as Europe/London.",
                    );
                }
            }
            Self::Watcher(d) => {
                check(!d.name.trim().is_empty(), "Name", "Enter a name.");
                check(
                    d.http_poll || !d.poll_command.trim().is_empty(),
                    "Poll command",
                    "Enter a poll command.",
                );
                check(
                    d.interval_seconds.parse::<u32>().is_ok(),
                    "Interval",
                    "Use zero for continuous polling or a positive number of seconds.",
                );
                check(
                    d.timeout_seconds
                        .parse::<u32>()
                        .is_ok_and(|v| (1..=600).contains(&v)),
                    "Timeout",
                    "Use 1–600 seconds.",
                );
                check(
                    !d.on_fire_message.trim().is_empty(),
                    "On-fire message",
                    "Enter the prompt delivered on fire.",
                );
                check(
                    valid_credential_names(&d.credential_names),
                    "Credential names",
                    "Use environment-variable names, one per line.",
                );
            }
        }
        issues
    }
}

fn json_object(value: &str, text_values: bool) -> bool {
    serde_json::from_str::<serde_json::Value>(value).is_ok_and(|v| {
        v.as_object()
            .is_some_and(|object| !text_values || object.values().all(|v| v.is_string()))
    })
}

fn valid_identifier(value: &str, max: usize, hyphen: bool) -> bool {
    !value.is_empty()
        && value.len() <= max
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || (hyphen && b == b'-'))
}

fn valid_credential_names(value: &str) -> bool {
    value.lines().all(|line| {
        let line = line.trim();
        line.is_empty()
            || (valid_identifier(line, 128, false) && !line.as_bytes()[0].is_ascii_digit())
    })
}

fn valid_http_url(value: &str) -> bool {
    let rest = value
        .strip_prefix("https://")
        .or_else(|| value.strip_prefix("http://"));
    rest.is_some_and(|rest| {
        let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
        !authority.is_empty() && !authority.contains('@') && !value.chars().any(char::is_whitespace)
    })
}

pub fn valid_support_path(path: &str) -> bool {
    let mut segments = path.split('/');
    let safe_segments = segments.all(|s| {
        !s.is_empty()
            && s != "."
            && s != ".."
            && !s.eq_ignore_ascii_case("SKILL.md")
            && !s.eq_ignore_ascii_case("_saturn.yaml")
    });
    let extension = path.rsplit('.').next().unwrap_or_default().to_lowercase();
    safe_segments
        && !path.contains(['\\', ':', '\0'])
        && !path.chars().any(char::is_control)
        && ["md", "txt", "json", "yaml", "yml"].contains(&extension.as_str())
}

fn valid_time(time: &str) -> bool {
    let Some((hour, minute)) = time.split_once(':') else {
        return false;
    };
    hour.len() == 2
        && minute.len() == 2
        && hour.parse::<u8>().is_ok_and(|v| v < 24)
        && minute.parse::<u8>().is_ok_and(|v| v < 60)
}

fn valid_local_datetime(value: &str) -> bool {
    let Some((date, time)) = value.split_once('T') else {
        return false;
    };
    let parts: Vec<_> = date.split('-').collect();
    parts.len() == 3
        && parts[0].len() == 4
        && parts[0].parse::<u16>().is_ok_and(|y| y > 0)
        && parts[1].parse::<u8>().is_ok_and(|m| (1..=12).contains(&m))
        && parts[2].parse::<u8>().is_ok_and(|d| (1..=31).contains(&d))
        && valid_time(time)
}

#[derive(Clone, PartialEq)]
pub struct SharedEditorModel {
    pub instance_id: String,
    pub request: EditorRequest,
    pub title: String,
    pub associations: Vec<String>,
    pub baseline: EditorDraft,
    pub draft: EditorDraft,
    pub scope: EditScope,
    pub baseline_scope: EditScope,
    pub mode: CommitMode,
    pub state: EditorState,
    pub readonly: bool,
    pub loading: bool,
    pub confirm_discard: bool,
    pub credentials: CredentialStatus,
    pub connection_status: Option<String>,
    pub next_fire: Option<String>,
}

impl SharedEditorModel {
    pub fn dirty(&self) -> bool {
        self.draft != self.baseline || self.scope != self.baseline_scope
    }

    pub fn can_apply(&self) -> bool {
        let kind = self.draft.kind();
        if self.blocked() || self.state == EditorState::Conflict || self.request.kind != kind {
            return false;
        }
        if kind == EditorKind::Skill
            && (self.mode == CommitMode::Create || self.scope == EditScope::AgentVariant)
        {
            return false;
        }
        if self.scope == EditScope::AgentVariant && self.request.agent_id.is_none() {
            return false;
        }
        if matches!((&self.baseline, &self.draft), (EditorDraft::Http(old), EditorDraft::Http(new))
            if self.mode == CommitMode::Edit && old.auth_kind != new.auth_kind)
        {
            return false;
        }
        (self.dirty() || self.mode == CommitMode::Create) && self.draft.validate().is_empty()
    }

    pub fn blocked(&self) -> bool {
        self.readonly || self.loading || self.state.is_busy()
    }
}

#[derive(Clone, PartialEq)]
pub enum EditorIntent {
    Field(EditorField, String),
    Scope(EditScope),
    Timing(ScheduleTiming),
    Ephemeral(bool),
    FilePath(usize, String),
    FileContent(usize, String),
    AddFile,
    RemoveFile(usize),
    Apply,
    Reset,
    RequestClose,
    KeepEditing,
    DiscardAndClose,
    RequestProtectedCredentials,
    TestHttp,
}

/// Verified action availability, not a permission claim or mutation policy.
#[derive(Clone, Debug, PartialEq)]
pub struct LoadoutCapabilities {
    pub role: bool,
    pub fallback: bool,
    pub keep_workspace: bool,
    pub skill_attach: bool,
    pub skill_remove: bool,
    pub skill_edit: bool,
    pub integration_attach: bool,
    pub integration_remove: bool,
    pub integration_edit: bool,
    pub edit_kinds: Option<Vec<EditorKind>>,
}
impl Default for LoadoutCapabilities {
    fn default() -> Self {
        Self {
            role: true,
            fallback: true,
            keep_workspace: true,
            skill_attach: true,
            skill_remove: true,
            skill_edit: true,
            integration_attach: true,
            integration_remove: true,
            integration_edit: true,
            edit_kinds: None,
        }
    }
}
