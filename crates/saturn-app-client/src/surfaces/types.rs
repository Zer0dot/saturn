/// Shared editor destinations supported by the current visual contract.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EditorKind {
    Skill,
    Http,
    Mcp,
    Schedule,
    Watcher,
    Webhook,
}

/// An editor-opening intent, not a grant or a runtime mutation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EditorRequest {
    pub kind: EditorKind,
    pub item_id: String,
    /// Optional agent context for independent agent-only variants.
    pub agent_id: Option<String>,
}
