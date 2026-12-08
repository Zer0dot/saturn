//! Binary-only adapter composition contract. No fixture or second transport owner.
use dioxus::prelude::*;
use saturn_app_client::surfaces::shell::{
    HeaderModel, NavigationModel, NeedsYouRow, ShellIntent, SidebarState, StartOperation,
    StartPhase,
};

/// Conversation is the sole owner of selection/request targeting and first send.
/// Slots use real adapter models/handlers; never the fixture controllers.
pub(super) struct ConversationAdapter {
    pub create: CreateControls,
    pub files: Element,
    pub history: Element,
    pub composer: Element,
    pub model_picker_ready: Callback<String, bool>,
    pub overlays: Element,
    pub phase: StartPhase,
    pub operation: StartOperation,
    pub needs_you: Vec<NeedsYouRow>,
    pub on_shell_intent: EventHandler<ShellIntent>,
    pub request_composer_focus: EventHandler<String>,
}

/// Graph projection plus presentation-local state. No callback submission store.
pub(super) struct NavigationAdapter {
    pub navigation: NavigationModel,
    pub header: Option<HeaderModel>,
    pub sidebar: SidebarState,
    /// Canvas switcher beside the wordmark; `None` without a canvas registry.
    pub canvases: Option<Element>,
    pub overlays: Element,
    pub on_shell_intent: EventHandler<ShellIntent>,
}

/// One owner for Settings / per-agent Loadout / shared-editor draft lifecycle.
pub(super) struct ConfigurationAdapter {
    pub slash_skills: Option<(
        String,
        Vec<saturn_app_client::surfaces::conversation::SlashCommand>,
    )>,
    pub resolve_create: Callback<CreateTarget, Option<CreateOptions>>,
    pub on_create_committed: EventHandler<CreateCommitted>,
    pub on_management: EventHandler<super::management::ManagementIntent>,
    pub request_navigation: Callback<ShellIntent, bool>,
    pub loadout: Element,
    pub agent_picker: Element,
    pub overlays: Element,
    pub loadout_open: bool,
    pub reduced_motion: bool,
    pub on_shell_intent: EventHandler<ShellIntent>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct CreateTarget {
    pub user_id: String,
    pub epoch: u64,
    pub new_key: String,
}
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct CreateOptions {
    pub title: Option<String>,
    pub system_prompt: Option<String>,
    pub model: Option<String>,
    /// Symbolic tier binding; exclusive with `model`.
    pub model_tier: Option<String>,
    pub reasoning_effort: Option<String>,
    pub revision: u64,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct CreateCommitted {
    pub target: CreateTarget,
    pub revision: u64,
    pub agent_id: String,
}
#[derive(Clone, PartialEq)]
pub(super) struct CreateControls {
    pub target: Option<CreateTarget>,
    pub pending: bool,
    pub error: Option<String>,
    pub on_create_only: EventHandler<CreateTarget>,
}
