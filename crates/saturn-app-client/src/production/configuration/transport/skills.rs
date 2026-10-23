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
            let Some(inventory) = state.settings.inventories.first_mut() else {
                return;
            };
            match result {
                Ok(skills) => {
                    inventory.items = skills
                        .into_iter()
                        .map(|skill| InventoryItem {
                            id: skill.name.clone(),
                            name: skill.name,
                            description: skill.description,
                            kind: "Skill".into(),
                            status: "Available".into(),
                            origin: "Shared catalog".into(),
                            agents: Vec::new(),
                            details: vec![(
                                "Scope".into(),
                                "Shared definition; changes affect all uses".into(),
                            )],
                            instructions: None,
                            files: Vec::new(),
                            editor: Some(EditorKind::Skill),
                            modification_route:
                                "Shared body editor. Supporting files remain unchanged.".into(),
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
                        files: Vec::new(),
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
                    .map(|editor| Target::Skill(editor.request.item_id.clone()));
                if let Some(target) = target {
                    self.discard(target);
                }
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
                            files: Vec::new(),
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
