use std::collections::{HashMap, HashSet};

use crate::models::WorkstreamInfo;

#[derive(Debug, Clone, PartialEq, Default)]
pub struct WorkstreamState {
    pub workstreams: HashMap<String, WorkstreamInfo>,
}

/// A pending `ask_user` callback from an agent that needs a user response.
#[derive(Debug, Clone, PartialEq)]
pub struct PendingQuestion {
    pub agent_id: String,
    pub agent_title: String,
    pub callback_id: String,
    pub question: String,
    pub options: Vec<String>,
    pub target_user: Option<String>,
    /// Server-side intent hint. `None` for plain `ask_user`. Non-null values
    /// ending in `_credential` (e.g. `integration_credential`, `mcp_credential`,
    /// `watcher_credential`) request a masked-input + lock affordance.
    pub purpose: Option<String>,
    pub created_at: f64,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct AskUserState {
    pub pending: Vec<PendingQuestion>,
    /// Callback ids the user pushed to "answer later" in the in-chat takeover.
    /// Session-scoped (no server concept): a deferred question stays out of the
    /// auto-takeover until a new question arrives or the user reopens it via the
    /// pending banner. Cleared when the question resolves or fails.
    pub deferred: HashSet<String>,
}

/// Optimistic send feedback — messages the user has sent but SSE hasn't echoed yet.
/// Rendered as "Sending..." bubbles at the bottom of chat. Cleared when the
/// matching SSE `message.sent` entry arrives in the drain effect.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct PendingSendsState {
    /// (agent_id, payload_text)
    pub messages: Vec<(String, String)>,
}

/// A file reference observed in some agent's history. Used by the global
/// Files panel to aggregate attachments across agents without re-scanning
/// history every render.
#[derive(Debug, Clone, PartialEq)]
pub struct FileRef {
    pub filename: String,
    pub mime_type: String,
    pub agent_id: String,
    /// History entry timestamp (seconds since epoch, matches `HistoryEntry.created_at`).
    pub created_at: f64,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct FilesState {
    pub files: Vec<FileRef>,
}

impl FilesState {
    /// Insert a file reference if it's not already present. Dedup key is
    /// (filename, agent_id) — filenames are content-addressed SHA prefixes
    /// (`docs/api/http.md`), so the same `(filename, agent_id)` is always the
    /// same physical file. If an existing entry has a later `created_at`
    /// (e.g. the user upload was scanned after a `read_upload` tool response),
    /// keep the smallest one so the panel reflects the original share time.
    pub fn insert_unique(&mut self, file: FileRef) {
        if let Some(existing) = self
            .files
            .iter_mut()
            .find(|f| f.filename == file.filename && f.agent_id == file.agent_id)
        {
            if file.created_at < existing.created_at {
                existing.created_at = file.created_at;
            }
            return;
        }
        self.files.push(file);
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum ToastKind {
    Info,
    Success,
    Error,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Toast {
    pub id: u64,
    pub kind: ToastKind,
    pub message: String,
    pub created_at: f64,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ToastState {
    pub toasts: Vec<Toast>,
    next_id: u64,
}

impl ToastState {
    pub fn push(&mut self, kind: ToastKind, message: impl Into<String>) {
        self.next_id += 1;
        self.toasts.push(Toast {
            id: self.next_id,
            kind,
            message: message.into(),
            created_at: js_sys::Date::now(),
        });
    }

    pub fn remove(&mut self, id: u64) {
        self.toasts.retain(|t| t.id != id);
    }
}

/// Per-agent cache of integration summaries plus a detail cache populated
/// lazily when the user opens an Edit modal. SSE-driven invalidation works
/// like `HistoryStreamState.invalidations`: bumping a counter triggers a
/// refetch in the consuming component.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct IntegrationsState {
    pub summaries: HashMap<String, Vec<crate::models::IntegrationSummary>>,
    pub details: HashMap<String, crate::models::Integration>,
    /// Bumped on `integration.created/.updated/.deleted` events for the agent.
    /// IntegrationsView watches this and re-fetches the summary list.
    pub invalidations: HashMap<String, u64>,
}

impl IntegrationsState {
    pub fn invalidate_agent(&mut self, agent_id: &str) {
        let n = self.invalidations.entry(agent_id.to_string()).or_insert(0);
        *n += 1;
    }

    pub fn put_summaries(
        &mut self,
        agent_id: String,
        list: Vec<crate::models::IntegrationSummary>,
    ) {
        self.summaries.insert(agent_id, list);
    }

    pub fn put_detail(&mut self, integration: crate::models::Integration) {
        self.details.insert(integration.id.clone(), integration);
    }

    pub fn forget(&mut self, int_id: &str) {
        self.details.remove(int_id);
        for list in self.summaries.values_mut() {
            list.retain(|s| s.id != int_id);
        }
    }
}

/// Full-screen image viewer state. `Some(url)` shows the lightbox; `None` hides
/// it. Triggered by clicking a chat-bubble image; cleared by backdrop click or
/// Esc.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct LightboxState {
    pub url: Option<String>,
}

/// GitHub App connection state — the connect-panel state machine. Sourced from
/// Saturn via `GET /auth/github/status` and updated live through
/// `github.connected` / `github.disconnected` / `github.app_provisioned` SSE
/// events. Lifecycle: `NotProvisioned` → (set up) → `Provisioned` → (install) →
/// `Connected`, with `KeyError` as a stuck-but-provisioned branch.
#[derive(Debug, Clone, PartialEq, Default)]
pub enum GithubAuthState {
    /// Before bootstrap fetch has resolved.
    #[default]
    Unknown,
    /// The instance's redirect URLs aren't configured, so neither provisioning
    /// nor install can run — the operator must set them.
    NotConfigured,
    /// URLs are configured but no App exists yet (no manifest row, no config
    /// key). Offer "Set up GitHub".
    NotProvisioned,
    /// A stored App registration exists but its private key won't decrypt with
    /// this instance's credential key — provisioned-but-unusable. Re-provision.
    KeyError,
    /// An App is provisioned (manifest or config) but not yet installed on any
    /// repositories. Offer "Install on repos".
    Provisioned {
        /// `"manifest"` | `"config"` — how the App was provisioned.
        source: Option<String>,
        /// Account the App was created under (manifest only).
        owner_login: Option<String>,
    },
    /// App installed — agents can act on the installed repos.
    Connected {
        /// Account (org/user) the App is installed on.
        account: String,
        /// Bot identity `{slug}[bot]` agents act as.
        bot_login: String,
        /// `"all"` | `"selected"` — how the user scoped the App at install time.
        repository_selection: String,
        connected_by: Option<crate::models::UserRef>,
        /// `"manifest"` | `"config"` — provenance of the resolved App. Only a
        /// `manifest` App can be "forgotten" (deprovisioned) from the UI.
        source: Option<String>,
    },
}
