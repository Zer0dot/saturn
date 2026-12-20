use super::*;

impl Controller {
    pub(super) fn live(&self) -> bool {
        self.input
            .session
            .as_ref()
            .is_some_and(|session| self.input.accepts(session))
            && self
                .state
                .try_peek()
                .is_ok_and(|state| state.session == self.input.session)
    }

    fn begin(&mut self, id: &str) -> bool {
        if !self.live() || self.state.peek().pending.contains(id) {
            return false;
        }
        let mut state = self.state.write();
        // A poll admitted before this write cannot overwrite its canonical ACK.
        if scout_setting(id) {
            state.scout_generation += 1;
            state.scout_loading = false;
        }
        if matches!(id, CAP | PAUSE) {
            state.generation += 1;
            state.loading = false;
        }
        state.pending.insert(id.into());
        state.errors.remove(id);
        state.notice = None;
        true
    }

    fn finish(&mut self, id: &str, result: Result<(), String>) {
        if !self.live() {
            return;
        }
        let mut state = self.state.write();
        state.pending.remove(id);
        match result {
            Ok(()) => state.notice = Some("Saved".into()),
            Err(error) => {
                state.errors.insert(id.into(), error);
            }
        }
    }

    pub(super) fn load(mut self) {
        self.clone().load_scouts();
        if !self.live()
            || self.state.peek().loading
            || self
                .state
                .peek()
                .pending
                .iter()
                .any(|id| matches!(id.as_str(), CAP | PAUSE))
        {
            return;
        }
        let generation = {
            let mut state = self.state.write();
            state.loading = true;
            state.generation += 1;
            state.generation
        };
        spawn(async move {
            if !self.live() {
                return;
            }
            let (cap, status, stats) = futures_util::future::join3(
                api::fetch_dispatcher_cap(),
                api::fetch_dispatcher_status(),
                api::fetch_canvas_rtk_savings(),
            )
            .await;
            if !self.live() || self.state.peek().generation != generation {
                return;
            }
            let targets = self.state.peek().targets();
            let dirty = |id| targets.iter().any(|t| t.id == id && t.dirty);
            let mut state = self.state.write();
            state.loading = false;
            if !state.pending.contains(CAP) {
                match cap {
                    Ok(cap) => {
                        if !dirty(CAP) {
                            state.cap_input = cap.value.to_string();
                        }
                        state.cap = Some(cap);
                        state.errors.remove(CAP);
                        state.unknown.remove(CAP);
                    }
                    Err(error) => {
                        state.errors.insert(CAP.into(), error);
                    }
                }
            }
            state.stats = stats.ok();
            if !state.pending.contains(PAUSE) {
                if let Ok(status) = status {
                    state.errors.remove(PAUSE);
                    state.unknown.remove(PAUSE);
                    *self.dispatcher.write() = DispatcherState {
                        paused: status.paused,
                        paused_since: status.paused_since,
                    };
                } else {
                    state.errors.insert(
                        PAUSE.into(),
                        "Dispatcher status unavailable. Refresh runtime to retry.".into(),
                    );
                    state.unknown.insert(PAUSE.into());
                }
            }
        });
    }

    pub(super) fn load_scouts(mut self) {
        if !self.live()
            || self.state.peek().scout_loading
            || self.state.peek().pending.iter().any(|id| scout_setting(id))
        {
            return;
        }
        let generation = {
            let mut state = self.state.write();
            state.scout_loading = true;
            state.scout_generation += 1;
            state.scout_generation
        };
        spawn(async move {
            if !self.live() {
                return;
            }
            let scouts = api::fetch_scout_settings().await;
            if !self.live() || self.state.peek().scout_generation != generation {
                return;
            }
            let mut state = self.state.write();
            let targets = state.targets();
            let dirty = |id| targets.iter().any(|t| t.id == id && t.dirty);
            state.scout_loading = false;
            match scouts {
                Ok(settings) => {
                    state.scout_error = None;
                    let intervals = settings.intervals;
                    state.scout_models = Scouts {
                        skill: settings.skill_scout_model,
                        tool: settings.tool_scout_model,
                        approval: settings.approval_scout_model,
                    };
                    for kind in Scout::ALL {
                        let id = model_id(kind);
                        if !dirty(id) {
                            state.model_inputs[kind] = state.scout_models[kind].clone();
                            state.errors.remove(id);
                        }
                        state.unknown.remove(id);
                    }
                    if !dirty(SKILL) {
                        state.skill_input = intervals.skill_turns.to_string();
                    }
                    if !dirty(TOOL) {
                        state.tool_input = intervals.tool_turns.to_string();
                    }
                    state.scouts = Some(intervals);
                    for id in [SKILL, TOOL] {
                        state.unknown.remove(id);
                        if !dirty(id) {
                            state.errors.remove(id);
                        }
                    }
                }
                Err(error) => {
                    state.scout_error = Some(error);
                }
            }
        });
    }

    pub(super) fn save_scout_model(mut self, kind: Scout) {
        let id = model_id(kind);
        if self.state.peek().scouts.is_none() || !self.begin(id) {
            return;
        }
        let value = self.state.peek().model_inputs[kind].clone();
        spawn(async move {
            if !self.live() {
                return;
            }
            let result = api::set_scout_model(kind.slug(), value.as_deref()).await;
            if !self.live() {
                return;
            }
            if result.is_ok() {
                self.state.write().scout_models[kind] = value;
            } else {
                self.state.write().unknown.insert(id.into());
            }
            self.finish(id, result);
        });
    }

    pub(super) fn save_name(mut self) {
        let value = self.state.peek().name.trim().to_string();
        if value.is_empty() || value.chars().count() > 64 {
            self.state.write().errors.insert(
                NAME.into(),
                "Use a display name between 1 and 64 characters.".into(),
            );
            return;
        }
        if value == self.state.peek().saved_name {
            return;
        }
        if !self.begin(NAME) {
            return;
        }
        spawn(async move {
            if !self.live() {
                return;
            }
            let result = api::set_display_name(&value).await;
            if !self.live() {
                return;
            }
            match result {
                Ok(user) => {
                    self.state.write().saved_name = user.display_name.clone();
                    self.state.write().name = user.display_name.clone();
                    self.users
                        .write()
                        .users
                        .insert(user.id.clone(), user.clone());
                    self.user.write().apply_rename(user);
                    self.finish(NAME, Ok(()));
                }
                Err(error) => self.finish(NAME, Err(rename_error(error))),
            }
        });
    }

    pub(super) fn save_scout(mut self, skill: bool) {
        let (id, kind, input) = if skill {
            (SKILL, "skill", self.state.peek().skill_input.clone())
        } else {
            (TOOL, "tool", self.state.peek().tool_input.clone())
        };
        let Ok(turns) = input.trim().parse::<u32>() else {
            self.state.write().errors.insert(
                id.into(),
                "Enter a nonnegative whole number of turns.".into(),
            );
            return;
        };
        if !self.begin(id) {
            return;
        }
        spawn(async move {
            if !self.live() {
                return;
            }
            let result = api::set_scout_interval(kind, turns).await;
            if !self.live() {
                return;
            }
            if result.is_ok() {
                let mut state = self.state.write();
                if let Some(scouts) = state.scouts.as_mut() {
                    if skill {
                        scouts.skill_turns = turns;
                        state.skill_input = turns.to_string();
                    } else {
                        scouts.tool_turns = turns;
                        state.tool_input = turns.to_string();
                    }
                }
            } else {
                self.state.write().unknown.insert(id.into());
            }
            self.finish(id, result);
        });
    }

    pub(super) fn save_cap(mut self, reset: bool) {
        let value = self
            .state
            .peek()
            .cap_input
            .trim()
            .parse::<u32>()
            .ok()
            .filter(|value| *value > 0);
        if !reset && value.is_none() {
            self.state
                .write()
                .errors
                .insert(CAP.into(), "Cap must be an integer of at least 1.".into());
            return;
        }
        if !self.begin(CAP) {
            return;
        }
        spawn(async move {
            if !self.live() {
                return;
            }
            let result = if reset {
                api::clear_dispatcher_cap().await
            } else {
                api::set_dispatcher_cap(value.unwrap()).await
            };
            if !self.live() {
                return;
            }
            let canonical = api::fetch_dispatcher_cap().await;
            if !self.live() {
                return;
            }
            match canonical {
                Ok(cap) => {
                    let mut state = self.state.write();
                    if result.is_ok() {
                        state.cap_input = cap.value.to_string();
                    }
                    state.cap = Some(cap);
                    state.unknown.remove(CAP);
                }
                Err(error) => {
                    self.state.write().unknown.insert(CAP.into());
                    self.finish(
                        CAP,
                        Err(format!(
                            "Could not refresh concurrency cap: {error}. Reload before retrying."
                        )),
                    );
                    return;
                }
            }
            self.finish(CAP, result);
        });
    }

    pub(super) fn toggle_dispatcher(mut self) {
        let paused = self.dispatcher.peek().paused;
        if !self.begin(PAUSE) {
            return;
        }
        spawn(async move {
            if !self.live() {
                return;
            }
            let result = if paused {
                api::resume_dispatcher().await
            } else {
                api::pause_dispatcher().await.map(|_| ())
            };
            if !self.live() {
                return;
            }
            let status = api::fetch_dispatcher_status().await;
            if !self.live() {
                return;
            }
            if let Ok(status) = status {
                *self.dispatcher.write() = DispatcherState {
                    paused: status.paused,
                    paused_since: status.paused_since,
                };
                self.state.write().unknown.remove(PAUSE);
                self.finish(PAUSE, result);
            } else {
                self.state.write().unknown.insert(PAUSE.into());
                self.finish(PAUSE, Err("Dispatcher state could not be refreshed. Retry refresh before toggling again.".into()));
            }
        });
    }

    pub(super) fn import(mut self, file: web_sys::File) {
        if !self.begin(IMPORT) {
            return;
        }
        spawn(async move {
            if !self.live() {
                return;
            }
            let result = api::import_canvas(&file).await;
            if !self.live() {
                return;
            }
            match result {
                Ok(()) => {
                    self.state.write().notice =
                        Some("Import staged — Saturn is restarting.".into());
                    gloo_timers::future::TimeoutFuture::new(4_000).await;
                    if self.live() {
                        if let Some(window) = web_sys::window() {
                            let _ = window.location().reload();
                        }
                    }
                }
                Err(error) => self.finish(IMPORT, Err(error)),
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dispatch_boundary_rejects_revoked_session_and_duplicate_target() {
        fn root() -> Element {
            let mut enabled = use_signal(|| true);
            let session = SectionSession {
                user_id: "user-a".into(),
                epoch: 1,
            };
            let state = use_signal(|| State {
                session: Some(session.clone()),
                ..Default::default()
            });
            let mut controller = Controller {
                input: SectionsInput {
                    session: Some(session),
                    active: Some(Category::Runtime),
                    is_current: Callback::new(move |_| *enabled.peek()),
                },
                state,
                on_sign_out: EventHandler::default(),
                signing_out: false,
                user: use_signal(CurrentUserState::default),
                users: use_signal(UsersState::default),
                dispatcher: use_signal(DispatcherState::default),
            };
            assert!(controller.begin(CAP));
            assert!(!controller.begin(CAP));
            controller.finish(CAP, Ok(()));
            enabled.set(false);
            assert!(!controller.begin(NAME));
            assert!(state.peek().pending.is_empty());
            rsx! {}
        }
        VirtualDom::new(root).rebuild_in_place();
    }
}
