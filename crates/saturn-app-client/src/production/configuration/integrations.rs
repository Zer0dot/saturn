mod communication_grant;
mod http;
mod mutate;
mod read;
mod view;

use super::transport::Context;
pub(super) use communication_grant::{use_communication_grant, CommunicationGrant};
use saturn_app_client::surfaces::{EditorKind, EditorRequest};
pub(super) use view::{Confirmation, InventoryActions};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Mutation {
    Delete(String),
    Detach { agent: String, id: String },
}
impl Mutation {
    fn id(&self) -> &str {
        match self {
            Self::Delete(id) | Self::Detach { id, .. } => id,
        }
    }
    fn target(&self) -> super::lifecycle::Target {
        match self {
            Self::Delete(id) => super::lifecycle::Target::Integration(id.clone()),
            Self::Detach { agent, .. } => super::lifecycle::Target::Agent(agent.clone()),
        }
    }
}

fn kind(value: &str) -> Option<EditorKind> {
    Some(match value {
        "http" => EditorKind::Http,
        "mcp" => EditorKind::Mcp,
        "schedule" => EditorKind::Schedule,
        "watcher" => EditorKind::Watcher,
        "webhook" => EditorKind::Webhook,
        _ => return None,
    })
}

pub(super) fn editor_target(request: &EditorRequest) -> super::lifecycle::Target {
    super::data::editor_target(request)
}
