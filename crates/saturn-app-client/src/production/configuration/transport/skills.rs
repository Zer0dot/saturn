use super::*;

impl Context {
    pub fn load_skills(mut self) {
        if !self.session_ready() {
            return;
        }
        let ticket = {
            let mut state = self.state.write();
            state.life.begin_read(Target::Skill(String::new()))
        };
        spawn(async move {
            if !self.valid(&ticket, false) {
                return;
            }
            let result = api::fetch_skills().await;
            if !self.valid(&ticket, false) {
                return;
            }
            let mut state = self.state.write();
            let Some(inventory) = state
                .settings
                .inventories
                .iter_mut()
                .find(|inventory| inventory.category == Category::Skills)
            else {
                return;
            };
            match result {
                Ok(skills) => {
                    inventory.items = skills
                        .into_iter()
                        .map(|skill| {
                            let graph = self.graph.peek();
                            let agents = skill
                                .associations
                                .iter()
                                .map(|a| {
                                    (
                                        a.agent_id.clone(),
                                        graph
                                            .nodes
                                            .get(&a.agent_id)
                                            .map(|node| node.title.clone())
                                            .unwrap_or_else(|| a.agent_id.clone()),
                                    )
                                })
                                .collect();
                            let details = vec![
                                (
                                    "Scope".into(),
                                    "Shared definition; changes affect all uses".into(),
                                ),
                                ("Created".into(), skill.created_at.to_string()),
                                ("Updated".into(), skill.updated_at.to_string()),
                                (
                                    "Last used".into(),
                                    skill
                                        .last_used_at
                                        .map(|v| v.to_string())
                                        .unwrap_or_else(|| "Never".into()),
                                ),
                                (
                                    "Agent invocable".into(),
                                    (!skill.disable_model_invocation).to_string(),
                                ),
                                ("User invocable".into(), skill.user_invocable.to_string()),
                                ("When to use".into(), skill.when_to_use.unwrap_or_default()),
                                ("Arguments".into(), skill.argument_hint.unwrap_or_default()),
                                (
                                    "Attachment provenance and usage".into(),
                                    skill
                                        .associations
                                        .iter()
                                        .map(|a| {
                                            format!(
                                                "{}: by {} at {}, uses {}, last {}",
                                                a.agent_id,
                                                a.attached_by,
                                                a.attached_at,
                                                a.use_count,
                                                a.last_used_at
                                                    .map(|v| v.to_string())
                                                    .unwrap_or_else(|| "never".into())
                                            )
                                        })
                                        .collect::<Vec<_>>()
                                        .join("; "),
                                ),
                            ];
                            InventoryItem {
                                id: skill.name.clone(),
                                name: skill.name,
                                description: skill.description,
                                kind: "Skill".into(),
                                status: "Available".into(),
                                origin: skill
                                    .created_by_agent_id
                                    .map(|id| format!("Agent {id}"))
                                    .unwrap_or_else(|| "Operator / imported".into()),
                                agents,
                                details,
                                instructions: None,
                                files: Vec::new(),
                                editor: Some(EditorKind::Skill),
                                modification_route: String::new(),
                            }
                        })
                        .collect();
                    inventory.state = LoadState::Ready;
                }
                Err(_) => {
                    inventory.state = LoadState::Failed(
                        "Could not load the shared skill catalog. Try again.".into(),
                    )
                }
            }
            let selected = inventory
                .selected
                .clone()
                .filter(|name| inventory.items.iter().any(|item| &item.id == name));
            inventory.selected = selected.clone();
            drop(state);
            if let Some(name) = selected {
                self.load_skill_detail(name);
            }
        });
    }

    pub(super) fn load_skill_detail(mut self, name: String) {
        if !self.session_ready() {
            return;
        }
        let ticket = self
            .state
            .write()
            .life
            .begin_read(Target::Skill("inventory-detail".into()));
        spawn(async move {
            if !self.valid(&ticket, false) {
                return;
            }
            let result = api::fetch_skill(&name).await;
            let files = if let Ok(detail) = &result {
                read_support_files(&name, &detail.files).await
            } else {
                Vec::new()
            };
            if !self.valid(&ticket, false) {
                return;
            }
            let mut state = self.state.write();
            let Some(inventory) = state
                .settings
                .inventories
                .iter_mut()
                .find(|i| i.category == Category::Skills && i.selected.as_ref() == Some(&name))
            else {
                return;
            };
            let Some(item) = inventory.items.iter_mut().find(|i| i.id == name) else {
                return;
            };
            match result {
                Ok(detail) => { item.instructions = Some(detail.body); item.files = files.into_iter().map(|f| (f.path, f.content)).collect(); }
                Err(_) => item.instructions = Some("Could not read current skill instructions/supporting files. Return to all items and retry.".into()),
            }
        });
    }

    pub(in crate::production::configuration) fn open_skill_fork(mut self, source: String) {
        if !self.session_ready() || self.state.peek().life.any_pending() {
            return;
        }
        self.state.write().skill_fork = Some(SkillFork {
            name: format!("{source}-fork"),
            source,
            error: None,
        });
    }

    pub(in crate::production::configuration) fn edit_skill_fork(mut self, name: String) {
        if let Some(fork) = self.state.write().skill_fork.as_mut() {
            fork.rename(name);
        }
    }

    pub(in crate::production::configuration) fn close_skill_fork(mut self) {
        let mut state = self.state.write();
        if let Some(fork) = &state.skill_fork {
            if !state.life.busy(&fork_target(&fork.source)) {
                state.skill_fork = None;
            }
        }
    }

    /// Copy the dialog's source under its name, then select the copy.
    pub(in crate::production::configuration) fn fork_skill(mut self) {
        if !self.session_ready() {
            return;
        }
        let (fork, ticket) = {
            let mut state = self.state.write();
            let Some(fork) = state.skill_fork.clone() else {
                return;
            };
            if !fork.submittable() {
                return;
            }
            let Some(ticket) = state.life.begin_write(fork_target(&fork.source)) else {
                return;
            };
            if let Some(open) = state.skill_fork.as_mut() {
                open.error = None;
            }
            (fork, ticket)
        };
        spawn(async move {
            if !self.before_write(&ticket) {
                return;
            }
            let result = api::fork_skill(&fork.source, &fork.name).await;
            if !self.valid(&ticket, true) {
                return;
            }
            let mut state = self.state.write();
            state.life.finish_write(&ticket, result.is_ok());
            let error = match result {
                Ok(skill) => {
                    state.skill_fork = None;
                    if let Some(inventory) = state
                        .settings
                        .inventories
                        .iter_mut()
                        .find(|inventory| inventory.category == Category::Skills)
                    {
                        inventory.query.clear();
                        inventory.kind.clear();
                        inventory.association.clear();
                        inventory.origin.clear();
                        inventory.status.clear();
                        inventory.selected = Some(skill.name);
                    }
                    drop(state);
                    self.load_skills();
                    return;
                }
                Err(error) => error,
            };
            if let Some(open) = state.skill_fork.as_mut() {
                if open.source == fork.source {
                    open.fail(&fork.name, error);
                }
            }
        });
    }

    pub fn open_skill_picker(mut self, id: String) {
        if !self.session_ready() {
            return;
        }
        let ticket = {
            let mut state = self.state.write();
            let Some(draft) = state.agents.get_mut(&id) else {
                return;
            };
            draft.picker = Some(AttachmentPicker {
                kind: PickerKind::Skills,
                query: String::new(),
                available: Vec::new(),
                loading: true,
                error: None,
            });
            state.life.begin_read(Target::Skill(format!("picker:{id}")))
        };
        spawn(async move {
            if !self.valid(&ticket, false) {
                return;
            }
            let result = api::fetch_skills().await;
            if !self.valid(&ticket, false) {
                return;
            }
            let mut state = self.state.write();
            let Some(draft) = state.agents.get_mut(&id) else {
                return;
            };
            let attached: Vec<_> = draft.skills.iter().map(|skill| skill.id.clone()).collect();
            let Some(picker) = draft.picker.as_mut() else {
                return;
            };
            picker.loading = false;
            match result {
                Ok(skills) => {
                    picker.available = skills
                        .into_iter()
                        .filter(|skill| !attached.contains(&skill.name))
                        .map(|skill| AttachedItem {
                            id: skill.name.clone(),
                            name: skill.name,
                            detail: skill.description,
                            kind: EditorKind::Skill,
                            human_pinned: false,
                            paused: false,
                        })
                        .collect()
                }
                Err(_) => {
                    picker.error = Some("Could not load available skills. Close and retry.".into())
                }
            }
        });
    }

    pub fn attach_skill(mut self, id: String, name: String, remove: bool) {
        if self
            .graph
            .peek()
            .nodes
            .get(&id)
            .is_none_or(|node| node.status == AgentStatus::Terminated || node.is_ephemeral())
        {
            return;
        }
        if !self.session_ready() {
            return;
        }
        let ticket = {
            let mut state = self.state.write();
            let Some(draft) = state.agents.get(&id) else {
                return;
            };
            if !draft.hydrated {
                return;
            }
            let Some(ticket) = state.life.begin_write(Target::Agent(id.clone())) else {
                return;
            };
            ticket
        };
        spawn(async move {
            if !self.before_write(&ticket) {
                return;
            }
            let write = if remove {
                api::detach_agent_skill(&id, &name).await
            } else {
                api::attach_agent_skill(&id, &name).await
            };
            if !self.valid(&ticket, true) {
                return;
            }
            let result = match write {
                Ok(()) => api::fetch_agent_skills(&id).await,
                Err(error) => Err(error),
            };
            if !self.valid(&ticket, true) {
                return;
            }
            let mut state = self.state.write();
            let success = result
                .as_ref()
                .is_ok_and(|skills| skills.iter().any(|skill| skill.name == name) != remove);
            if let Some(draft) = state.agents.get_mut(&id) {
                if success {
                    draft.skills = result
                        .unwrap()
                        .into_iter()
                        .map(|skill| AttachedItem {
                            id: skill.name.clone(),
                            name: skill.name,
                            detail: skill.description,
                            kind: EditorKind::Skill,
                            human_pinned: skill.attached_by == "user",
                            paused: false,
                        })
                        .collect();
                    draft.picker = None;
                    draft.notice = None;
                    draft.state = EditorState::Saved;
                } else {
                    draft.notice = Some("Skill change or canonical refresh failed. Draft and picker kept; refresh before retrying.".into());
                }
            }
            state.life.finish_write(&ticket, success);
            state.sync_dirty();
        });
    }

    pub fn open_editor(mut self, request: EditorRequest) {
        if !self.session_ready() {
            return;
        }
        if request.kind == EditorKind::Http {
            self.open_http_editor(request);
            return;
        }
        if request.kind != EditorKind::Skill || request.item_id.is_empty() {
            return;
        }
        let ticket = {
            let mut state = self.state.write();
            let ticket = state
                .life
                .begin_read(Target::Skill(request.item_id.clone()));
            let draft = EditorDraft::Skill(SkillDraft {
                body: String::new(),
                files: Vec::new(),
            });
            state.editor = Some(SharedEditorModel {
                instance_id: "production-shared-editor".into(),
                request: request.clone(),
                title: request.item_id.clone(),
                associations: Vec::new(),
                baseline: draft.clone(),
                draft,
                scope: EditScope::Shared,
                baseline_scope: EditScope::Shared,
                mode: CommitMode::Edit,
                state: EditorState::Ready,
                readonly: false,
                loading: true,
                confirm_discard: false,
                credentials: CredentialStatus::NotRequired,
                connection_status: Some(
                    "Shared skill body only. Supporting files are preserved.".into(),
                ),
                next_fire: None,
            });
            ticket
        };
        spawn(async move {
            if !self.valid(&ticket, false) {
                return;
            }
            let result = api::fetch_skill(&request.item_id).await;
            let files = if let Ok(skill) = &result {
                read_support_files(&request.item_id, &skill.files).await
            } else {
                Vec::new()
            };
            if !self.valid(&ticket, false) {
                return;
            }
            let mut state = self.state.write();
            let Some(editor) = state
                .editor
                .as_mut()
                .filter(|editor| editor.request == request)
            else {
                return;
            };
            editor.loading = false;
            match result {
                Ok(skill) => {
                    let draft = EditorDraft::Skill(SkillDraft {
                        body: skill.body,
                        files,
                    });
                    editor.baseline = draft.clone();
                    editor.draft = draft;
                    editor.connection_status = Some(format!(
                        "Shared body only; {} supporting files remain unchanged.",
                        skill.files.len()
                    ));
                }
                Err(_) => {
                    editor.readonly = true;
                    editor.state = EditorState::Failed(
                        "Could not load this skill. Close and reopen to retry.".into(),
                    );
                }
            }
        });
    }

    pub(in crate::production::configuration) fn refresh_skill_editor(
        mut self,
        request: EditorRequest,
    ) {
        if !self.session_ready() {
            return;
        }
        let target = Target::Skill(request.item_id.clone());
        let ticket = {
            let mut state = self.state.write();
            if state.life.busy(&target)
                || state
                    .editor
                    .as_ref()
                    .is_none_or(|editor| editor.request != request || editor.loading)
            {
                return;
            }
            state.life.begin_read(target)
        };
        spawn(async move {
            if !self.valid(&ticket, false) {
                return;
            }
            let result = api::fetch_skill(&request.item_id).await;
            let files = if let Ok(skill) = &result {
                read_support_files(&request.item_id, &skill.files).await
            } else {
                Vec::new()
            };
            if !self.valid(&ticket, false) {
                return;
            }
            let mut state = self.state.write();
            let Some(editor) = state
                .editor
                .as_mut()
                .filter(|editor| editor.request == request)
            else {
                return;
            };
            match result {
                Ok(skill) => {
                    let fresh = EditorDraft::Skill(SkillDraft {
                        body: skill.body,
                        files,
                    });
                    if editor.dirty() && editor.baseline != fresh {
                        editor.baseline = fresh;
                        editor.state = EditorState::Conflict;
                    } else if !editor.dirty() {
                        editor.baseline = fresh.clone();
                        editor.draft = fresh;
                        editor.state = EditorState::Ready;
                    }
                }
                Err(_) => {
                    editor.state = EditorState::Failed(
                        "Could not refresh changed skill. Draft kept; close and reopen to retry."
                            .into(),
                    )
                }
            }
            state.sync_dirty();
        });
    }

    pub fn editor_intent(mut self, request: EditorRequest, intent: EditorIntent) {
        if self
            .state
            .peek()
            .editor
            .as_ref()
            .is_none_or(|editor| editor.request != request)
        {
            return;
        }
        match intent {
            EditorIntent::RequestClose => self.navigate(Destination::CloseEditor),
            EditorIntent::KeepEditing => self.keep_editing(),
            EditorIntent::DiscardAndClose => {
                let target = self
                    .state
                    .peek()
                    .editor
                    .as_ref()
                    .map(|editor| super::super::data::editor_target(&editor.request));
                if let Some(target) = target {
                    self.discard(target);
                }
            }
            EditorIntent::Apply if request.kind == EditorKind::Http => self.save_http(),
            EditorIntent::TestHttp if request.kind == EditorKind::Http => self.test_http(),
            EditorIntent::Field(field, value) if request.kind == EditorKind::Http => {
                let mut state = self.state.write();
                if let Some(editor) = state.editor.as_mut() {
                    if editor.blocked()
                        || (field == EditorField::AuthKind && editor.mode == CommitMode::Edit)
                    {
                        return;
                    }
                    editor.draft.set_field(field, value);
                    if editor.state != EditorState::Conflict {
                        editor.state = EditorState::Ready;
                    }
                }
                state.sync_dirty();
            }
            EditorIntent::Apply => self.save_skill(),
            EditorIntent::Field(EditorField::Body, body) => {
                let mut state = self.state.write();
                if let Some(editor) = state.editor.as_mut() {
                    if editor.blocked() {
                        return;
                    }
                    editor.draft.set_field(EditorField::Body, body);
                    if editor.state != EditorState::Conflict {
                        editor.state = EditorState::Ready;
                    }
                }
                state.sync_dirty();
            }
            EditorIntent::Reset => {
                let mut state = self.state.write();
                if let Some(editor) = state.editor.as_mut() {
                    if editor.blocked() {
                        return;
                    }
                    editor.draft = editor.baseline.clone();
                    editor.state = EditorState::Ready;
                }
                state.sync_dirty();
            }
            _ => {}
        }
    }

    fn save_skill(mut self) {
        if !self.session_ready() {
            return;
        }
        let (name, baseline_body, body, ticket) = {
            let mut state = self.state.write();
            let Some(editor) = &state.editor else {
                return;
            };
            if !editor.can_apply() || editor.scope != EditScope::Shared {
                return;
            }
            let EditorDraft::Skill(draft) = &editor.draft else {
                return;
            };
            let name = editor.request.item_id.clone();
            let EditorDraft::Skill(baseline) = &editor.baseline else {
                return;
            };
            let baseline_body = baseline.body.clone();
            let body = draft.body.clone();
            let Some(ticket) = state.life.begin_write(Target::Skill(name.clone())) else {
                return;
            };
            state.editor.as_mut().unwrap().state = EditorState::Saving;
            (name, baseline_body, body, ticket)
        };
        spawn(async move {
            if !self.before_write(&ticket) {
                return;
            }
            let current = api::fetch_skill(&name).await;
            if !self.valid(&ticket, true) {
                return;
            }
            match current {
                Ok(skill) if skill.body != baseline_body && skill.body != body => {
                    let mut state = self.state.write();
                    if let Some(editor) = state.editor.as_mut() {
                        editor.baseline = EditorDraft::Skill(SkillDraft {
                            body: skill.body,
                            files: Vec::new(),
                        });
                        editor.state = EditorState::Conflict;
                    }
                    state.life.finish_write(&ticket, false);
                    state.sync_dirty();
                    return;
                }
                Err(_) => {
                    let mut state = self.state.write();
                    if let Some(editor) = state.editor.as_mut() {
                        editor.state = EditorState::Failed(
                            "Could not verify current skill body. Draft kept; try again.".into(),
                        );
                    }
                    state.life.finish_write(&ticket, false);
                    state.sync_dirty();
                    return;
                }
                _ => {}
            }
            if !self.before_write(&ticket) {
                return;
            }
            let write = api::update_skill_body(&name, &body).await;
            if !self.valid(&ticket, true) {
                return;
            }
            let result = match write {
                Ok(()) => api::fetch_skill(&name).await,
                Err(error) => Err(error),
            };
            if !self.valid(&ticket, true) {
                return;
            }
            let files = if let Ok(skill) = &result {
                read_support_files(&name, &skill.files).await
            } else {
                Vec::new()
            };
            if !self.valid(&ticket, true) {
                return;
            }
            let mut state = self.state.write();
            let success = result.is_ok();
            if let Some(editor) = state
                .editor
                .as_mut()
                .filter(|editor| editor.request.item_id == name)
            {
                match result {
                    Ok(skill) => {
                        let draft = EditorDraft::Skill(SkillDraft {
                            body: skill.body,
                            files,
                        });
                        editor.baseline = draft.clone();
                        editor.draft = draft;
                        editor.state = EditorState::Saved;
                    }
                    Err(_) => {
                        editor.state = EditorState::Failed(
                            "Save or canonical refresh failed. Draft kept; retry is safe.".into(),
                        )
                    }
                }
            }
            state.life.finish_write(&ticket, success);
            state.sync_dirty();
            drop(state);
            if success {
                self.load_skills();
            }
        });
    }
}

async fn read_support_files(name: &str, files: &[api::SupportingFileEntry]) -> Vec<SupportFile> {
    let mut remaining = 524_288u64;
    let mut entries = Vec::new();
    for file in files {
        let content = if file.size_bytes > 262_144
            || file.size_bytes > remaining
            || !valid_support_path(&file.path)
        {
            format!(
                "{} bytes · preview unavailable (text/size limit). File remains unchanged.",
                file.size_bytes
            )
        } else {
            remaining -= file.size_bytes;
            api::fetch_skill_file(name, &file.path)
                .await
                .unwrap_or_else(|_| {
                    format!(
                        "{} bytes · could not read supporting text. File remains unchanged.",
                        file.size_bytes
                    )
                })
        };
        entries.push(SupportFile {
            path: file.path.clone(),
            content,
        });
    }
    entries
}

fn fork_target(source: &str) -> Target {
    Target::Skill(format!("fork:{source}"))
}
