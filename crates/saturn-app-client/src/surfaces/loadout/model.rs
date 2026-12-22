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

#[derive(Clone, PartialEq)]
pub struct ModelControls {
    pub selection: ModelSelection,
    pub tiers: Vec<Choice>,
    pub configurations: Vec<Choice>,
    pub effective: String,
    pub effort: EffortSelection,
    pub efforts: Vec<Choice>,
    pub inherited_effort: String,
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
    pub model: ModelControls,
    pub scouts: Scouts<ModelControls>,
    pub instructions: String,
    pub saved_instructions: String,
    pub instruction_state: EditorState,
    pub skills: Vec<AttachedItem>,
    pub integrations: Vec<AttachedItem>,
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
    Model(ModelSelection),
    Effort(EffortSelection),
    ScoutModel(Scout, ModelSelection),
    ScoutEffort(Scout, EffortSelection),
    Instructions(String),
    ApplyInstructions,
    ResetInstructions,
    OpenPicker(PickerKind),
    SearchPicker(String),
    ClosePicker,
    Attach(String),
    Remove { kind: EditorKind, item_id: String },
    Edit(EditorRequest),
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

impl Default for HttpDraft {
    fn default() -> Self {
        Self {
            name: String::new(),
            url: String::new(),
            method: "GET".into(),
            headers: "{}".into(),
            body_schema: "{}".into(),
            tool_name: String::new(),
            description: String::new(),
            auth_kind: "none".into(),
            response_mode: "inline".into(),
            max_response_bytes: "2097152".into(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EditorDraft {
    Skill(SkillDraft),
    Http(HttpDraft),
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
                    (1..=64).contains(&d.tool_name.len())
                        && d.tool_name
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-'),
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

#[derive(Clone, PartialEq)]
pub struct SharedEditorModel {
    pub instance_id: String,
    pub request: EditorRequest,
    pub title: String,
    pub associations: Vec<String>,
    pub baseline: EditorDraft,
    pub draft: EditorDraft,
    pub mode: CommitMode,
    pub state: EditorState,
    pub readonly: bool,
    pub loading: bool,
    pub credentials: CredentialStatus,
    pub connection_status: Option<String>,
}

impl SharedEditorModel {
    pub fn dirty(&self) -> bool {
        self.draft != self.baseline
    }

    pub fn can_apply(&self) -> bool {
        let kind = self.draft.kind();
        if self.blocked() || self.state == EditorState::Conflict || self.request.kind != kind {
            return false;
        }
        if kind == EditorKind::Skill && self.mode == CommitMode::Create {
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
    Apply,
    Reset,
    RequestClose,
    TestHttp,
}
