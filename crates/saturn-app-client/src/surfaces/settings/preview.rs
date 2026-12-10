//! Local-only deterministic Settings controller; no runtime or browser storage.
use super::jev_thresholds::JevCutoffs;
use super::providers::FormStatus;
use super::tool_approval::*;
use super::*;
use crate::surfaces::{EditorKind, EditorRequest};
use crate::ui::{ActionButton, ButtonTone, EditorState, FeedbackState, UiTheme};
use dioxus::prelude::*;

#[derive(Clone, Copy, Default, PartialEq)]
pub enum SaveOutcome {
    #[default]
    Success,
    Failure,
    Conflict,
    Saving,
}

#[derive(Clone, PartialEq)]
pub struct SettingsFixture {
    pub data: SettingsData,
    pub outcome: SaveOutcome,
    pub archive_result: String,
    pub scenario: String,
    pub editor_request: Option<EditorRequest>,
    pending_shortcut: Option<(String, String)>,
    signout_pending: bool,
    pending_immediate: Option<SettingsIntent>,
}

impl Default for SettingsFixture {
    fn default() -> Self {
        let forms = [
            (FormId::Account, FormDraft::new(&[("name", "Preview user")])),
            (
                FormId::Instructions,
                FormDraft::new(&[("text", "Keep updates concise and verify results.")]),
            ),
            (
                FormId::Tier,
                FormDraft::new(&[
                    ("id", "normal"),
                    ("name", "normal"),
                    ("description", "Everyday work"),
                    ("configuration", "fixture-config"),
                    ("effort", "Medium"),
                    ("default", "normal"),
                    ("canvas-fallback", "None"),
                    ("fallback", "Inherit Canvas default"),
                    ("fallback-tier", "cheap"),
                ]),
            ),
            (
                FormId::Provider,
                FormDraft::new(&[
                    ("name", "Local fixture"),
                    ("kind", "Custom endpoint"),
                    ("endpoint", "https://provider.invalid/v1"),
                    ("auth", "Keyless"),
                    ("replacement", "Verify before replacement"),
                ]),
            ),
            (
                FormId::Model,
                FormDraft::new(&[
                    ("name", "Fixture configuration"),
                    ("model", "fixture-model-not-deployed"),
                    ("options", "{}"),
                    ("budget", ""),
                    ("threshold", ""),
                    ("retention", ""),
                    ("budget-effective", "32000 tokens"),
                    ("threshold-effective", "24000 tokens"),
                    ("retention-effective", "20% · 4800 tokens"),
                    ("budget-source", "Canvas setting · fixture values"),
                    ("threshold-source", "Canvas setting · fixture values"),
                    ("retention-source", "Canvas setting · fixture values"),
                    ("reported-limit", "Unavailable"),
                ]),
            ),
            (
                FormId::Search,
                FormDraft::new(&[("primary", "Off"), ("fallback", "None")]),
            ),
            (
                FormId::Github,
                FormDraft::new(&[
                    ("mode", "Off"),
                    ("status", "Setup needed"),
                    ("owner", "Personal"),
                    ("installation", ""),
                    ("pool", "Choose explicitly"),
                    ("repositories", ""),
                ]),
            ),
        ]
        .into_iter()
        .collect();
        let shortcuts = [
            ("launcher", "Agent launcher", "Ctrl/⌘+E"),
            ("sidebar", "Left sidebar", "N"),
            ("panel", "Selected agent panel", "M"),
            ("goal", "New goal", "G"),
            ("create", "Create agent", "C"),
            ("settings", "Settings fallback", "Escape"),
        ]
        .into_iter()
        .map(|(id, label, binding)| Shortcut {
            id: id.into(),
            label: label.into(),
            binding: binding.into(),
            default: binding.into(),
        })
        .collect();
        let integrations = [("http", "HTTP", Some(EditorKind::Http)), ("mcp", "MCP", Some(EditorKind::Mcp)),
            ("schedule", "Schedule", Some(EditorKind::Schedule)), ("watcher", "Watcher", Some(EditorKind::Watcher)),
            ("webhook", "Webhook", None)].into_iter().map(|(id, kind, editor)| InventoryItem {
                id: id.into(), name: format!("Example {kind}"), description: format!("Local {kind} definition for visual review."),
                kind: kind.into(), status: if id == "watcher" { "Unattached · 14-day grace".into() } else { "Configured · not verified".into() },
                origin: "Example agent".into(), agents: if id == "watcher" { Vec::new() } else { vec![("example-agent".into(), "Example agent".into())] },
                details: vec![("Delivery".into(), if id == "watcher" { "No delivery target".into() } else { "Fixture only · no runtime traffic".into() })],
                instructions: None, files: Vec::new(), editor,
                modification_route: if id == "webhook" { "Ask the owning authorized agent to modify this definition. No webhook editor is available.".into() }
                    else { "Opens the same authorized editor used by agent Loadout.".into() },
            }).collect();
        let inventories = vec![
            Inventory { category: Category::Integrations, state: LoadState::Ready, query: String::new(), kind: String::new(), association: String::new(), origin: String::new(), status: String::new(), selected: None, items: integrations },
            Inventory { category: Category::Skills, state: LoadState::Ready, query: String::new(), kind: String::new(), association: String::new(), origin: String::new(), status: String::new(), selected: None,
                items: vec![InventoryItem { id: "example-skill".into(), name: "Example skill".into(), description: "A shared skill definition.".into(), kind: "Skill".into(), status: "Saved".into(), origin: "Canvas member".into(), agents: Vec::new(), details: vec![("Scope".into(), "Shared definition".into())], instructions: Some("Verify the result before handing off.".into()), files: vec![("reference.md".into(), "Supporting reference fixture.".into())], editor: Some(EditorKind::Skill), modification_route: "Any Canvas member can open the shared skill editor. Changes affect all linked uses; inventory remains read-only.".into() }] },
            Inventory { category: Category::GeneratedTools, state: LoadState::Unavailable, query: String::new(), kind: String::new(), association: String::new(), origin: String::new(), status: String::new(), selected: None, items: Vec::new() },
        ];
        Self {
            data: SettingsData {
                open: false, category: Category::General, role: Role::Admin, query: String::new(), highlight: None,
                load: LoadState::Ready, forms, close_guard: false, feedback: FeedbackState::Idle, notice: None,
                reduce_motion: false, desktop_alerts: false, alert_permission: "Permission not requested".into(),
                email: "preview@example.invalid".into(), verification: "Email delivery not configured · No verified claim".into(),
                timezone: "Automatic · Device timezone".into(), identity: "fixture-user-stable-id".into(), sign_in_methods: vec!["Local password".into()], shortcuts, shortcut_conflict: None,
                users: vec![UserAccess { id: "fixture-user".into(), name: "Preview user".into(), role: Role::Admin, status: "Active".into(), last_admin: true }, UserAccess { id: "fixture-member".into(), name: "Example member".into(), role: Role::Member, status: "Active".into(), last_admin: false }], invitation: None,
                providers: vec![ProviderConnection { id: "fixture-provider".into(), name: "Local fixture".into(), status: "Unverified".into(), reachability: "Not checked".into(), authentication: "Keyless · No credential to verify".into(), discovery: "Unavailable · Manual model ID".into(), credential_source: "None".into(), configurations: vec!["Fixture configuration · Not a deployed model".into()], impact: "Fixture configuration → normal tier. Live assignments are not loaded.".into() }],
                configurations: vec![("fixture-config".into(), "Fixture configuration · Not deployed".into())], model_efforts: vec!["Off".into(), "Low".into(), "Medium".into(), "High".into()],
                search_credentials: vec![("Tavily".into(), "Configured · Unverified".into(), "Saturn-stored".into()), ("Exa".into(), "Not configured".into(), "No source".into())],
                repository_grants: vec![("fixture-grant".into(), "Example agent".into(), "example/repository".into())],
                tiers: vec![("cheap".into(), "cheap".into()), ("normal".into(), "normal".into()), ("powerful".into(), "powerful".into())],
                hosts: vec![HostGrant { host: "nas.example.invalid".into(), agent_id: "example-agent".into(), agent_name: "Example agent".into(), addresses: vec!["192.0.2.10 (documentation fixture)".into()], approved_at: "Example approval date".into() }], inventories,
                base_instructions: "Read-only base reference fixture. This is not the full effective per-agent prompt.".into(),
                paused: false, concurrency: "4".into(), cleanup: true, cleanup_days: "30".into(), browser_connection: "Connected · Fixture".into(), rtk_estimate: None,
                deleted_agents: vec![("deleted-tree".into(), "Example spawn tree · 89 days remaining".into())],
                confirmation: None, protected_request: None, tool_approval: tool_approval_fixture(),
            }, outcome: SaveOutcome::Success, archive_result: "valid".into(), scenario: "ready".into(), editor_request: None, pending_shortcut: None, signout_pending: false, pending_immediate: None,
        }
    }
}

fn tool_approval_fixture() -> ToolApprovalData {
    ToolApprovalData {
        loaded: true,
        mode: "auto".into(),
        rules: Some(RuleRows {
            allow: ["ls", "pwd", "cat", "git status"]
                .map(String::from)
                .to_vec(),
            allow_tools: Vec::new(),
            deny: vec![r"rm\s+-rf\s+/".into()],
        }),
        layer_enabled: true,
        layer_model: CHEAP_MODEL.into(),
        judge_instructions: Some(String::new()),
        cheap_label: "Fixture cheap model".into(),
        models: vec![(
            "Fixture provider".into(),
            vec![("fixture-model-not-deployed".into(), "Fixture model".into())],
        )],
        cutoffs: JevCutoffs::defaults(true),
        jev_key: true,
        summary: Some(
            "Jev scores each call; the LLM settles uncertain ones and explains blocks.".into(),
        ),
        decisions: DecisionsView::Ready(vec![
            DecisionView {
                id: "fixture-block".into(),
                blocked: true,
                tool: "bash".into(),
                summary: "rm -rf ~/example".into(),
                reason: "Deletes files outside the workspace.".into(),
                detail: "llm · 2m ago".into(),
            },
            DecisionView {
                id: "fixture-allow".into(),
                blocked: false,
                tool: "bash".into(),
                summary: "cargo test".into(),
                reason: "Runs the project's tests.".into(),
                detail: "jev · p=0.04 · 5m ago".into(),
            },
        ]),
        ..Default::default()
    }
}

impl SettingsFixture {
    fn feedback(&mut self, message: &str) {
        self.data.feedback = FeedbackState::Error(message.into());
    }
    fn notice(&mut self, message: &str) {
        self.data.feedback = FeedbackState::Idle;
        self.data.notice = Some(message.into());
    }
    fn saved(&mut self) {
        self.data.notice = None;
        self.data.feedback = match self.outcome {
            SaveOutcome::Failure => {
                FeedbackState::Error("Save failed. Previous value retained.".into())
            }
            SaveOutcome::Saving => FeedbackState::Saving,
            _ => FeedbackState::Saved,
        };
    }
    fn can_write(&self, id: FormId) -> bool {
        id == FormId::Account || self.data.role == Role::Admin
    }
    fn apply(&mut self, id: FormId) {
        if !self.can_write(id) {
            return;
        }
        let draft = self.data.form(id);
        if !draft.dirty() || draft.state == EditorState::Conflict || draft.state.is_busy() {
            return;
        }
        let error = self.validation_error(id, &draft);
        if let Some(error) = error {
            self.data.forms.get_mut(&id).unwrap().state = EditorState::Failed(error);
            return;
        }
        let form = self.data.forms.get_mut(&id).unwrap();
        match self.outcome {
            SaveOutcome::Success => form.commit(),
            SaveOutcome::Failure => {
                form.state = EditorState::Failed("Save failed. Draft kept.".into())
            }
            SaveOutcome::Conflict => form.state = EditorState::Conflict,
            SaveOutcome::Saving => form.state = EditorState::Saving,
        }
        if id == FormId::Tier && self.outcome == SaveOutcome::Success {
            let form = self.data.form(id);
            if let Some(tier) = self
                .data
                .tiers
                .iter_mut()
                .find(|(id, _)| id == &form.value("id"))
            {
                tier.1 = form.value("name");
            } else {
                self.data.tiers.push((form.value("id"), form.value("name")));
            }
        }
    }
    fn validation_error(&self, id: FormId, draft: &FormDraft) -> Option<String> {
        let error = match id {
            FormId::Account if draft.value("name").trim().is_empty() => "Enter a display name.",
            FormId::Tier if draft.value("name").trim().is_empty() => "Enter a tier name.",
            FormId::Tier
                if self.data.tiers.iter().any(|(id, name)| {
                    id != &draft.value("id")
                        && name.eq_ignore_ascii_case(draft.value("name").trim())
                }) =>
            {
                "A tier already has that name."
            }
            FormId::Tier
                if draft.value("fallback") == "Choose tier"
                    && draft.value("fallback-tier") == draft.value("id") =>
            {
                "A tier cannot fall back to itself."
            }
            FormId::Tier
                if draft.value("fallback") == "Inherit Canvas default"
                    && draft.value("canvas-fallback") == draft.value("id") =>
            {
                "Inherited fallback must be a different tier."
            }
            FormId::Model => {
                if draft.value("model").trim().is_empty() {
                    return Some("Enter a model ID.".into());
                }
                let parsed = serde_json::from_str::<serde_json::Value>(&draft.value("options"));
                let Ok(serde_json::Value::Object(options)) = parsed else {
                    return Some("Provider options must be a JSON object.".into());
                };
                if options.keys().any(|key| {
                    matches!(
                        key.to_lowercase().as_str(),
                        "model"
                            | "effort"
                            | "reasoning_effort"
                            | "api_key"
                            | "credential"
                            | "authorization"
                            | "password"
                            | "token"
                    )
                }) {
                    return Some(
                        "Options cannot override credentials, model or reasoning effort.".into(),
                    );
                }
                let positive = |key: &str, inherited: u64| -> Result<u64, String> {
                    let value = draft.value(key);
                    if value.is_empty() {
                        Ok(inherited)
                    } else {
                        value
                            .parse::<u64>()
                            .ok()
                            .filter(|value| *value > 0)
                            .ok_or_else(|| format!("{key} must be positive."))
                    }
                };
                let budget = match positive("budget", 32000) {
                    Ok(value) => value,
                    Err(error) => return Some(error),
                };
                let threshold = match positive("threshold", 24000) {
                    Ok(value) => value,
                    Err(error) => return Some(error),
                };
                let retention = match positive("retention", 20) {
                    Ok(value) => value,
                    Err(error) => return Some(error),
                };
                if draft
                    .value("reported-limit")
                    .parse::<u64>()
                    .is_ok_and(|limit| budget > limit)
                {
                    return Some("Budget exceeds the provider-reported limit.".into());
                }
                if threshold >= budget || retention > 100 {
                    return Some(
                        "Threshold must be below context budget; retention must be 1–100%.".into(),
                    );
                }
                return None;
            }
            FormId::Search
                if draft.value("primary") != "Off"
                    && !self
                        .data
                        .search_credentials
                        .iter()
                        .any(|(name, status, _)| {
                            name == &draft.value("primary") && status.starts_with("Configured")
                        }) =>
            {
                "Needs credential configuration. No fallback used."
            }
            FormId::Search
                if draft.value("primary") != "Off"
                    && draft.value("primary") == draft.value("fallback") =>
            {
                "Search fallback must be a different provider."
            }
            FormId::Search
                if draft.value("fallback") != "None"
                    && !self
                        .data
                        .search_credentials
                        .iter()
                        .any(|(name, status, _)| {
                            name == &draft.value("fallback") && status.starts_with("Configured")
                        }) =>
            {
                "Fallback provider is not configured."
            }
            FormId::Github
                if draft.value("mode") == "App" && draft.value("pool") == "Choose explicitly" =>
            {
                "Choose all installed repositories or a selected subset explicitly."
            }
            FormId::Provider
                if draft.value("replacement").starts_with("Apply unverified") && !self.data.providers.iter().any(|provider| provider.authentication.starts_with("Unsupported")) =>
            { "Unverified replacement requires an unsupported auth check. Failed or unchecked authentication cannot be overridden." }
            FormId::Provider
                if draft.value("replacement").starts_with("Apply unverified")
                    && self
                        .data
                        .providers
                        .iter()
                        .any(|provider| provider.authentication == "Failed") =>
            {
                "Authentication failed. Existing credential retained."
            }
            _ => return None,
        };
        Some(error.into())
    }
    fn shortcut(&mut self, id: String, binding: String) {
        if protected_shortcut(&binding) {
            self.feedback("Protected browser shortcut unavailable.");
            return;
        }
        if let Some(occupied) = self.data.shortcuts.iter().find(|item| {
            item.id != id && !binding.is_empty() && item.binding.eq_ignore_ascii_case(&binding)
        }) {
            self.data.shortcut_conflict = Some((id.clone(), occupied.id.clone()));
            self.pending_shortcut = Some((id, binding));
            return;
        }
        if self.outcome != SaveOutcome::Failure && self.outcome != SaveOutcome::Saving {
            if let Some(item) = self.data.shortcuts.iter_mut().find(|item| item.id == id) {
                item.binding = binding;
            }
        }
        self.saved();
    }
    pub fn open_editor(&mut self, request: EditorRequest) {
        self.editor_request = Some(request);
        self.dispatch(SettingsIntent::Close);
    }
    pub fn take_ready_editor_request(&mut self) -> Option<EditorRequest> {
        if self.data.open {
            None
        } else {
            self.editor_request.take()
        }
    }
    pub fn dispatch(&mut self, intent: SettingsIntent) {
        use SettingsIntent::*;
        let resets_pending_form = match &intent {
            Reset(id) | Reload(id) => self.data.form(*id).state.is_busy(),
            ResetContextOverrides => self.data.form(FormId::Model).state.is_busy(),
            _ => false,
        };
        if resets_pending_form || (self.data.saving() && matches!(&intent, DiscardAndClose)) {
            return;
        }
        let immediate = matches!(
            &intent,
            ReduceMotion(_)
                | DesktopAlerts(_)
                | UserRole(_, _)
                | RevokeUser(_)
                | Invite
                | ResetPassword(_)
                | RevokeHost(_, _)
                | RevokeRepository(_)
                | Pause(_)
                | Concurrency(_)
                | Cleanup(_)
                | CleanupDays(_)
                | Recover(_)
                | Shortcut(_, _)
                | ResetShortcut(_)
                | ReassignShortcut
        );
        if immediate && self.outcome != SaveOutcome::Success {
            match self.outcome {
                SaveOutcome::Saving => {
                    self.pending_immediate = Some(intent);
                    self.data.feedback = FeedbackState::Saving;
                }
                SaveOutcome::Conflict => {
                    self.feedback("Changed elsewhere. Previous value retained.")
                }
                _ => self.feedback("Save failed. Previous value retained."),
            }
            return;
        }
        let admin = self.data.role == Role::Admin;
        match intent {
            Open => {
                self.data.open = true;
                self.data.category = Category::General;
                self.data.query.clear();
                self.data.highlight = None;
                self.data.close_guard = false;
                self.editor_request = None;
            }
            Navigate(category) => {
                self.data.category = category;
                self.data.query.clear();
                self.data.highlight = None;
            }
            Search(query) => self.data.query = query,
            SearchResult(category, id) => {
                self.data.category = category;
                self.data.highlight = Some(id);
                self.data.query.clear();
            }
            Close | SignOut => {
                self.signout_pending = matches!(intent, SignOut);
                if self.data.dirty() || self.data.saving() {
                    self.data.close_guard = true;
                } else {
                    self.data.open = false;
                    if self.signout_pending {
                        self.notice("Signed out · Local fixture only");
                    }
                }
            }
            KeepEditing => {
                self.data.close_guard = false;
                self.signout_pending = false;
                self.editor_request = None;
            }
            DiscardAndClose => {
                for form in self.data.forms.values_mut() {
                    form.reset();
                }
                self.data.open = false;
                self.data.close_guard = false;
            }
            Edit(id, key, value) if self.can_write(id) => {
                if let Some(form) = self
                    .data
                    .forms
                    .get_mut(&id)
                    .filter(|form| !form.state.is_busy())
                {
                    form.edit(key, value);
                }
            }
            Apply(id) => self.apply(id),
            Reset(id) | Reload(id) if self.can_write(id) => {
                if let Some(form) = self.data.forms.get_mut(&id) {
                    form.reset();
                }
            }
            ResetContextOverrides if admin => {
                for key in ["budget", "threshold", "retention"] {
                    self.data
                        .forms
                        .get_mut(&FormId::Model)
                        .unwrap()
                        .edit(key.into(), String::new());
                }
            }
            ReduceMotion(value) => {
                if self.outcome != SaveOutcome::Failure && self.outcome != SaveOutcome::Saving {
                    self.data.reduce_motion = value;
                }
                self.saved();
            }
            DesktopAlerts(value) => {
                if self.outcome != SaveOutcome::Failure && self.outcome != SaveOutcome::Saving {
                    self.data.desktop_alerts = value;
                    self.data.alert_permission = if value {
                        "Permission granted · Fixture only"
                    } else {
                        "Disabled"
                    }
                    .into();
                }
                self.saved();
            }
            Shortcut(id, binding) => self.shortcut(id, binding),
            ResetShortcut(id) => {
                if let Some(item) = self.data.shortcuts.iter().find(|item| item.id == id) {
                    self.shortcut(id, item.default.clone());
                }
            }
            CancelShortcut => {
                self.data.shortcut_conflict = None;
                self.pending_shortcut = None;
            }
            ReassignShortcut => {
                if self.outcome == SaveOutcome::Failure || self.outcome == SaveOutcome::Saving {
                    self.saved();
                } else if let (Some((id, binding)), Some((_, occupied))) = (
                    self.pending_shortcut.take(),
                    self.data.shortcut_conflict.take(),
                ) {
                    for item in &mut self.data.shortcuts {
                        if item.id == occupied {
                            item.binding.clear();
                        }
                        if item.id == id {
                            item.binding = binding.clone();
                        }
                    }
                    self.saved();
                }
            }
            UserRole(id, role) if admin => {
                if let Some(user) = self
                    .data
                    .users
                    .iter_mut()
                    .find(|user| user.id == id && !user.last_admin)
                {
                    user.role = role;
                }
                self.saved();
            }
            RevokeUser(id) if admin => {
                if let Some(user) = self
                    .data
                    .users
                    .iter_mut()
                    .find(|user| user.id == id && !user.last_admin)
                {
                    user.status = "Access revoked · Identity/history retained".into();
                }
                self.saved();
            }
            Invite if admin => {
                self.data.invitation =
                    Some("https://invitation.example.invalid/single-use-fixture".into());
                self.saved();
            }
            ResetPassword(_) if admin => {
                self.data.invitation =
                    Some("https://recovery.example.invalid/one-time-fixture".into());
                self.saved();
            }
            ProtectedRequest(request) if admin || self.data.category.personal() => {
                self.data.protected_request = Some(request)
            }
            DismissProtectedRequest => self.data.protected_request = None,
            AddProvider if admin && !self.data.form(FormId::Provider).state.is_busy() => {
                let form = self.data.forms.get_mut(&FormId::Provider).unwrap();
                form.edit("name".into(), "New connection".into());
            }
            SelectProvider(_) if admin => self.data.highlight = Some("provider".into()),
            CheckProvider(_) if admin => {
                if let Some(provider) = self.data.providers.first_mut() {
                    provider.reachability = "Reachable · Fixture".into();
                    provider.authentication = "Unsupported auth check · Unverified".into();
                    provider.status = "Unverified".into();
                }
            }
            RefreshModels(_) if admin => self.feedback(
                "Discovery unavailable. Saved configurations retained; enter model ID manually.",
            ),
            SelectTier(id) => {
                if self.data.form(FormId::Tier).dirty() {
                    self.feedback("Apply or Reset this tier draft before selecting another tier.");
                } else if let Some((_, name)) =
                    self.data.tiers.iter().find(|(tier_id, _)| tier_id == &id)
                {
                    let form = self.data.forms.get_mut(&FormId::Tier).unwrap();
                    form.values.insert("id".into(), id);
                    form.values.insert("name".into(), name.clone());
                    form.saved = form.values.clone();
                }
            }
            AddTier if admin => {
                let form = self.data.forms.get_mut(&FormId::Tier).unwrap();
                if !form.dirty() {
                    form.edit("id".into(), "custom".into());
                    form.edit("name".into(), "New tier".into());
                }
            }
            InventorySearch(query) => {
                if let Some(inventory) = self
                    .data
                    .inventories
                    .iter_mut()
                    .find(|item| item.category == self.data.category)
                {
                    inventory.query = query;
                }
            }
            InventoryFilter(key, value) => {
                if let Some(inventory) = self
                    .data
                    .inventories
                    .iter_mut()
                    .find(|item| item.category == self.data.category)
                {
                    match key.as_str() {
                        "kind" => inventory.kind = value,
                        "association" => inventory.association = value,
                        "origin" => inventory.origin = value,
                        "status" => inventory.status = value,
                        _ => (),
                    }
                }
            }
            InventorySelect(id) => {
                if let Some(inventory) = self
                    .data
                    .inventories
                    .iter_mut()
                    .find(|item| item.category == self.data.category)
                {
                    inventory.selected = id;
                }
            }
            RevokeHost(host, agent) if admin => {
                self.data
                    .hosts
                    .retain(|grant| grant.host != host || grant.agent_id != agent);
                self.saved();
            }
            RevokeRepository(id) if admin => {
                self.data
                    .repository_grants
                    .retain(|(grant, _, _)| grant != &id);
                self.saved();
            }
            Pause(value) if admin => {
                self.data.paused = value;
                self.saved();
            }
            Concurrency(value) if admin => {
                if value.parse::<usize>().is_ok_and(|value| value > 0) {
                    self.data.concurrency = value;
                    self.saved();
                } else {
                    self.feedback("Concurrency must be at least 1. Use Pause to stop dispatch.");
                }
            }
            Cleanup(value) if admin => {
                self.data.cleanup = value;
                self.saved();
            }
            CleanupDays(value) if admin => {
                if value.parse::<usize>().is_ok_and(|value| value > 0) {
                    self.data.cleanup_days = value;
                    self.saved();
                } else {
                    self.feedback("Enter a positive number of idle days.");
                }
            }
            Export if admin => {
                let message =
                    "Local export fixture prepared · Database only; no files or encryption key";
                if let Some(confirm) = &mut self.data.confirmation {
                    confirm.notice = Some(message.into());
                } else {
                    self.notice(message);
                }
            }
            Recover(id) if admin => {
                self.data.deleted_agents.retain(|(agent, _)| agent != &id);
                self.notice("Spawn tree restored · Work stopped, ended Asks stay ended. Automation not restored.");
            }
            Danger(kind) if admin || kind == DangerKind::ResetShortcuts => {
                let replacements = if kind == DangerKind::RemoveProvider {
                    Vec::new()
                } else if kind == DangerKind::DeleteTier {
                    self.data
                        .tiers
                        .iter()
                        .filter(|(id, _)| id != &self.data.form(FormId::Tier).value("id"))
                        .cloned()
                        .collect()
                } else {
                    vec![("Off".into(), "Off / None".into())]
                };
                self.data.confirmation = Some(Confirmation {
                    kind,
                    acknowledged: false,
                    replacement: String::new(),
                    replacements,
                    archive: String::new(),
                    validated: false,
                    error: None,
                    notice: None,
                });
            }
            Acknowledge(value) => {
                if let Some(confirm) = &mut self.data.confirmation {
                    confirm.acknowledged = value;
                }
            }
            Replacement(value) => {
                if let Some(confirm) = &mut self.data.confirmation {
                    confirm.replacement = value;
                }
            }
            ChooseArchive => {
                if let Some(confirm) = &mut self.data.confirmation {
                    confirm.archive = format!("{}-database-fixture.tar.gz", self.archive_result);
                    confirm.validated = false;
                    confirm.error = None;
                }
            }
            ValidateArchive => {
                if let Some(confirm) = &mut self.data.confirmation {
                    confirm.validated =
                        !confirm.archive.is_empty() && !confirm.archive.starts_with("invalid");
                    confirm.error = if confirm.validated {
                        None
                    } else {
                        Some("Archive validation failed. Existing Canvas unchanged.".into())
                    };
                }
            }
            ConfirmDanger => self.confirm_danger(),
            CancelDanger => self.data.confirmation = None,
            RetryLoad => {
                self.data.load = LoadState::Ready;
                for inventory in &mut self.data.inventories {
                    if inventory.state != LoadState::Unavailable {
                        inventory.state = LoadState::Ready;
                    }
                }
            }
            ToolApproval(intent) => self.tool_approval(intent),
            _ => (),
        }
        self.refresh_context();
        let admins = self
            .data
            .users
            .iter()
            .filter(|user| user.role == Role::Admin && user.status == "Active")
            .count();
        for user in &mut self.data.users {
            user.last_admin = admins == 1 && user.role == Role::Admin && user.status == "Active";
        }
        if !self.data.dirty() && !self.data.saving() {
            self.data.close_guard = false;
        }
    }
    fn tool_approval(&mut self, intent: ToolApprovalIntent) {
        use ToolApprovalIntent::*;
        if self.data.role != Role::Admin
            && !matches!(intent, Reload | RefreshDecisions | OpenProviders)
        {
            return;
        }
        let data = &mut self.data.tool_approval;
        match intent {
            Reload | Discard => *data = tool_approval_fixture(),
            OpenProviders => self.data.category = Category::Models,
            RefreshDecisions => {}
            Save => {
                data.status = FormStatus {
                    note: Some("Saved to the local fixture only.".into()),
                    ..Default::default()
                };
            }
            edit => {
                match edit {
                    Mode(mode) => data.mode = mode,
                    LayerEnabled(enabled) => {
                        if enabled != data.layer_enabled {
                            data.cutoffs = data.cutoffs.after_toggle(enabled, None);
                        }
                        data.layer_enabled = enabled;
                    }
                    LayerModel(model) => data.layer_model = model,
                    JudgeInstructions(value) => data.judge_instructions = Some(value),
                    Cutoffs(cutoffs) => data.cutoffs = cutoffs.clamped(),
                    RuleAdd(list) => {
                        if let Some(rows) = &mut data.rules {
                            rows.list_mut(list).push(String::new());
                        }
                    }
                    RuleEdit(list, index, value) => {
                        if let Some(slot) = data
                            .rules
                            .as_mut()
                            .and_then(|rows| rows.list_mut(list).get_mut(index))
                        {
                            *slot = value;
                        }
                    }
                    RuleRemove(list, index) => {
                        if let Some(rows) = &mut data.rules {
                            if index < rows.list(list).len() {
                                rows.list_mut(list).remove(index);
                            }
                        }
                    }
                    _ => {}
                }
                data.status = FormStatus {
                    dirty: true,
                    ..Default::default()
                };
            }
        }
    }
    fn confirm_danger(&mut self) {
        let Some(confirm) = self.data.confirmation.clone() else {
            return;
        };
        if !confirm.acknowledged
            || (confirm.kind.needs_replacement()
                && !confirm
                    .replacements
                    .iter()
                    .any(|(value, _)| value == &confirm.replacement))
            || (confirm.kind == DangerKind::RestoreCanvas && !confirm.validated)
        {
            return;
        }
        if self.outcome != SaveOutcome::Success {
            self.data.confirmation.as_mut().unwrap().error =
                Some("Action not completed. No successful result claimed.".into());
            return;
        }
        match confirm.kind {
            DangerKind::StopAll => self.data.paused = true,
            DangerKind::RestoreCanvas => {
                self.data.paused = true;
                if confirm.archive.starts_with("reconnect") {
                    for provider in &mut self.data.providers {
                        provider.status = "Needs reconnection".into();
                        provider.authentication = "Credential unavailable".into();
                    }
                }
            }
            DangerKind::ResetShortcuts => {
                for shortcut in &mut self.data.shortcuts {
                    shortcut.binding = shortcut.default.clone();
                }
            }
            DangerKind::DeleteTier => {
                let id = self.data.form(FormId::Tier).value("id");
                self.data.tiers.retain(|(tier, _)| tier != &id);
                let name = self
                    .data
                    .tiers
                    .iter()
                    .find(|(tier, _)| tier == &confirm.replacement)
                    .map(|(_, name)| name.clone())
                    .unwrap_or_default();
                let form = self.data.forms.get_mut(&FormId::Tier).unwrap();
                form.reset();
                for key in ["id", "default", "canvas-fallback", "fallback-tier"] {
                    if form.value(key) == id {
                        form.values.insert(key.into(), confirm.replacement.clone());
                    }
                }
                form.values.insert("name".into(), name);
                form.saved = form.values.clone();
            }
            DangerKind::RemoveProvider => self.data.providers.clear(),
            DangerKind::RemoveSearchKey => {
                let form = self.data.forms.get_mut(&FormId::Search).unwrap();
                form.values.insert("primary".into(), "Off".into());
                form.values.insert("fallback".into(), "None".into());
                form.commit();
            }
            DangerKind::RemovePat | DangerKind::ForgetApp | DangerKind::UninstallApp => {
                let form = self.data.forms.get_mut(&FormId::Github).unwrap();
                form.values.insert("mode".into(), "Off".into());
                form.commit();
            }
            DangerKind::ClearPending => (),
        }
        self.data.confirmation = None;
        self.notice("Completed · Local fixture only");
    }
    pub fn set_state(&mut self, state: &str) {
        self.scenario = state.into();
        if state == "known-limit" {
            let form = self.data.forms.get_mut(&FormId::Model).unwrap();
            form.values.insert("reported-limit".into(), "64000".into());
            form.saved.insert("reported-limit".into(), "64000".into());
        }
        self.data.load = match state {
            "loading" => LoadState::Loading,
            "failure" => {
                LoadState::Failed("Could not load settings. No values were replaced.".into())
            }
            _ => LoadState::Ready,
        };
        if state == "reconnect" {
            for provider in &mut self.data.providers {
                provider.status = "Needs reconnection".into();
                provider.authentication = "Credential unavailable".into();
            }
            self.data.browser_connection = "Reconnecting · This browser".into();
        }
        for inventory in &mut self.data.inventories {
            if inventory.category == Category::GeneratedTools {
                continue;
            }
            inventory.state = match state {
                "inventory-failure" => {
                    LoadState::Failed("Inventory could not be loaded. Count unavailable.".into())
                }
                "inventory-loading" => LoadState::Loading,
                _ => LoadState::Ready,
            };
            if state == "empty" {
                inventory.items.clear();
                inventory.selected = None;
            }
        }
    }
    fn refresh_context(&mut self) {
        let form = self.data.forms.get_mut(&FormId::Model).unwrap();
        let number = |key: &str, inherited: u64| {
            form.saved
                .get(key)
                .and_then(|value| value.parse::<u64>().ok())
                .unwrap_or(inherited)
        };
        let budget = number("budget", 32000);
        let threshold = number("threshold", 24000);
        let retention = number("retention", 20);
        let values = [
            ("budget", format!("{budget} tokens")),
            ("threshold", format!("{threshold} tokens")),
            (
                "retention",
                format!(
                    "{retention}% · {} tokens",
                    (u128::from(threshold) * u128::from(retention)) / 100
                ),
            ),
        ];
        for (key, value) in values {
            let source = if form.saved.get(key).is_some_and(|value| !value.is_empty()) {
                "Configuration override"
            } else {
                "Canvas setting · fixture values"
            };
            for (key, value) in [
                (format!("{key}-effective"), value),
                (format!("{key}-source"), source.into()),
            ] {
                form.saved.insert(key.clone(), value.clone());
                form.values.insert(key, value);
            }
        }
    }
    pub fn fail_save(&mut self) {
        self.outcome = SaveOutcome::Failure;
        if self.pending_immediate.take().is_some() {
            self.feedback("Save failed. Previous value retained.");
        }
        for form in self.data.forms.values_mut() {
            if form.state.is_busy() {
                form.state = EditorState::Failed("Save failed. Draft kept.".into());
            }
        }
        if !self.data.dirty() && !self.data.saving() {
            self.data.close_guard = false;
        }
    }
    pub fn complete_save(&mut self) {
        self.outcome = SaveOutcome::Success;
        if let Some(intent) = self.pending_immediate.take() {
            self.dispatch(intent);
        }
        for form in self.data.forms.values_mut() {
            if form.state == EditorState::Saving {
                form.commit();
            }
        }
        self.refresh_context();
        if !self.data.dirty() && !self.data.saving() {
            self.data.close_guard = false;
        }
    }
}

#[component]
pub fn SettingsPreview(
    #[props(default)] on_editor_request: Option<EventHandler<EditorRequest>>,
) -> Element {
    let mut fixture = use_signal(SettingsFixture::default);
    use_effect(move || {
        if let Some(handler) = on_editor_request {
            let pending = {
                let state = fixture.read();
                if state.data.open {
                    None
                } else {
                    state.editor_request.clone()
                }
            };
            if pending.is_some() {
                let request = fixture.write().take_ready_editor_request();
                if let Some(request) = request {
                    handler.call(request);
                }
            }
        }
    });
    let snapshot = fixture();
    rsx! {
        UiTheme {
            document::Stylesheet { href: asset!("/assets/ui-settings.css") }
            section { class: "ui-gallery-section settings-preview",
                h2 { "Settings · Local fixtures" }
                p { class: "ui-gallery-note", "No runtime connection, storage, sign-in or real credentials. Example configurations are not deployed models or providers." }
                div { class: "settings-preview-controls",
                    label { "Role "
                        select { id: "settings-fixture-role", class: "ui-select", value: if snapshot.data.role == Role::Admin { "admin" } else { "member" }, onchange: move |event| {
                            fixture.write().data.role = if event.value() == "member" { Role::Member } else { Role::Admin };
                        }, option { value: "admin", "Admin" } option { value: "member", "Member" } }
                    }
                    label { "Save outcome "
                        select { id: "settings-fixture-save", class: "ui-select", value: match snapshot.outcome { SaveOutcome::Success => "success", SaveOutcome::Failure => "failure", SaveOutcome::Conflict => "conflict", SaveOutcome::Saving => "saving" }, onchange: move |event| fixture.write().outcome = match event.value().as_str() {
                            "failure" => SaveOutcome::Failure, "conflict" => SaveOutcome::Conflict, "saving" => SaveOutcome::Saving, _ => SaveOutcome::Success,
                        }, option { value: "success", "Success" } option { value: "failure", "Failure" } option { value: "conflict", "Conflict" } option { value: "saving", "Saving" } }
                    }
                    label { "State "
                        select { id: "settings-fixture-state", class: "ui-select", value: snapshot.scenario.clone(), onchange: move |event| fixture.write().set_state(&event.value()),
                            option { value: "ready", "Ready" } option { value: "loading", "Loading" } option { value: "failure", "Load failure" }
                            option { value: "reconnect", "Needs reconnection" } option { value: "known-limit", "Provider limit known" } option { value: "inventory-loading", "Inventory loading" }
                            option { value: "inventory-failure", "Inventory failure" } option { value: "empty", "Empty inventories" }
                        }
                    }
                    label { "Restore archive "
                        select { id: "settings-fixture-archive", class: "ui-select", value: snapshot.archive_result.clone(), onchange: move |event| fixture.write().archive_result = event.value(),
                            option { value: "valid", "Valid" } option { value: "invalid", "Invalid" } option { value: "reconnect", "Credentials unavailable" }
                        }
                    }
                    ActionButton { label: "Complete pending save", onclick: move |_| fixture.write().complete_save() }
                    ActionButton { label: "Fail pending save", onclick: move |_| fixture.write().fail_save() }
                    ActionButton { label: "Reset fixtures", onclick: move |_| fixture.set(SettingsFixture::default()) }
                    ActionButton { label: "Open Settings lane", tone: ButtonTone::Primary, onclick: move |_| fixture.write().dispatch(SettingsIntent::Open) }
                }
                if !snapshot.data.open {
                    if let Some(notice) = snapshot.data.notice.clone() { p { role: "status", "{notice}" } }
                }
                if let Some(request) = snapshot.editor_request.clone().filter(|_| !snapshot.data.open && on_editor_request.is_none()) {
                    aside { class: "settings-preview-handoff", role: "status",
                        h3 { "Gallery handoff · Shared editor" }
                        p { "Destination: {request.kind:?} · {request.item_id}" }
                        p { "Settings emitted EditorRequest. The Loadout lane owns this shared editor. The integrator connects this fixture handoff; no duplicate form is rendered here." }
                    }
                }
                SettingsView { data: snapshot.data.clone(),
                    on_intent: move |intent| fixture.write().dispatch(intent),
                    on_editor_request: move |request| fixture.write().open_editor(request),
                }
            }
        }
    }
}
