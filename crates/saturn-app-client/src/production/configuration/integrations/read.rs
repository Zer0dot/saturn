use super::super::lifecycle::Target;
use super::*;
use crate::{models::AgentStatus, net::api};
use dioxus::prelude::*;
use saturn_app_client::{
    surfaces::{
        loadout::{AttachedItem, AttachmentPicker, PickerKind},
        settings::{Category, InventoryItem, LoadState},
    },
    ui::EditorState,
};

impl Context {
    pub(in crate::production::configuration) fn load_integration_inventory(mut self) {
        if !self.session_ready() {
            return;
        }
        let ticket = self
            .state
            .write()
            .life
            .begin_read(Target::Integration("inventory".into()));
        spawn(async move {
            if !self.valid(&ticket, false) {
                return;
            }
            let result = api::fetch_integration_inventory().await;
            if !self.valid(&ticket, false) {
                return;
            }
            let mut state = self.state.write();
            if let Ok(rows) = &result {
                state.integration_inventory = rows.clone();
            }
            let Some(inventory) = state
                .settings
                .inventories
                .iter_mut()
                .find(|i| i.category == Category::Integrations)
            else {
                return;
            };
            match result {
                Ok(rows) => {
                    inventory.items = rows.into_iter().map(|row| {
                        let graph = self.graph.peek();
                        let agents = row.agents.iter().map(|id| (id.clone(), graph.nodes.get(id).map(|a| a.title.clone()).unwrap_or_else(|| id.clone()))).collect::<Vec<_>>();
                        let editable_agent = row.agents.iter().any(|id| graph.nodes.get(id).is_some_and(|node| node.status != AgentStatus::Terminated && !node.is_ephemeral()));
                        let mut details = row.diagnostics;
                        details.extend([("Scope".into(), row.scope), ("Created".into(), row.created_at.to_string())]);
                        if let Some(owner) = row.artifact_owner_id { details.push(("Private-artifact owner".into(), owner)); }
                        InventoryItem {
                            id: row.id, name: row.name, description: format!("{} integration · saved canvas definition", row.kind),
                            kind: row.kind.clone(), status: row.status, origin: format!("{} {}", row.created_by_kind, row.created_by_id),
                            agents, details, instructions: None, files: Vec::new(),
                            editor: (row.editable && editable_agent).then_some(EditorKind::Http),
                            modification_route: if row.editable && !editable_agent { "Attach to a live persistent agent before editing or testing. Global deletion is available independently.".into() }
                            else if row.editable { "Edit the shared HTTP definition; changes affect all attached agents. Credentials remain write-only.".into() }
                            else { "Read-only definition and diagnostics. Authoring this kind remains available through its existing agent tools. Remove an attachment in Loadout or delete the entire definition here.".into() },
                        }
                    }).collect();
                    inventory.state = LoadState::Ready;
                }
                Err(_) => inventory.state = LoadState::Failed("Could not load complete integration inventory. Existing metadata is not proof of current membership. Retry.".into()),
            }
        });
    }

    pub(in crate::production::configuration) fn load_integration_detail(mut self, id: String) {
        if !self.session_ready() {
            return;
        }
        let ticket = self
            .state
            .write()
            .life
            .begin_read(Target::Integration("inventory-detail".into()));
        spawn(async move {
            if !self.valid(&ticket, false) {
                return;
            }
            let result = api::fetch_safe_integration_detail(&id).await;
            if !self.valid(&ticket, false) {
                return;
            }
            let mut state = self.state.write();
            let Some(inventory) =
                state.settings.inventories.iter_mut().find(|i| {
                    i.category == Category::Integrations && i.selected.as_ref() == Some(&id)
                })
            else {
                return;
            };
            let Some(item) = inventory.items.iter_mut().find(|item| item.id == id) else {
                return;
            };
            item.details
                .retain(|(label, _)| !label.starts_with("Detail · "));
            match result {
                Ok(detail) if detail.id == id && detail.kind == item.kind => {
                    item.details.push(("Detail · runtime status".into(), detail.status));
                    for (key, value) in detail.fields {
                        item.details.push((format!("Detail · {key}"), value.as_str().map(str::to_owned).unwrap_or_else(||serde_json::to_string_pretty(&value).unwrap_or_default())));
                    }
                    item.instructions = Some(if detail.content_withheld { "Free-form configuration/diagnostics withheld because credential references could not be safely resolved. Metadata above is still available." } else { "Safe read-only projection. Credential-purpose values, webhook token URLs and private captures are never projected. Text is bounded and known sensitive patterns are redacted; arbitrary user-authored command/prompt text is not universally secret-detected." }.into());
                }
                _ => item.instructions = Some("Safe integration detail is unavailable. Return to all items and reopen to retry; inventory metadata is not a substitute for current detail.".into()),
            }
        });
    }

    pub(in crate::production::configuration) fn open_integration_picker(mut self, id: String) {
        if !self.session_ready() {
            return;
        }
        let ticket = {
            let mut state = self.state.write();
            let Some(draft) = state.agents.get_mut(&id) else {
                return;
            };
            draft.picker = Some(AttachmentPicker {
                kind: PickerKind::Integrations,
                query: String::new(),
                available: Vec::new(),
                loading: true,
                error: None,
            });
            state
                .life
                .begin_read(Target::Integration(format!("picker:{id}")))
        };
        spawn(async move {
            if !self.valid(&ticket, false) {
                return;
            }
            let result = api::fetch_integration_inventory().await;
            if !self.valid(&ticket, false) {
                return;
            }
            let mut state = self.state.write();
            if let Ok(rows) = &result {
                state.integration_inventory = rows.clone();
            }
            let Some(picker) = state
                .agents
                .get_mut(&id)
                .and_then(|d| d.picker.as_mut())
                .filter(|p| p.kind == PickerKind::Integrations)
            else {
                return;
            };
            picker.loading = false;
            match result {
                Ok(rows) => picker.available = rows.into_iter().filter(|row| row.attach_supported && !row.agents.contains(&id) && row.artifact_owner_id.as_ref().is_none_or(|owner| owner == &id))
                    .filter_map(|row| Some(AttachedItem { id: row.id, name: row.name, detail: format!("{} · {}", row.kind, row.status), kind: kind(&row.kind)?, human_pinned: false, paused: false })).collect(),
                Err(_) => picker.error = Some("Could not load attachable integrations. Close and retry. Watcher attachment is not supported by the existing attach operation.".into()),
            }
        });
    }

    pub(in crate::production::configuration) fn attach_integration(
        mut self,
        agent: String,
        id: String,
    ) {
        if !self.session_ready() {
            return;
        }
        let ticket = {
            let mut state = self.state.write();
            let Some(ticket) = state.life.begin_write(Target::Agent(agent.clone())) else {
                return;
            };
            ticket
        };
        spawn(async move {
            if !self.before_write(&ticket) {
                return;
            }
            let result = api::attach_agent_integration(&agent, &id).await;
            if !self.valid(&ticket, true) {
                return;
            }
            let canonical = api::fetch_integrations(&agent).await;
            if !self.valid(&ticket, true) {
                return;
            }
            let success = result.is_ok()
                && canonical
                    .as_ref()
                    .is_ok_and(|rows| rows.iter().any(|row| row.id == id));
            {
                let mut state = self.state.write();
                state.life.finish_write(&ticket, success);
                if let Some(draft) = state.agents.get_mut(&agent) {
                    if success {
                        draft.picker = None;
                        draft.state = EditorState::Saved;
                    } else {
                        draft.notice = Some("Attach or canonical refresh failed. Existing picker is retained; refresh before retrying.".into());
                    }
                }
            }
            if success {
                self.load_agent(agent, true);
                self.load_integration_inventory();
            }
        });
    }
}
