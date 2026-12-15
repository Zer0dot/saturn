use crate::ui::{EditorState, FeedbackState};
use std::collections::BTreeMap;

pub fn integration_status_label(status: &str) -> String {
    match status {
        "n_a" => "no credentials required".into(),
        "set" => "credentials set".into(),
        "missing" => "credentials missing".into(),
        "awaiting_first" => "awaiting first request".into(),
        other => other.replace('_', " "),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Category {
    General,
    Account,
    Keyboard,
    Users,
    Models,
    Instructions,
    Connections,
    ToolApproval,
    Integrations,
    Skills,
    GeneratedTools,
    Files,
    Agents,
    Runtime,
}

impl Category {
    pub const ALL: [Self; 14] = [
        Self::General,
        Self::Account,
        Self::Keyboard,
        Self::Users,
        Self::Models,
        Self::Instructions,
        Self::Connections,
        Self::ToolApproval,
        Self::Integrations,
        Self::Skills,
        Self::GeneratedTools,
        Self::Files,
        Self::Agents,
        Self::Runtime,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::General => "General",
            Self::Account => "Account",
            Self::Keyboard => "Keyboard shortcuts",
            Self::Users => "Users & access",
            Self::Models => "Models & providers",
            Self::Instructions => "Instructions",
            Self::Connections => "Connections",
            Self::ToolApproval => "Tool approval",
            Self::Integrations => "Integrations",
            Self::Skills => "Skills",
            Self::GeneratedTools => "Generated tools",
            Self::Files => "Files",
            Self::Agents => "Manage agents",
            Self::Runtime => "Runtime & data",
        }
    }

    pub fn key(self) -> &'static str {
        match self {
            Self::General => "general",
            Self::Account => "account",
            Self::Keyboard => "keyboard",
            Self::Users => "users",
            Self::Models => "models",
            Self::Instructions => "instructions",
            Self::Connections => "connections",
            Self::ToolApproval => "tool-approval",
            Self::Integrations => "integrations",
            Self::Skills => "skills",
            Self::GeneratedTools => "generated",
            Self::Files => "files",
            Self::Agents => "agents",
            Self::Runtime => "runtime",
        }
    }

    pub fn personal(self) -> bool {
        matches!(self, Self::General | Self::Account | Self::Keyboard)
    }

    pub fn inventory(self) -> bool {
        matches!(
            self,
            Self::Integrations | Self::Skills | Self::GeneratedTools
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    Admin,
    Member,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LoadState {
    Ready,
    Loading,
    Failed(String),
    Unavailable,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum FormId {
    Account,
    Instructions,
    Tier,
    Model,
    Provider,
    Search,
    Github,
}

#[derive(Clone, PartialEq)]
pub struct FormDraft {
    pub saved: BTreeMap<String, String>,
    pub values: BTreeMap<String, String>,
    pub state: EditorState,
}

impl FormDraft {
    pub fn new(values: &[(&str, &str)]) -> Self {
        let saved: BTreeMap<_, _> = values
            .iter()
            .map(|(key, value)| (key.to_string(), value.to_string()))
            .collect();
        Self {
            values: saved.clone(),
            saved,
            state: EditorState::Ready,
        }
    }
    pub fn value(&self, key: &str) -> String {
        self.values.get(key).cloned().unwrap_or_default()
    }
    pub fn dirty(&self) -> bool {
        self.values != self.saved
    }
    pub fn edit(&mut self, key: String, value: String) {
        if self.state.is_busy() {
            return;
        }
        self.values.insert(key, value);
        if !self.dirty() || self.state != EditorState::Conflict {
            self.state = EditorState::Ready;
        }
    }
    pub fn reset(&mut self) {
        if !self.state.is_busy() {
            self.values = self.saved.clone();
            self.state = EditorState::Ready;
        }
    }
    pub fn commit(&mut self) {
        if self.dirty() {
            self.saved = self.values.clone();
            self.state = EditorState::Saved;
        }
    }
}

#[derive(Clone, PartialEq)]
pub struct Shortcut {
    pub id: String,
    pub label: String,
    pub binding: String,
    pub default: String,
}

#[derive(Clone, PartialEq)]
pub struct UserAccess {
    pub id: String,
    pub name: String,
    pub role: Role,
    pub status: String,
    pub last_admin: bool,
}

#[derive(Clone, PartialEq)]
pub struct ProviderConnection {
    pub id: String,
    pub name: String,
    pub status: String,
    pub reachability: String,
    pub authentication: String,
    pub discovery: String,
    pub credential_source: String,
    pub configurations: Vec<String>,
    pub impact: String,
}

#[derive(Clone, PartialEq)]
pub struct HostGrant {
    pub host: String,
    pub agent_id: String,
    pub agent_name: String,
    pub addresses: Vec<String>,
    pub approved_at: String,
}

#[derive(Clone, PartialEq)]
pub struct InventoryItem {
    pub id: String,
    pub name: String,
    pub description: String,
    pub kind: String,
    pub status: String,
    pub origin: String,
    pub agents: Vec<(String, String)>,
    pub details: Vec<(String, String)>,
    pub instructions: Option<String>,
    pub files: Vec<(String, String)>,
    pub editor: Option<super::super::EditorKind>,
    pub modification_route: String,
}

#[derive(Clone, PartialEq)]
pub struct Inventory {
    pub category: Category,
    pub state: LoadState,
    pub query: String,
    pub kind: String,
    pub association: String,
    pub origin: String,
    pub status: String,
    pub selected: Option<String>,
    pub items: Vec<InventoryItem>,
}

impl Inventory {
    pub fn filtered(&self) -> Vec<InventoryItem> {
        let query = self.query.trim().to_lowercase();
        self.items
            .iter()
            .filter(|item| {
                (query.is_empty()
                    || format!("{} {}", item.name, item.description)
                        .to_lowercase()
                        .contains(&query))
                    && (self.kind.is_empty() || item.kind == self.kind)
                    && (self.origin.is_empty() || item.origin == self.origin)
                    && (self.status.is_empty() || item.status == self.status)
                    && (self.association.is_empty()
                        || (self.association == "unattached" && item.agents.is_empty())
                        || item.agents.iter().any(|(id, _)| id == &self.association))
            })
            .cloned()
            .collect()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DangerKind {
    StopAll,
    ClearPending,
    RestoreCanvas,
    ResetShortcuts,
    DeleteTier,
    RemoveProvider,
    RemoveSearchKey,
    RemovePat,
    ForgetApp,
    UninstallApp,
}

impl DangerKind {
    pub fn title(self) -> &'static str {
        match self {
            Self::StopAll => "Stop all active turns?",
            Self::ClearPending => "Clear pending messages?",
            Self::RestoreCanvas => "Replace this Canvas?",
            Self::ResetShortcuts => "Reset all shortcuts?",
            Self::DeleteTier => "Delete tier?",
            Self::RemoveProvider => "Remove provider connection?",
            Self::RemoveSearchKey => "Remove stored search key?",
            Self::RemovePat => "Remove stored PAT?",
            Self::ForgetApp => "Forget App registration?",
            Self::UninstallApp => "Uninstall GitHub installation?",
        }
    }
    pub fn detail(self) -> &'static str {
        match self {
            Self::StopAll => "Interrupt active turns and pause dispatch until an administrator resumes.",
            Self::ClearPending => "Pending callbacks end. Conversation history stays.",
            Self::RestoreCanvas => "Database state only. Replaces, not merges. Workspaces and uploaded files are not restored. The deployment encryption key is not in the archive. Affected connections may need reconnection. Starts paused.",
            Self::ResetShortcuts => "Reset this user’s shortcuts on all devices.",
            Self::DeleteTier => "Replace all affected agent, Canvas default, fallback and internal references. No broken assignments.",
            Self::RemoveProvider => "Replace linked configurations, tiers and agent assignments. Provider-specific options do not transfer automatically.",
            Self::RemoveSearchKey => "Removes only the Saturn-stored key, not the remote key or deployment configuration. Choose the effective primary and fallback explicitly.",
            Self::RemovePat => "Does not revoke the token on GitHub. Choose the other configured source or Off explicitly.",
            Self::ForgetApp => "Forgets local configuration; does not delete the remote App. Choose the other configured source or Off explicitly.",
            Self::UninstallApp => "Removes this installation’s repository access for all affected agents. This is a remote uninstall, not local forgetting.",
        }
    }
    pub fn needs_replacement(self) -> bool {
        matches!(
            self,
            Self::DeleteTier
                | Self::RemoveProvider
                | Self::RemoveSearchKey
                | Self::RemovePat
                | Self::ForgetApp
                | Self::UninstallApp
        )
    }
}

#[derive(Clone, PartialEq)]
pub struct Confirmation {
    pub kind: DangerKind,
    pub acknowledged: bool,
    pub replacement: String,
    pub replacements: Vec<(String, String)>,
    pub archive: String,
    pub validated: bool,
    pub error: Option<String>,
    pub notice: Option<String>,
}

#[derive(Clone, PartialEq)]
pub struct SettingsData {
    pub open: bool,
    pub category: Category,
    pub role: Role,
    pub query: String,
    pub highlight: Option<String>,
    pub load: LoadState,
    pub forms: BTreeMap<FormId, FormDraft>,
    pub close_guard: bool,
    pub feedback: FeedbackState,
    pub notice: Option<String>,
    pub reduce_motion: bool,
    pub desktop_alerts: bool,
    pub alert_permission: String,
    pub email: String,
    pub verification: String,
    pub timezone: String,
    pub identity: String,
    pub sign_in_methods: Vec<String>,
    pub shortcuts: Vec<Shortcut>,
    pub shortcut_conflict: Option<(String, String)>,
    pub users: Vec<UserAccess>,
    pub invitation: Option<String>,
    pub providers: Vec<ProviderConnection>,
    pub configurations: Vec<(String, String)>,
    pub model_efforts: Vec<String>,
    pub search_credentials: Vec<(String, String, String)>,
    pub repository_grants: Vec<(String, String, String)>,
    pub tiers: Vec<(String, String)>,
    pub hosts: Vec<HostGrant>,
    pub inventories: Vec<Inventory>,
    pub base_instructions: String,
    pub paused: bool,
    pub concurrency: String,
    pub cleanup: bool,
    pub cleanup_days: String,
    pub browser_connection: String,
    pub rtk_estimate: Option<String>,
    pub deleted_agents: Vec<(String, String)>,
    pub confirmation: Option<Confirmation>,
    pub protected_request: Option<String>,
    pub tool_approval: super::tool_approval::ToolApprovalData,
}

impl SettingsData {
    pub fn dirty(&self) -> bool {
        self.forms.values().any(FormDraft::dirty)
    }
    pub fn saving(&self) -> bool {
        self.forms.values().any(|form| form.state.is_busy())
    }
    pub fn readonly(&self) -> bool {
        self.role == Role::Member && !self.category.personal() && !self.category.inventory()
    }
    pub fn form(&self, id: FormId) -> FormDraft {
        self.forms
            .get(&id)
            .cloned()
            .unwrap_or_else(|| FormDraft::new(&[]))
    }
    pub fn inventory(&self) -> Option<&Inventory> {
        self.inventories
            .iter()
            .find(|inventory| inventory.category == self.category)
    }
    pub fn inventory_mut(&mut self) -> Option<&mut Inventory> {
        self.inventories
            .iter_mut()
            .find(|inventory| inventory.category == self.category)
    }
}

#[derive(Clone, PartialEq)]
pub enum SettingsIntent {
    Open,
    Navigate(Category),
    Search(String),
    SearchResult(Category, String),
    Close,
    KeepEditing,
    DiscardAndClose,
    Edit(FormId, String, String),
    Apply(FormId),
    Reset(FormId),
    ResetContextOverrides,
    Reload(FormId),
    ReduceMotion(bool),
    DesktopAlerts(bool),
    Shortcut(String, String),
    ReassignShortcut,
    CancelShortcut,
    ResetShortcut(String),
    UserRole(String, Role),
    RevokeUser(String),
    Invite,
    ResetPassword(String),
    ProtectedRequest(String),
    DismissProtectedRequest,
    SignOut,
    AddProvider,
    CheckProvider(String),
    RefreshModels(String),
    SelectProvider(String),
    SelectTier(String),
    AddTier,
    InventorySearch(String),
    InventoryFilter(String, String),
    InventorySelect(Option<String>),
    RevokeHost(String, String),
    RevokeRepository(String),
    Pause(bool),
    Concurrency(String),
    Cleanup(bool),
    CleanupDays(String),
    Export,
    Recover(String),
    Danger(DangerKind),
    Acknowledge(bool),
    Replacement(String),
    ChooseArchive,
    ValidateArchive,
    ConfirmDanger,
    CancelDanger,
    RetryLoad,
    ToolApproval(super::tool_approval::ToolApprovalIntent),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ControlDestination {
    pub category: Category,
    pub id: &'static str,
    pub label: &'static str,
    pub keywords: &'static str,
}

pub const CONTROLS: &[ControlDestination] = &[
    ControlDestination {
        category: Category::Files,
        id: "files",
        label: "Conversation files",
        keywords: "files attachments preview download source message",
    },
    ControlDestination {
        category: Category::Agents,
        id: "agent-management",
        label: "Manage agents",
        keywords: "agents terminate restore avatar bulk stop pending inboxes",
    },
    ControlDestination {
        category: Category::General,
        id: "appearance",
        label: "Appearance",
        keywords: "dark theme",
    },
    ControlDestination {
        category: Category::General,
        id: "motion",
        label: "Reduce motion",
        keywords: "animation system",
    },
    ControlDestination {
        category: Category::General,
        id: "alerts",
        label: "Needs you desktop alerts",
        keywords: "notification permission",
    },
    ControlDestination {
        category: Category::Account,
        id: "display-name",
        label: "Display name",
        keywords: "rename",
    },
    ControlDestination {
        category: Category::Account,
        id: "sign-in",
        label: "Sign-in methods",
        keywords: "password email reauthentication",
    },
    ControlDestination {
        category: Category::Account,
        id: "identity",
        label: "Identity details",
        keywords: "timezone user id",
    },
    ControlDestination {
        category: Category::Keyboard,
        id: "bindings",
        label: "Shortcut bindings",
        keywords: "keyboard reset reassign",
    },
    ControlDestination {
        category: Category::Users,
        id: "access",
        label: "Canvas access",
        keywords: "invite admin member revoke recovery",
    },
    ControlDestination {
        category: Category::Models,
        id: "provider",
        label: "Provider connections",
        keywords: "credentials reachability discovery",
    },
    ControlDestination {
        category: Category::Models,
        id: "tier",
        label: "Tier configuration",
        keywords: "effort fallback default",
    },
    ControlDestination {
        category: Category::Models,
        id: "context",
        label: "Model context",
        keywords: "tokens compaction retention inheritance",
    },
    ControlDestination {
        category: Category::Instructions,
        id: "guidance",
        label: "Canvas instructions",
        keywords: "shared addendum base",
    },
    ControlDestination {
        category: Category::Connections,
        id: "search",
        label: "Shared web search",
        keywords: "Tavily Exa fallback",
    },
    ControlDestination {
        category: Category::Connections,
        id: "github",
        label: "GitHub",
        keywords: "app pat repositories grants",
    },
    ControlDestination {
        category: Category::Connections,
        id: "hosts",
        label: "Private-host access",
        keywords: "network pinned ip revoke",
    },
    ControlDestination {
        category: Category::ToolApproval,
        id: "tool-approval",
        label: "Tool approval",
        keywords:
            "auto mode authorization context grants restrictions prefilter scout jev rules deny allow second layer blocked decisions llm judge instructions",
    },
    ControlDestination {
        category: Category::Runtime,
        id: "execution",
        label: "Execution",
        keywords: "pause resume stop concurrency pending",
    },
    ControlDestination {
        category: Category::Runtime,
        id: "backup",
        label: "Canvas backup",
        keywords: "export restore database",
    },
    ControlDestination {
        category: Category::Runtime,
        id: "cleanup",
        label: "Workspace cleanup",
        keywords: "idle keep retention",
    },
    ControlDestination {
        category: Category::Runtime,
        id: "deleted",
        label: "Recently deleted",
        keywords: "recover agents 90 days",
    },
    ControlDestination {
        category: Category::Runtime,
        id: "diagnostics",
        label: "Live updates",
        keywords: "browser connection rtk estimate",
    },
];

pub fn search_controls(query: &str) -> Vec<ControlDestination> {
    let query = query.trim().to_lowercase();
    if query.is_empty() {
        return Vec::new();
    }
    CONTROLS
        .iter()
        .filter(|control| {
            format!(
                "{} {} {}",
                control.category.label(),
                control.label,
                control.keywords
            )
            .to_lowercase()
            .contains(&query)
        })
        .copied()
        .collect()
}

pub fn protected_shortcut(binding: &str) -> bool {
    [
        "ctrl/⌘+t",
        "ctrl/⌘+w",
        "ctrl/⌘+l",
        "ctrl/⌘+r",
        "ctrl/⌘+n",
        "ctrl/⌘+p",
        "ctrl/⌘+q",
    ]
    .contains(&binding.to_lowercase().as_str())
}

/// Caller-verified backend support. Defaults preserve the complete design fixture;
/// production adapters explicitly restrict unavailable controls and search routes.
#[derive(Clone, Debug, PartialEq)]
pub struct SettingsCapabilities {
    pub controls: Option<Vec<ControlDestination>>,
    pub categories: Option<Vec<Category>>,
    pub forms: Option<Vec<FormId>>,
    pub inventory_create: bool,
    pub inventory_associations: bool,
    pub role_badge: bool,
    pub account_auth_actions: bool,
    pub tier_metadata: bool,
    pub tier_fallback: bool,
}
impl Default for SettingsCapabilities {
    fn default() -> Self {
        Self {
            controls: None,
            categories: None,
            forms: None,
            inventory_create: true,
            inventory_associations: true,
            role_badge: true,
            account_auth_actions: true,
            tier_metadata: true,
            tier_fallback: true,
        }
    }
}
impl SettingsCapabilities {
    pub fn allows(&self, category: Category) -> bool {
        self.categories
            .as_ref()
            .is_none_or(|v| v.contains(&category))
    }
    pub fn allows_form(&self, form: FormId) -> bool {
        self.forms.as_ref().is_none_or(|v| v.contains(&form))
    }
    pub fn search(&self, query: &str) -> Vec<ControlDestination> {
        self.controls
            .as_ref()
            .map(|controls| {
                let query = query.trim().to_lowercase();
                controls
                    .iter()
                    .copied()
                    .filter(|control| {
                        !query.is_empty()
                            && format!(
                                "{} {} {}",
                                control.category.label(),
                                control.label,
                                control.keywords
                            )
                            .to_lowercase()
                            .contains(&query)
                    })
                    .collect()
            })
            .unwrap_or_else(|| search_controls(query))
            .into_iter()
            .filter(|c| {
                self.allows(c.category)
                    && (c.category != Category::Account || self.allows_form(FormId::Account))
                    && (c.category != Category::Instructions
                        || self.allows_form(FormId::Instructions))
                    && match c.id {
                        "account" => self.allows_form(FormId::Account),
                        "provider" => self.allows_form(FormId::Provider),
                        "tier" => {
                            self.allows_form(FormId::Tier)
                                && (self.tier_fallback
                                    || !query.to_ascii_lowercase().contains("fallback"))
                        }
                        "context" => self.allows_form(FormId::Model),
                        "guidance" => self.allows_form(FormId::Instructions),
                        _ => true,
                    }
            })
            .collect()
    }
}
