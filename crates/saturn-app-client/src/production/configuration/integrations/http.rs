use super::super::lifecycle::Target;
use super::*;
use crate::{models::AgentStatus, net::api};
use dioxus::prelude::*;
use saturn_app_client::{surfaces::loadout::*, ui::EditorState};

fn empty() -> HttpDraft {
    HttpDraft {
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
fn draft(row: &api::HttpDefinition) -> Option<HttpDraft> {
    let config = &row.config;
    if config.get("kind").and_then(|v| v.as_str()) != Some("http") {
        return None;
    }
    Some(HttpDraft {
        name: row.name.clone(),
        url: config.get("url")?.as_str()?.into(),
        method: config.get("method")?.as_str()?.into(),
        headers: serde_json::to_string_pretty(config.get("headers")?).ok()?,
        body_schema: serde_json::to_string_pretty(config.get("body_schema")?).ok()?,
        tool_name: config.get("tool_name")?.as_str()?.into(),
        description: config.get("tool_description")?.as_str()?.into(),
        auth_kind: config.get("auth_kind")?.as_str()?.into(),
        response_mode: config
            .get("response_mode")
            .and_then(|v| v.as_str())
            .unwrap_or("inline")
            .into(),
        max_response_bytes: config
            .get("max_response_bytes")
            .and_then(|v| v.as_u64())
            .unwrap_or(2_097_152)
            .to_string(),
    })
}

fn body(draft: &HttpDraft) -> Option<serde_json::Value> {
    Some(
        serde_json::json!({ "kind":"http", "name":draft.name, "url":draft.url, "method":draft.method,
            "headers":serde_json::from_str::<serde_json::Value>(&draft.headers).ok()?,
            "body_schema":serde_json::from_str::<serde_json::Value>(&draft.body_schema).ok()?,
            "auth_kind":draft.auth_kind, "tool_name":draft.tool_name, "tool_description":draft.description,
            "response_mode":draft.response_mode, "max_response_bytes":draft.max_response_bytes.parse::<u64>().ok()?,
        }),
    )
}
impl Context {
    fn http_target_live(self, request: &EditorRequest) -> bool {
        request.agent_id.as_ref().is_some_and(|id| {
            self.graph
                .peek()
                .nodes
                .get(id)
                .is_some_and(|node| node.status != AgentStatus::Terminated && !node.is_ephemeral())
        })
    }
    pub(in crate::production::configuration) fn open_http_editor(
        mut self,
        mut request: EditorRequest,
    ) {
        if !self.session_ready() {
            return;
        }
        if !request.item_id.is_empty() {
            let state = self.state.peek();
            if let Some(row) = state
                .integration_inventory
                .iter()
                .find(|r| r.id == request.item_id)
            {
                request.agent_id = row
                    .agents
                    .iter()
                    .find(|id| {
                        self.graph.peek().nodes.get(*id).is_some_and(|node| {
                            node.status != AgentStatus::Terminated && !node.is_ephemeral()
                        })
                    })
                    .cloned();
            }
        }
        if !self.http_target_live(&request) {
            return;
        }
        let creating = request.item_id.is_empty();
        let ticket = {
            let mut state = self.state.write();
            let associations = state
                .integration_inventory
                .iter()
                .find(|r| r.id == request.item_id)
                .map(|r| r.agents.clone())
                .unwrap_or_default();
            let value = EditorDraft::Http(empty());
            state.editor = Some(SharedEditorModel { instance_id:"production-shared-editor".into(), request:request.clone(), title:"HTTP integration".into(), associations,
                baseline:value.clone(), draft:value, scope:EditScope::Shared, baseline_scope:EditScope::Shared,
                mode:if creating {CommitMode::Create} else {CommitMode::Edit}, state:EditorState::Ready,
                readonly:false, loading:!creating, confirm_discard:false, credentials:CredentialStatus::Unavailable,
                connection_status:Some("Credential values are never accepted in this editor. Existing credentials stay unchanged; auth kind is immutable after creation.".into()), next_fire:None,
            });
            state.life.begin_read(editor_target(&request))
        };
        if creating {
            return;
        }
        spawn(async move {
            if !self.valid(&ticket, false) {
                return;
            }
            let response =
                api::fetch_http_definition(request.agent_id.as_deref().unwrap(), &request.item_id)
                    .await;
            if !self.valid(&ticket, false) {
                return;
            }
            let mut state = self.state.write();
            let Some(editor) = state.editor.as_mut().filter(|e| e.request == request) else {
                return;
            };
            editor.loading = false;
            if let Ok(row) = response {
                if let Some(value) = draft(&row) {
                    editor.credentials =
                        match row.config.get("credential_status").and_then(|v| v.as_str()) {
                            Some("set") => CredentialStatus::Configured,
                            Some("missing") => CredentialStatus::Pending,
                            Some("n_a") => CredentialStatus::NotRequired,
                            _ => CredentialStatus::Unavailable,
                        };
                    editor.baseline = EditorDraft::Http(value.clone());
                    editor.draft = EditorDraft::Http(value);
                    return;
                }
            }
            editor.readonly = true;
            editor.state = EditorState::Failed("Could not load the HTTP definition. Close and retry; metadata alone is not an editable configuration.".into());
        });
    }

    pub(in crate::production::configuration) fn save_http(mut self) {
        if !self.session_ready() {
            return;
        }
        let check = self;
        let (request, baseline, value, creating, ticket) = {
            let mut state = self.state.write();
            let Some(editor) = &state.editor else {
                return;
            };
            if !editor.can_apply() || !check.http_target_live(&editor.request) {
                return;
            }
            let (EditorDraft::Http(value), EditorDraft::Http(baseline)) =
                (&editor.draft, &editor.baseline)
            else {
                return;
            };
            let (request, baseline, value, creating) = (
                editor.request.clone(),
                baseline.clone(),
                value.clone(),
                editor.mode == CommitMode::Create,
            );
            let Some(ticket) = state.life.begin_write(editor_target(&request)) else {
                return;
            };
            state.editor.as_mut().unwrap().state = EditorState::Saving;
            (request, baseline, value, creating, ticket)
        };
        spawn(async move {
            let Some(agent) = request.agent_id.as_deref() else {
                return;
            };
            if !self.before_write(&ticket) {
                return;
            }
            if !self.http_target_live(&request) {
                self.http_failed(&ticket, "Agent is no longer writable. Draft retained.");
                return;
            }
            if !creating {
                let current = api::fetch_http_definition(agent, &request.item_id).await;
                if !self.valid(&ticket, true) {
                    return;
                }
                match current.ok().and_then(|row| draft(&row)) {
                    Some(current) if current != baseline && current != value => {
                        let mut state = self.state.write();
                        if let Some(editor) = state.editor.as_mut() {
                            editor.baseline = EditorDraft::Http(current);
                            editor.state = EditorState::Conflict;
                        }
                        state.life.finish_write(&ticket, false);
                        state.sync_dirty();
                        return;
                    }
                    None => {
                        self.http_failed(
                            &ticket,
                            "Could not verify current definition. Draft retained.",
                        );
                        return;
                    }
                    _ => {}
                }
            }
            if !self.before_write(&ticket) || !self.http_target_live(&request) {
                self.http_failed(&ticket, "Agent is no longer writable. Draft retained.");
                return;
            }
            let Some(mut payload) = body(&value) else {
                self.http_failed(&ticket, "Invalid JSON or response limit. Draft retained.");
                return;
            };
            let write = if creating {
                api::create_http_definition(agent, &payload).await
            } else {
                payload.as_object_mut().unwrap().remove("auth_kind");
                payload.as_object_mut().unwrap().remove("name");
                api::save_http_definition(agent, &request.item_id, &value.name, &payload).await
            };
            if !self.valid(&ticket, true) {
                return;
            }
            let result = match write {
                Ok(row) => api::fetch_http_definition(agent, &row.id).await,
                Err(error) => Err(error),
            };
            if !self.valid(&ticket, true) {
                return;
            }
            let Ok(row) = result else {
                if creating {
                    if let Some(editor) = self.state.write().editor.as_mut() {
                        editor.readonly = true;
                    }
                }
                self.http_failed(&ticket, if creating { "Create outcome is uncertain. Draft retained and editor locked to prevent a duplicate create. Close, refresh inventory and verify before starting another create." } else { "Save or canonical refresh failed. Draft retained; retry after verifying current definition." });
                return;
            };
            let Some(value) = draft(&row) else {
                self.http_failed(
                    &ticket,
                    "Canonical HTTP response is unavailable. Draft retained.",
                );
                return;
            };
            let mut state = self.state.write();
            if let Some(editor) = state.editor.as_mut().filter(|e| e.request == request) {
                editor.request.item_id = row.id;
                editor.mode = CommitMode::Edit;
                editor.title = row.name;
                editor.baseline = EditorDraft::Http(value.clone());
                editor.draft = EditorDraft::Http(value);
                editor.state = EditorState::Saved;
            }
            state.life.finish_write(&ticket, true);
            state.sync_dirty();
            drop(state);
            self.load_integration_inventory();
            self.load_agent(agent.to_string(), true);
        });
    }

    fn http_failed(mut self, ticket: &super::super::lifecycle::Ticket, message: &str) {
        if !self.valid(ticket, true) {
            return;
        }
        let mut state = self.state.write();
        if let Some(editor) = state.editor.as_mut() {
            editor.state = EditorState::Failed(message.into());
        }
        state.life.finish_write(ticket, false);
        state.sync_dirty();
    }

    pub(in crate::production::configuration) fn test_http(mut self) {
        if !self.session_ready() {
            return;
        }
        let check = self;
        let (request, ticket) = {
            let mut state = self.state.write();
            let Some(editor) = &state.editor else {
                return;
            };
            if editor.blocked()
                || editor.dirty()
                || editor.mode == CommitMode::Create
                || !check.http_target_live(&editor.request)
            {
                return;
            }
            let request = editor.request.clone();
            let Some(ticket) = state
                .life
                .begin_write(Target::Integration(request.item_id.clone()))
            else {
                return;
            };
            state.editor.as_mut().unwrap().state = EditorState::Saving;
            (request, ticket)
        };
        spawn(async move {
            if !self.before_write(&ticket) {
                return;
            }
            if !self.http_target_live(&request) {
                self.http_failed(&ticket, "Agent is no longer writable. Draft retained.");
                return;
            }
            let result = api::test_http_integration(
                request.agent_id.as_deref().unwrap(),
                &request.item_id,
                None,
            )
            .await;
            if !self.valid(&ticket, true) {
                return;
            }
            let mut state = self.state.write();
            if let Some(editor) = state.editor.as_mut().filter(|e| e.request == request) {
                editor.state = EditorState::Ready;
                editor.connection_status = Some(match result {
                    Ok(response) => format!(
                        "HTTP test {} · status {}. Response bodies are not displayed.",
                        if response.ok { "passed" } else { "failed" },
                        response
                            .status
                            .map(|v| v.to_string())
                            .unwrap_or_else(|| "unavailable".into())
                    ),
                    Err(_) => {
                        "HTTP test failed or was refused. No response body is displayed.".into()
                    }
                });
            }
            state.life.finish_write(&ticket, true);
            state.sync_dirty();
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn complete_http_draft_round_trips_auth_and_private_response_policy() {
        let mut original = empty();
        original.name = "Read private data".into();
        original.url = "https://example.com/data".into();
        original.tool_name = "read_private_data".into();
        original.description = "Read a response".into();
        original.auth_kind = "bot".into();
        original.response_mode = "private_artifact".into();
        original.max_response_bytes = "512".into();
        let mut wire = body(&original).unwrap();
        let object = wire.as_object_mut().unwrap();
        object.remove("name");
        let definition = api::HttpDefinition {
            id: "definition".into(),
            name: original.name.clone(),
            config: wire,
        };
        let decoded = draft(&definition).unwrap();
        assert_eq!(decoded, original);
        assert!(!body(&original)
            .unwrap()
            .to_string()
            .contains("credential_id"));
    }

    #[test]
    fn malformed_response_limits_and_missing_definition_fields_are_not_default_success() {
        let mut original = empty();
        original.max_response_bytes = "unknown".into();
        assert!(body(&original).is_none());
        let definition = api::HttpDefinition {
            id: "bad".into(),
            name: "bad".into(),
            config: serde_json::json!({"kind":"http"}),
        };
        assert!(draft(&definition).is_none());
    }
}
