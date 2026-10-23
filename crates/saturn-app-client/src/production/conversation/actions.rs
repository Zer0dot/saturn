//! Real send/create/upload actions. No bootstrap, connection, or fixture state.
use std::collections::HashMap;

use dioxus::prelude::*;
use saturn_app_client::surfaces::conversation::*;

use super::flow::{Flow, Session, Ticket};
use crate::helpers::files::upload_url;
use crate::models::{
    AgentNode, AgentStatus, CurrentUserState, DraftsState, FileAdd, GraphState, ModelsState,
    PendingSendsState, ProviderKeysState, UiState, UploadStatus,
};
use crate::net::api;

#[derive(Clone)]
pub(super) struct UploadJob {
    pub file: web_sys::File,
    pub serial: u64,
}
pub(super) type UploadFiles = HashMap<(String, usize), UploadJob>;

#[derive(Clone, Copy)]
pub(super) struct Actions {
    pub flow: Signal<Flow>,
    pub drafts: Signal<DraftsState>,
    pub ui: Signal<UiState>,
    pub graph: Signal<GraphState>,
    pub user: Signal<CurrentUserState>,
    pub pending: Signal<PendingSendsState>,
    pub uploads: Signal<UploadFiles>,
    pub provider_keys: Signal<ProviderKeysState>,
    pub models: Signal<ModelsState>,
    pub pending_ids: Signal<HashMap<String, u64>>,
}

impl Actions {
    pub fn session_current(&self, session: &Session) -> bool {
        session.user.is_some()
            && self
                .flow
                .try_peek()
                .is_ok_and(|flow| flow.session == *session)
            && self
                .user
                .try_peek()
                .is_ok_and(|user| user.user.as_ref().map(|user| &user.id) == session.user.as_ref())
    }

    pub fn ticket_current(&self, ticket: &Ticket) -> bool {
        self.session_current(&ticket.session)
            && self.flow.try_peek().is_ok_and(|flow| flow.current(ticket))
    }

    pub fn live(&self) -> bool {
        self.ui.try_peek().is_ok()
            && self.graph.try_peek().is_ok()
            && self.drafts.try_peek().is_ok()
            && self.uploads.try_peek().is_ok()
            && self.pending.try_peek().is_ok()
            && self.pending_ids.try_peek().is_ok()
    }

    pub fn send_capable(&self, key: &str) -> bool {
        self.graph.try_peek().is_ok_and(|graph| {
            graph.nodes.get(key).is_some_and(|node| {
                !matches!(node.status, AgentStatus::Terminated) && !node.id.starts_with("local-")
            })
        })
    }

    fn create_current(&self, ticket: &Ticket) -> bool {
        self.ticket_current(ticket)
            && self.live()
            && self
                .flow
                .try_peek()
                .is_ok_and(|flow| flow.new_key == ticket.key)
            && self.provider_keys.try_peek().is_ok_and(|keys| {
                self.models
                    .try_peek()
                    .is_ok_and(|models| crate::models::can_spawn_agents(&keys, &models))
            })
    }

    fn upload_current(&self, session: &Session, key: &str, local: usize, serial: u64) -> bool {
        self.session_current(session)
            && self.live()
            && self.uploads.try_peek().is_ok_and(|uploads| {
                uploads
                    .get(&(key.to_owned(), local))
                    .is_some_and(|job| job.serial == serial)
            })
            && self.drafts.try_peek().is_ok_and(|drafts| {
                drafts.chat.get(key).is_some_and(|draft| {
                    draft.files.iter().any(|file| {
                        file.local_id == local && file.status == UploadStatus::Uploading
                    })
                })
            })
            && (self.flow.try_peek().is_ok_and(|flow| flow.new_key == key)
                || self.send_capable(key))
    }

    fn cancel_dispatch(mut self, ticket: &Ticket) {
        if self.ticket_current(ticket) && self.live() {
            self.flow.write().finish(
                ticket,
                Some(
                    "Operation cancelled because its owner or capability changed. Draft kept."
                        .into(),
                ),
                false,
            );
        }
    }

    pub fn key(&self) -> String {
        self.ui
            .peek()
            .selected_node
            .clone()
            .unwrap_or_else(|| self.flow.peek().new_key.clone())
    }

    pub fn submit(mut self, key: String) {
        if !self.session_current(&self.flow.peek().session) {
            return;
        }
        if self.flow.peek().busy(&key) {
            return;
        }
        let draft = self
            .drafts
            .peek()
            .chat
            .get(&key)
            .cloned()
            .unwrap_or_default();
        if draft.text.trim().is_empty() && draft.files.is_empty() {
            return;
        }
        if draft
            .files
            .iter()
            .any(|file| matches!(file.status, UploadStatus::Error(_)))
        {
            self.flow
                .write()
                .errors
                .insert(key, "Remove or retry failed uploads before sending.".into());
            return;
        }
        if draft
            .files
            .iter()
            .any(|file| file.status == UploadStatus::Uploading)
        {
            self.flow.write().waiting.insert(key);
            return;
        }
        let create = self.flow.peek().new_key == key;
        if create
            && !crate::models::can_spawn_agents(&self.provider_keys.peek(), &self.models.peek())
        {
            self.ui.write().settings_modal_open = true;
            self.flow.write().errors.insert(
                key,
                "Configure an available model in Settings before creating an agent. Draft kept."
                    .into(),
            );
            return;
        }
        if !create
            && !self.graph.peek().nodes.get(&key).is_some_and(|node| {
                !matches!(node.status, AgentStatus::Terminated) && !node.id.starts_with("local-")
            })
        {
            return;
        }
        let Some(mut ticket) = self.flow.write().begin(&key, create) else {
            return;
        };
        self.flow.write().waiting.remove(&key);
        // Resolve markers exactly once from the captured draft. Unreferenced chips append
        // deterministic markers; the canonical file paths never become browser URLs here.
        let (payload, paths) = super::markers::resolve_markers(&draft.text, &draft.files);
        let priority = draft.is_priority
            && !matches!(
                self.graph.peek().nodes.get(&key).map(|node| &node.status),
                Some(AgentStatus::Executing | AgentStatus::Reconnecting)
            );
        // The controlled composer's working-state label says Queue, so working sends
        // really use the normal inbox endpoint (never a priority-send substitute).
        spawn(async move {
            if create {
                let title: String = draft
                    .text
                    .lines()
                    .find(|line| !line.trim().is_empty())
                    .unwrap_or("New agent")
                    .trim()
                    .chars()
                    .take(64)
                    .collect();
                let Some(created) = super::dispatch::if_current(
                    || self.create_current(&ticket),
                    || api::create_agent(&title, None, None, None),
                )
                .await
                else {
                    self.cancel_dispatch(&ticket);
                    return;
                };
                if !self.ticket_current(&ticket) || !self.live() {
                    return;
                }
                let response = match created {
                    Ok(response) => response,
                    Err(_) => {
                        self.flow.write().finish(&ticket, Some("Could not confirm agent creation. Draft kept; inspect the agent list before retrying.".into()), true);
                        return;
                    }
                };
                let id = response.id;
                let should_select =
                    self.ui.peek().selected_node.is_none() && self.flow.peek().new_key == key;
                // Persist the real identity BEFORE first send. A send failure never creates again.
                self.drafts.write().rekey_node(&key, &id);
                let retained: Vec<_> = self
                    .uploads
                    .peek()
                    .iter()
                    .filter(|((owner, _), _)| owner == &key)
                    .map(|((_, local), file)| (*local, file.clone()))
                    .collect();
                self.uploads.write().retain(|(owner, _), _| owner != &key);
                for (local, file) in retained {
                    self.uploads.write().insert((id.clone(), local), file);
                }
                let mut node = AgentNode::new(id.clone(), title, None, None, None);
                node.model = response.model;
                node.reasoning_effort = response.reasoning_effort;
                node.skill_scout_model = response.skill_scout_model;
                node.skill_scout_reasoning_effort = response.skill_scout_reasoning_effort;
                node.config_loaded = true;
                // A concurrent SSE create may already have the authoritative status.
                self.graph.write().nodes.entry(id.clone()).or_insert(node);
                if !self.flow.write().created(&mut ticket, &id) {
                    return;
                }
                if should_select {
                    self.ui.write().selected_node = Some(id);
                }
            }
            if !self.ticket_current(&ticket) || !self.live() || !self.send_capable(&ticket.key) {
                self.cancel_dispatch(&ticket);
                return;
            }
            if let Some(old) = self.pending_ids.write().remove(&ticket.key) {
                self.pending.write().dismiss(old);
            }
            let executing = self
                .graph
                .peek()
                .nodes
                .get(&ticket.key)
                .is_some_and(|node| {
                    matches!(
                        node.status,
                        AgentStatus::Executing | AgentStatus::Reconnecting
                    )
                });
            let metadata = super::markers::pending_attachment_meta(&paths, &draft.files);
            let send_id = self.pending.write().push_with_attachments(
                ticket.key.clone(),
                payload.clone(),
                priority,
                executing,
                metadata,
            );
            self.pending_ids.write().insert(ticket.key.clone(), send_id);
            let Some(result) = super::dispatch::if_current(
                || self.ticket_current(&ticket) && self.live() && self.send_capable(&ticket.key),
                || async {
                    if priority {
                        api::send_priority_message(&ticket.key, &payload, &paths, None).await
                    } else {
                        api::send_message(&ticket.key, &payload, &paths).await
                    }
                },
            )
            .await
            else {
                self.cancel_dispatch(&ticket);
                return;
            };
            if !self.ticket_current(&ticket) || !self.live() {
                return;
            }
            match result {
                Ok(()) => {
                    let removed = self.drafts.write().clear_chat(&ticket.key);
                    revoke(&removed);
                    self.uploads
                        .write()
                        .retain(|(owner, _), _| owner != &ticket.key);
                    self.pending_ids.write().remove(&ticket.key);
                    self.flow.write().finish(&ticket, None, false);
                }
                Err(_) => {
                    self.pending.write().mark_failed(send_id);
                    self.flow.write().finish(&ticket, Some("Send was not confirmed. Agent and draft kept. Check history before retrying; retry only sends to this agent.".into()), false);
                }
            }
        });
    }

    pub fn upload(mut self, key: String, file: web_sys::File) {
        if !self.session_current(&self.flow.peek().session) {
            return;
        }
        if self.flow.peek().busy(&key) {
            return;
        }
        let name = file.name();
        let size = file.size() as u64;
        let modified = file.last_modified();
        if size > 10 * 1024 * 1024 {
            self.flow
                .write()
                .errors
                .insert(key, "File exceeds the 10 MB upload limit.".into());
            return;
        }
        let mime = file.type_();
        let preview = (mime.starts_with("image/") && !mime.starts_with("image/svg+xml"))
            .then(|| web_sys::Url::create_object_url_with_blob(&file).ok())
            .flatten();
        let added = self
            .drafts
            .write()
            .add_file(&key, name, mime, size, modified, preview.clone());
        match added {
            FileAdd::Existing(_) => {
                if let Some(url) = preview {
                    let _ = web_sys::Url::revoke_object_url(&url);
                }
            }
            FileAdd::Added(local) => {
                self.uploads
                    .write()
                    .insert((key.clone(), local), UploadJob { file, serial: 0 });
                self.retry_upload(key, local);
            }
        }
    }

    pub fn retry_upload(mut self, key: String, local: usize) {
        if !self.session_current(&self.flow.peek().session) {
            return;
        }
        if self.flow.peek().busy(&key) {
            return;
        }
        let Some(job) = self.uploads.peek().get(&(key.clone(), local)).cloned() else {
            return;
        };
        let file = job.file;
        let serial = self.flow.write().serial();
        if let Some(job) = self.uploads.write().get_mut(&(key.clone(), local)) {
            job.serial = serial;
        }
        let session = self.flow.peek().session.clone();
        if let Some(pending) = self
            .drafts
            .write()
            .chat_mut(&key)
            .files
            .iter_mut()
            .find(|file| file.local_id == local)
        {
            pending.status = UploadStatus::Uploading;
        }
        spawn(async move {
            let Some(response) = super::dispatch::if_current(
                || self.upload_current(&session, &key, local, serial),
                || api::upload_file(&file),
            )
            .await
            else {
                return;
            };
            if !self.upload_current(&session, &key, local, serial) {
                return;
            }
            let (status, path) = match response {
                Ok(response) => (UploadStatus::Done, Some(response.path)),
                Err(_) => (
                    UploadStatus::Error("Upload failed. Retry or remove this file.".into()),
                    None,
                ),
            };
            self.drafts.write().set_upload_result(
                &key,
                local,
                &file.name(),
                file.size() as u64,
                file.last_modified(),
                status,
                path,
            );
        });
    }

    pub fn remove_upload(mut self, key: &str, local: usize) {
        if self.flow.peek().busy(key) {
            return;
        }
        if let Some(file) = self.drafts.write().remove_file(key, local) {
            if let Some(url) = file.preview_url {
                let _ = web_sys::Url::revoke_object_url(&url);
            }
        }
        self.uploads.write().remove(&(key.to_owned(), local));
        let marker = super::markers::build_markers_text(&[local]);
        let text = self.drafts.peek().chat_text(key).to_owned();
        if let Some(text) = super::markers::strip_marker(&text, &marker) {
            self.drafts.write().set_chat_text(key, text);
        }
    }
}

pub(super) fn revoke(files: &[crate::models::PendingFile]) {
    for file in files {
        if let Some(url) = &file.preview_url {
            let _ = web_sys::Url::revoke_object_url(url);
        }
    }
}

pub(super) fn draft_attachment(file: &crate::models::PendingFile) -> AttachmentDisplay {
    AttachmentDisplay {
        id: format!("draft-{}", file.local_id),
        name: file.name.clone(),
        detail: format!("{} bytes", file.size_bytes),
        state: match &file.status {
            UploadStatus::Uploading => AttachmentState::Uploading { percent: 0 },
            UploadStatus::Done => AttachmentState::Ready,
            UploadStatus::Error(error) => AttachmentState::Failed(error.clone()),
        },
        image_src: file.preview_url.clone().or_else(|| {
            file.uploaded_path
                .as_ref()
                .filter(|_| {
                    file.mime_type.starts_with("image/")
                        && !file.mime_type.starts_with("image/svg+xml")
                })
                .map(|path| upload_url(path))
        }),
    }
}
