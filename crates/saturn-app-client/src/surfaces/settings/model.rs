use crate::ui::EditorState;

pub fn integration_status_label(status: &str) -> String {
    match status {
        "n_a" => "no credentials required".into(),
        "set" => "credentials set".into(),
        "missing" => "credentials missing".into(),
        "awaiting_first" => "awaiting first request".into(),
        other => other.replace('_', " "),
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Category {
    General,
    Account,
    Keyboard,
    Users,
    Models,
    #[default]
    Instructions,
    Connections,
    ToolApproval,
    Integrations,
    Skills,
    Files,
    Agents,
    Runtime,
}

impl Category {
    pub const ALL: [Self; 13] = [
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
            Self::Files => "Files",
            Self::Agents => "Manage agents",
            Self::Runtime => "Runtime & data",
        }
    }

    pub fn personal(self) -> bool {
        matches!(self, Self::General | Self::Account | Self::Keyboard)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum LoadState {
    Ready,
    #[default]
    Loading,
    Failed(String),
}

/// Staged text: the saved baseline, the draft over it, and its save state.
#[derive(Clone, Default, PartialEq)]
pub struct FormDraft {
    pub saved: String,
    pub text: String,
    pub state: EditorState,
}

impl FormDraft {
    pub fn new(saved: impl Into<String>) -> Self {
        let saved = saved.into();
        Self {
            text: saved.clone(),
            saved,
            state: EditorState::Ready,
        }
    }
    pub fn dirty(&self) -> bool {
        self.text != self.saved
    }
    pub fn edit(&mut self, text: String) {
        if self.state.is_busy() {
            return;
        }
        self.text = text;
        if !self.dirty() || self.state != EditorState::Conflict {
            self.state = EditorState::Ready;
        }
    }
    pub fn reset(&mut self) {
        if !self.state.is_busy() {
            self.text = self.saved.clone();
            self.state = EditorState::Ready;
        }
    }
}

#[derive(Clone, Default, PartialEq)]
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

#[derive(Clone, Default, PartialEq)]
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

#[derive(Clone, PartialEq)]
pub struct SettingsData {
    pub open: bool,
    pub category: Category,
    pub query: String,
    pub highlight: Option<String>,
    pub load: LoadState,
    /// Canvas-wide system prompt addendum.
    pub instructions: FormDraft,
    pub inventories: Vec<Inventory>,
}

impl Default for SettingsData {
    fn default() -> Self {
        let inventory = |category| Inventory {
            category,
            ..Default::default()
        };
        Self {
            open: false,
            category: Category::default(),
            query: String::new(),
            highlight: None,
            load: LoadState::default(),
            instructions: FormDraft::default(),
            inventories: vec![
                inventory(Category::Skills),
                inventory(Category::Integrations),
            ],
        }
    }
}

impl SettingsData {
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
    Navigate(Category),
    Search(String),
    SearchResult(Category, String),
    Close,
    EditInstructions(String),
    ApplyInstructions,
    ResetInstructions,
    ReloadInstructions,
    InventorySearch(String),
    InventoryFilter(String, String),
    InventorySelect(Option<String>),
    RetryLoad,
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
        category: Category::Account,
        id: "display-name",
        label: "Display name",
        keywords: "rename",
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
        category: Category::Models,
        id: "provider",
        label: "Provider connections",
        keywords: "credentials reachability discovery",
    },
    ControlDestination {
        category: Category::Models,
        id: "tier",
        label: "Tier configuration",
        keywords: "model effort default",
    },
    ControlDestination {
        category: Category::Models,
        id: "context",
        label: "Model context",
        keywords: "tokens compaction limits",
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
        keywords: "pause resume concurrency cap pending",
    },
    ControlDestination {
        category: Category::Runtime,
        id: "backup",
        label: "Canvas backup",
        keywords: "export restore database",
    },
    ControlDestination {
        category: Category::Runtime,
        id: "diagnostics",
        label: "Live updates",
        keywords: "browser connection rtk estimate",
    },
    ControlDestination {
        category: Category::Runtime,
        id: "scout-models",
        label: "Scout models",
        keywords: "skill tool approval identical chat global",
    },
    ControlDestination {
        category: Category::Runtime,
        id: "scouts",
        label: "Scout review intervals",
        keywords: "skill tool turns activation frequency",
    },
    ControlDestination {
        category: Category::General,
        id: "display",
        label: "Conversation display",
        keywords: "font size history batch",
    },
    ControlDestination {
        category: Category::General,
        id: "streaming",
        label: "Streaming",
        keywords: "typewriter rate drain speed",
    },
];

/// Controls whose names match `query`, limited to the offered categories.
pub fn search_controls(
    controls: &[ControlDestination],
    categories: &[Category],
    query: &str,
) -> Vec<ControlDestination> {
    let needle = query.trim().to_lowercase();
    if needle.is_empty() {
        return Vec::new();
    }
    controls
        .iter()
        .filter(|control| {
            format!(
                "{} {} {}",
                control.category.label(),
                control.label,
                control.keywords
            )
            .to_lowercase()
            .contains(&needle)
                && categories.contains(&control.category)
        })
        .copied()
        .collect()
}
