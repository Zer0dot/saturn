use super::sections::{SectionGuardCommand, SectionSession, SectionTarget, SectionsInput};
use crate::models::{
    clean_rules, judgment_summary, relative_time, save_error_message, JevCutoffs, ModelsState,
    SecondLayerSettings, TierModelsState, ToolApprovalDecision, ToolApprovalRevision,
    ToolApprovalRules, ToolApprovalSettings, ToolApprovalUpdate, DECISIONS_LIMIT,
};
use crate::net::api;
use dioxus::prelude::*;
use saturn_app_client::surfaces::settings::{
    providers::FormStatus,
    tool_approval::{
        DecisionView, DecisionsView, RuleList, RuleRows, ToolApprovalData, ToolApprovalIntent,
        CHEAP_MODEL,
    },
    Category,
};

pub const TARGET: &str = "tool-approval";

#[derive(Clone, Debug, PartialEq)]
pub struct Draft {
    pub mode: String,
    pub rules: ToolApprovalRules,
    pub layer: SecondLayerSettings,
    pub cutoffs: JevCutoffs,
    // Edit intent only: None follows refreshed server state; Some("") clears.
    judge_instructions: Option<String>,
}

impl Draft {
    fn from_stored(stored: &ToolApprovalSettings) -> Self {
        Self {
            mode: stored.mode.clone(),
            rules: stored.rules.clone().unwrap_or_default(),
            layer: stored.second_layer.clone().unwrap_or_default(),
            cutoffs: stored.cutoffs(),
            judge_instructions: None,
        }
    }

    fn rebase(&mut self, previous: &Self, next: &Self) {
        fn follow<T: Clone + PartialEq>(current: &mut T, before: &T, after: &T) {
            if current == before {
                current.clone_from(after);
            }
        }
        follow(&mut self.mode, &previous.mode, &next.mode);
        follow(&mut self.rules, &previous.rules, &next.rules);
        follow(
            &mut self.layer.enabled,
            &previous.layer.enabled,
            &next.layer.enabled,
        );
        follow(
            &mut self.layer.model,
            &previous.layer.model,
            &next.layer.model,
        );
        follow(
            &mut self.cutoffs.allow_below,
            &previous.cutoffs.allow_below,
            &next.cutoffs.allow_below,
        );
        follow(
            &mut self.cutoffs.block_at,
            &previous.cutoffs.block_at,
            &next.cutoffs.block_at,
        );
    }
}

fn rules_mut(rules: &mut ToolApprovalRules, list: RuleList) -> &mut Vec<String> {
    match list {
        RuleList::Allow => &mut rules.allow,
        RuleList::AllowTools => &mut rules.allow_tools,
        RuleList::Deny => &mut rules.deny,
    }
}

/// Section state; `draft` is `Some` only while it differs from `stored`.
#[derive(Clone, Default)]
pub struct State {
    pub session: Option<SectionSession>,
    pub stored: Option<ToolApprovalSettings>,
    pub draft: Option<Draft>,
    pub jev_key: bool,
    pub loading: bool,
    pub generation: u64,
    pub load_error: Option<String>,
    pub pending: bool,
    pub save_ticket: u64,
    pub save_error: Option<String>,
    pub note: Option<String>,
    pub decisions: Option<Result<Vec<ToolApprovalDecision>, ()>>,
    pub decisions_generation: u64,
    /// Cutoffs last used with the LLM layer the other way, for a toggle back.
    pub other_cutoffs: Option<JevCutoffs>,
}

impl State {
    pub fn current(&self) -> Option<Draft> {
        let stored = self.stored.as_ref()?;
        Some(
            self.draft
                .clone()
                .unwrap_or_else(|| Draft::from_stored(stored)),
        )
    }

    /// Applies one edit intent; unreadable sections and pending saves refuse.
    pub fn edit(&mut self, intent: ToolApprovalIntent) -> bool {
        use ToolApprovalIntent::*;
        let Some(stored) = self.stored.clone() else {
            return false;
        };
        let Some(mut draft) = self.current() else {
            return false;
        };
        if self.pending {
            return false;
        }
        let rules = stored.rules.is_some();
        let layer = stored.second_layer.is_some();
        match intent {
            Mode(mode) if mode == "off" || mode == "auto" => draft.mode = mode,
            LayerEnabled(enabled) if layer => {
                if enabled != draft.layer.enabled && self.jev_key {
                    let previous = self.other_cutoffs.replace(draft.cutoffs);
                    draft.cutoffs = draft.cutoffs.after_toggle(enabled, previous);
                }
                draft.layer.enabled = enabled;
            }
            LayerModel(model) if layer => draft.layer.model = model,
            Cutoffs(cutoffs) if layer => draft.cutoffs = cutoffs.clamped(),
            JudgeInstructions(value) => {
                let Some(loaded) = stored.readable_judge_instructions() else {
                    return false;
                };
                draft.judge_instructions = (value != loaded).then_some(value);
            }
            RuleAdd(list) if rules => rules_mut(&mut draft.rules, list).push(String::new()),
            RuleEdit(list, index, value) if rules => {
                match rules_mut(&mut draft.rules, list).get_mut(index) {
                    Some(slot) => *slot = value,
                    None => return false,
                }
            }
            RuleRemove(list, index) if rules => {
                let rows = rules_mut(&mut draft.rules, list);
                if index >= rows.len() {
                    return false;
                }
                rows.remove(index);
            }
            _ => return false,
        }
        self.draft = (draft != Draft::from_stored(&stored)).then_some(draft);
        self.note = None;
        true
    }

    /// The PUT body for the current draft, or why it cannot be sent.
    pub fn update(&self) -> Result<ToolApprovalUpdate, String> {
        let stored = self.stored.as_ref().ok_or("Settings are not loaded.")?;
        let draft = self.current().ok_or("Settings are not loaded.")?;
        let cutoffs = draft.cutoffs;
        let rules = ToolApprovalRules {
            allow: clean_rules(&draft.rules.allow),
            allow_tools: clean_rules(&draft.rules.allow_tools),
            deny: clean_rules(&draft.rules.deny),
        };
        ToolApprovalUpdate::new(stored, draft.mode, rules, draft.layer, cutoffs)
            .with_judge_instructions(stored, draft.judge_instructions.as_deref())
    }

    pub fn begin_save(&mut self) -> Option<(u64, ToolApprovalUpdate)> {
        if self.pending || self.loading || self.draft.is_none() {
            return None;
        }
        match self.update() {
            Ok(update) if update.is_empty() => {
                let blocked = self
                    .draft
                    .as_ref()
                    .is_some_and(|draft| draft.judge_instructions.is_some())
                    && self
                        .stored
                        .as_ref()
                        .and_then(ToolApprovalSettings::readable_judge_instructions)
                        .is_none();
                if blocked {
                    self.save_error =
                        Some("Refresh tool approval before saving judge instructions.".into());
                } else {
                    self.discard();
                }
                None
            }
            Ok(update) => {
                self.pending = true;
                self.save_ticket += 1;
                self.save_error = None;
                self.note = None;
                Some((self.save_ticket, update))
            }
            Err(error) => {
                self.save_error = Some(error);
                None
            }
        }
    }

    pub fn finish_save(&mut self, ticket: u64, result: Result<ToolApprovalSettings, String>) {
        if !self.pending || ticket != self.save_ticket {
            return;
        }
        self.pending = false;
        match result {
            Ok(saved) => {
                let previously_readable = self
                    .stored
                    .as_ref()
                    .and_then(ToolApprovalSettings::readable_judge_instructions)
                    .is_some();
                let now_readable = saved.readable_judge_instructions().is_some();
                let retained = self
                    .draft
                    .take()
                    .and_then(|draft| draft.judge_instructions)
                    .filter(|_| !previously_readable || !now_readable);
                if let Some(text) = retained {
                    let mut draft = Draft::from_stored(&saved);
                    draft.judge_instructions = Some(text);
                    self.draft = Some(draft);
                    self.note = Some("Other settings saved. Judge instructions not saved.".into());
                } else {
                    self.note = Some("Saved.".into());
                }
                self.stored = Some(saved);
                self.other_cutoffs = None;
            }
            Err(error) => self.save_error = Some(error),
        }
    }

    pub fn discard(&mut self) -> bool {
        if self.pending {
            return false;
        }
        self.draft = None;
        self.other_cutoffs = None;
        self.save_error = None;
        true
    }

    pub fn targets(&self) -> Vec<SectionTarget> {
        if self.draft.is_none() && !self.pending && self.save_error.is_none() {
            return Vec::new();
        }
        vec![SectionTarget {
            id: TARGET.into(),
            label: "Tool approval".into(),
            dirty: self.draft.is_some(),
            pending: self.pending,
            needs_guard: false,
            error: self.save_error.clone(),
        }]
    }

    fn hydrate(&mut self, settings: ToolApprovalSettings, jev_key: bool) {
        if let (Some(draft), Some(stored)) = (self.draft.as_mut(), self.stored.as_ref()) {
            let refreshed = Draft::from_stored(&settings);
            draft.rebase(&Draft::from_stored(stored), &refreshed);
            let before = stored.readable_judge_instructions();
            let after = settings.readable_judge_instructions();
            let normalized = draft
                .judge_instructions
                .as_deref()
                .and_then(|value| crate::models::normalize_judge_instructions(value).ok());
            if normalized
                .as_deref()
                .is_some_and(|value| Some(value) == before || Some(value) == after)
            {
                draft.judge_instructions = None;
            }
            if *draft == refreshed {
                self.draft = None;
                self.other_cutoffs = None;
                self.save_error = None;
            }
        }
        self.stored = Some(settings);
        self.jev_key = jev_key;
        self.load_error = None;
    }

    pub fn reset_session(&mut self, session: Option<SectionSession>) {
        *self = Self {
            session,
            generation: self.generation + 1,
            decisions_generation: self.decisions_generation + 1,
            save_ticket: self.save_ticket + 1,
            ..Default::default()
        };
    }
}

fn unreadable_note(what: &str, error: Option<&str>) -> String {
    let error = error.unwrap_or("unknown error");
    format!(
        "{what} could not be loaded ({error}). Editing is off until they load; \
         calls that need judgment are blocked meanwhile."
    )
}

pub fn project(
    state: &State,
    models: &ModelsState,
    tiers: &TierModelsState,
    now_secs: i64,
) -> ToolApprovalData {
    let decisions = match &state.decisions {
        None => DecisionsView::Loading,
        Some(Err(())) => DecisionsView::Failed,
        Some(Ok(rows)) => DecisionsView::Ready(
            rows.iter()
                .map(|row| DecisionView {
                    id: row.id.clone(),
                    blocked: row.decision == "block",
                    tool: row.tool.clone(),
                    summary: row.summary.clone(),
                    reason: row.reason.clone(),
                    detail: format!(
                        "{} · {}",
                        row.provenance(),
                        relative_time(now_secs, row.created_at)
                    ),
                })
                .collect(),
        ),
    };
    let mut data = ToolApprovalData {
        error: state.load_error.clone(),
        jev_key: state.jev_key,
        decisions,
        ..Default::default()
    };
    let (Some(stored), Some(draft)) = (&state.stored, state.current()) else {
        return data;
    };
    let cheap = tiers.tiers.cheap.clone();
    let listed = models.dispatchable_ids().contains(&draft.layer.model);
    data.loaded = true;
    data.mode = draft.mode.clone();
    data.rules = stored.rules.as_ref().map(|_| RuleRows {
        allow: draft.rules.allow.clone(),
        allow_tools: draft.rules.allow_tools.clone(),
        deny: draft.rules.deny.clone(),
    });
    data.rules_note = stored
        .rules
        .is_none()
        .then(|| unreadable_note("Rules", stored.rules_error.as_deref()));
    data.layer_note = stored.second_layer.is_none().then(|| {
        unreadable_note(
            "Second-layer settings",
            stored.second_layer_error.as_deref(),
        )
    });
    let readable = stored.readable_judge_instructions();
    data.judge_instructions_readonly = readable.is_none();
    data.judge_instructions = draft
        .judge_instructions
        .or_else(|| readable.map(str::to_owned));
    data.judge_instructions_unreadable = stored.judge_instructions_error.is_some();
    data.layer_enabled = draft.layer.enabled;
    data.cheap_label = models.picker_label_for(&cheap).unwrap_or(cheap);
    data.pinned_missing = (draft.layer.model != CHEAP_MODEL && !listed).then(|| {
        models
            .picker_label_for(&draft.layer.model)
            .unwrap_or_else(|| draft.layer.model.clone())
    });
    data.layer_model = draft.layer.model.clone();
    data.models = models.dispatchable_grouped();
    data.cutoffs = draft.cutoffs;
    data.summary = judgment_summary(state.jev_key, &draft.layer).map(str::to_string);
    data.unroutable = stored.second_layer_unroutable.clone();
    data.status = FormStatus {
        pending: state.pending || state.loading,
        dirty: state.draft.is_some(),
        error: state.save_error.clone(),
        note: state.note.clone(),
    };
    data
}

#[derive(Clone, Copy)]
struct Context {
    state: Signal<State>,
    input: Signal<SectionsInput>,
}

impl Context {
    fn live(&self) -> bool {
        let input = self.input.peek();
        self.state
            .peek()
            .session
            .as_ref()
            .is_some_and(|session| input.accepts(session))
    }
    fn accepts(&self, expected: &SectionSession) -> bool {
        self.state.peek().session.as_ref() == Some(expected) && self.input.peek().accepts(expected)
    }
    fn load(self) {
        if !self.live() || self.state.peek().loading || self.state.peek().pending {
            return;
        }
        let Some(expected) = self.state.peek().session.clone() else {
            return;
        };
        let mut state = self.state;
        let generation = {
            let mut state = state.write();
            state.loading = true;
            state.generation += 1;
            state.generation
        };
        spawn(async move {
            let settings = api::fetch_tool_approval().await;
            let keys = api::fetch_provider_keys().await;
            if !self.accepts(&expected) || self.state.peek().generation != generation {
                return;
            }
            let mut state = self.state;
            let mut state = state.write();
            state.loading = false;
            match (settings, keys) {
                (Ok(settings), Ok(keys)) => {
                    state.hydrate(settings, keys.jev);
                }
                _ => {
                    state.load_error = Some(
                        "Could not load tool approval settings. Existing drafts are retained; refresh to retry."
                            .into(),
                    )
                }
            }
        });
    }
    fn load_decisions(self) {
        if !self.live() {
            return;
        }
        let Some(expected) = self.state.peek().session.clone() else {
            return;
        };
        let mut state = self.state;
        let generation = {
            let mut state = state.write();
            state.decisions_generation += 1;
            state.decisions_generation
        };
        spawn(async move {
            let result = api::fetch_tool_approval_decisions(DECISIONS_LIMIT).await;
            if !self.accepts(&expected) || self.state.peek().decisions_generation != generation {
                return;
            }
            let mut state = self.state;
            state.write().decisions = Some(result.map_err(|_| ()));
        });
    }
    fn save(self) {
        if !self.live() {
            return;
        }
        let Some(expected) = self.state.peek().session.clone() else {
            return;
        };
        let mut state = self.state;
        let Some((ticket, update)) = state.write().begin_save() else {
            return;
        };
        spawn(async move {
            let result = api::save_tool_approval(&update)
                .await
                .map_err(|e| save_error_message(&e));
            if !self.accepts(&expected) {
                return;
            }
            let mut state = self.state;
            state.write().finish_save(ticket, result);
            self.load_decisions();
        });
    }
    fn intent(self, intent: ToolApprovalIntent) {
        if !self.live() {
            return;
        }
        use ToolApprovalIntent::*;
        match intent {
            Reload => {
                self.load();
                self.load_decisions();
            }
            RefreshDecisions => self.load_decisions(),
            Save => self.save(),
            Discard => {
                let mut state = self.state;
                state.write().discard();
            }
            OpenProviders => {}
            edit => {
                let mut state = self.state;
                state.write().edit(edit);
            }
        }
    }
}

pub(super) struct ToolApprovalOutput {
    pub data: ToolApprovalData,
    pub on_intent: Callback<ToolApprovalIntent>,
    pub targets: Vec<SectionTarget>,
    pub read_targets: Callback<(), Vec<SectionTarget>>,
    pub on_guard: Callback<SectionGuardCommand, bool>,
}

pub(super) fn use_tool_approval(input: SectionsInput) -> ToolApprovalOutput {
    let mut latest = use_signal(|| input.clone());
    if *latest.peek() != input {
        latest.set(input.clone());
    }
    let state = use_signal(State::default);
    let context = Context {
        state,
        input: latest,
    };
    let models = use_context::<Signal<ModelsState>>();
    let tiers = use_context::<Signal<TierModelsState>>();
    let revision = use_context::<Signal<ToolApprovalRevision>>();
    use_effect(use_reactive(
        (&input.session, &input.active),
        move |(session, active)| {
            if state.peek().session != session {
                let mut state = state;
                state.write().reset_session(session);
            }
            if active == Some(Category::ToolApproval) {
                context.load();
                context.load_decisions();
            }
        },
    ));
    use_effect(move || {
        let _ = revision.read().0;
        if latest.peek().active == Some(Category::ToolApproval) {
            context.load_decisions();
        }
    });
    let active = input.active == Some(Category::ToolApproval);
    let data = if active && context.live() {
        let current = state.read();
        let now = if matches!(current.decisions, Some(Ok(_))) {
            (js_sys::Date::now() / 1000.0) as i64
        } else {
            0
        };
        project(&current, &models.read(), &tiers.read(), now)
    } else {
        ToolApprovalData::default()
    };
    let targets = if state.peek().session == input.session {
        state.read().targets()
    } else {
        Vec::new()
    };
    ToolApprovalOutput {
        data,
        on_intent: use_callback(move |intent| context.intent(intent)),
        targets,
        read_targets: use_callback(move |_| {
            if context.live() {
                state.peek().targets()
            } else {
                Vec::new()
            }
        }),
        on_guard: use_callback(move |command: SectionGuardCommand| {
            if !context.live() {
                return false;
            }
            match command {
                SectionGuardCommand::Discard(id) if id == TARGET => {
                    let mut state = state;
                    let discarded = state.write().discard();
                    discarded
                }
                _ => false,
            }
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::ModelEntry;

    fn stored(json: &str) -> ToolApprovalSettings {
        serde_json::from_str(json).unwrap()
    }

    const READABLE: &str = r#"{"mode":"auto","rules":{"allow":["git status"],"allow_tools":[],"deny":["rm -rf"]},"second_layer":{"enabled":true,"model":"cheap"},"jev_allow_below":0.2}"#;

    fn loaded(json: &str) -> State {
        State {
            stored: Some(stored(json)),
            jev_key: true,
            ..Default::default()
        }
    }

    fn models() -> ModelsState {
        let entry: ModelEntry = serde_json::from_value(serde_json::json!({
            "id": "haiku", "genai_name": "haiku", "provider": "anthropic",
            "label": "Haiku", "group": "Anthropic", "dispatchable": true,
        }))
        .unwrap();
        ModelsState {
            models: vec![entry],
            loaded: true,
        }
    }

    fn tiers() -> TierModelsState {
        let mut tiers = TierModelsState::default();
        tiers.tiers.cheap = "haiku".into();
        tiers
    }

    #[test]
    fn judge_instructions_refresh_preserves_concurrent_server_value_on_unrelated_save() {
        let mut state = loaded(r#"{"mode":"auto","judge_instructions":"original"}"#);
        assert!(state.edit(ToolApprovalIntent::Mode("off".into())));
        state.hydrate(
            stored(r#"{"mode":"auto","judge_instructions":"changed elsewhere"}"#),
            false,
        );
        let view = project(&state, &models(), &tiers(), 0);
        assert_eq!(
            view.judge_instructions.as_deref(),
            Some("changed elsewhere")
        );
        let (_, update) = state.begin_save().unwrap();
        assert_eq!(
            serde_json::to_value(update).unwrap(),
            serde_json::json!({"mode":"off"})
        );
    }

    #[test]
    fn judge_instructions_failed_save_keeps_draft_and_success_hydrates_clear() {
        let mut state = loaded(r#"{"mode":"auto","judge_instructions":"original"}"#);
        assert!(state.edit(ToolApprovalIntent::JudgeInstructions(" \t\r\n".into())));
        let (ticket, update) = state.begin_save().unwrap();
        assert_eq!(
            serde_json::to_value(update).unwrap(),
            serde_json::json!({"judge_instructions":""})
        );
        state.finish_save(ticket, Err("read failed".into()));
        assert_eq!(
            project(&state, &models(), &tiers(), 0)
                .judge_instructions
                .as_deref(),
            Some(" \t\r\n")
        );
        let (ticket, _) = state.begin_save().unwrap();
        state.finish_save(
            ticket,
            Ok(stored(r#"{"mode":"auto","judge_instructions":""}"#)),
        );
        assert_eq!(
            project(&state, &models(), &tiers(), 0)
                .judge_instructions
                .as_deref(),
            Some("")
        );
        assert!(state.targets().is_empty());
    }

    #[test]
    fn judge_instructions_unreadable_disables_only_the_field_and_can_reload() {
        let mut state = loaded(
            r#"{"mode":"auto","judge_instructions":null,"judge_instructions_error":"unreadable"}"#,
        );
        assert!(!state.edit(ToolApprovalIntent::JudgeInstructions("replacement".into())));
        let view = project(&state, &models(), &tiers(), 0);
        assert!(view.judge_instructions_unreadable);
        assert!(view.judge_instructions.is_none());
        assert!(state.edit(ToolApprovalIntent::Mode("off".into())));
        state.hydrate(
            stored(r#"{"mode":"auto","judge_instructions":"restored"}"#),
            false,
        );
        let view = project(&state, &models(), &tiers(), 0);
        assert!(!view.judge_instructions_unreadable);
        assert_eq!(view.judge_instructions.as_deref(), Some("restored"));
        assert_eq!(
            serde_json::to_value(state.update().unwrap()).unwrap(),
            serde_json::json!({"mode":"off"})
        );
    }

    #[test]
    fn unreadable_refresh_and_unrelated_save_keep_a_dirty_instructions_draft() {
        let mut state = loaded(
            r#"{"mode":"auto","judge_instructions":"original","rules":{"allow":["echo"]},"second_layer":{"enabled":true,"model":"cheap"}}"#,
        );
        let unreadable = r#"{"mode":"off","judge_instructions":null,"judge_instructions_error":"unreadable","rules":{"deny":["echo"]},"second_layer":{"enabled":false,"model":"cheap"},"jev_allow_below":0.1,"jev_block_at":0.4}"#;
        assert!(state.edit(ToolApprovalIntent::JudgeInstructions(
            "unsaved guidance".into()
        )));
        state.hydrate(stored(unreadable), false);
        let view = project(&state, &models(), &tiers(), 0);
        assert_eq!(view.judge_instructions.as_deref(), Some("unsaved guidance"));
        assert!(view.judge_instructions_readonly);
        assert!(state.targets()[0].blocks_close());
        assert!(state.update().unwrap().is_empty());
        assert!(state.begin_save().is_none());
        assert!(!state.pending);

        assert!(state.edit(ToolApprovalIntent::Mode("auto".into())));
        let (ticket, update) = state.begin_save().unwrap();
        assert_eq!(
            serde_json::to_value(update).unwrap(),
            serde_json::json!({"mode":"auto"})
        );
        state.finish_save(ticket, Ok(stored(&unreadable.replace("off", "auto"))));
        assert!(state.targets()[0].blocks_close());
        let view = project(&state, &models(), &tiers(), 0);
        assert_eq!(view.judge_instructions.as_deref(), Some("unsaved guidance"));
        assert!(view.judge_instructions_readonly);

        state.hydrate(
            stored(r#"{"mode":"off","judge_instructions":"original","rules":{"deny":["printf"]},"second_layer":{"enabled":true,"model":"llm2"},"jev_allow_below":0.2,"jev_block_at":0.6}"#),
            false,
        );
        let view = project(&state, &models(), &tiers(), 0);
        assert_eq!(view.judge_instructions.as_deref(), Some("unsaved guidance"));
        assert!(!view.judge_instructions_readonly);
        let (ticket, update) = state.begin_save().unwrap();
        assert_eq!(
            serde_json::to_value(update).unwrap(),
            serde_json::json!({"judge_instructions":"unsaved guidance"})
        );
        state.finish_save(
            ticket,
            Ok(stored(
                r#"{"mode":"auto","judge_instructions":"unsaved guidance"}"#,
            )),
        );
        assert!(state.targets().is_empty());
    }

    #[test]
    fn edits_track_dirty_and_reverting_drops_the_draft() {
        let mut state = loaded(READABLE);
        assert!(state.targets().is_empty());
        assert!(state.edit(ToolApprovalIntent::RuleAdd(RuleList::Deny)));
        assert!(state.edit(ToolApprovalIntent::RuleEdit(
            RuleList::Deny,
            1,
            "sudo".into()
        )));
        assert!(state.targets()[0].blocks_close());
        assert!(state.edit(ToolApprovalIntent::RuleRemove(RuleList::Deny, 1)));
        assert!(state.draft.is_none());
        assert!(state.targets().is_empty());
        assert!(!state.edit(ToolApprovalIntent::Mode("sometimes".into())));
    }

    #[test]
    fn save_sends_only_edited_sections_with_cleaned_rules() {
        let mut state = loaded(READABLE);
        state.edit(ToolApprovalIntent::Mode("off".into()));
        state.edit(ToolApprovalIntent::RuleAdd(RuleList::Allow));
        state.edit(ToolApprovalIntent::RuleEdit(
            RuleList::Allow,
            1,
            "  make test ".into(),
        ));
        state.edit(ToolApprovalIntent::RuleAdd(RuleList::Allow));
        let (ticket, update) = state.begin_save().unwrap();
        assert_eq!(
            serde_json::to_value(&update).unwrap(),
            serde_json::json!({"mode":"off","rules":{"allow":["git status","make test"],"allow_tools":[],"deny":["rm -rf"]}})
        );
        assert!(state.targets()[0].pending && !state.targets()[0].can_discard());
        assert!(state.begin_save().is_none());
        assert!(!state.edit(ToolApprovalIntent::Mode("auto".into())));
        state.finish_save(ticket, Err("Native mode requires approval: x".into()));
        let target = &state.targets()[0];
        assert!(target.dirty && !target.pending);
        assert_eq!(
            target.error.as_deref(),
            Some("Native mode requires approval: x")
        );
        assert_eq!(state.current().unwrap().mode, "off");
    }

    #[test]
    fn stale_save_ticket_cannot_settle_a_newer_save() {
        let mut state = loaded(READABLE);
        state.edit(ToolApprovalIntent::Mode("off".into()));
        let (old, _) = state.begin_save().unwrap();
        state.finish_save(old, Err("x".into()));
        let (new, _) = state.begin_save().unwrap();
        state.finish_save(old, Ok(stored(READABLE)));
        assert!(state.pending);
        state.finish_save(new, Ok(stored(&READABLE.replace("auto", "off"))));
        assert!(!state.pending && state.draft.is_none());
        assert_eq!(state.note.as_deref(), Some("Saved."));
        assert_eq!(state.stored.unwrap().mode, "off");
    }

    fn cutoffs(allow_below: f64, block_at: f64) -> ToolApprovalIntent {
        ToolApprovalIntent::Cutoffs(JevCutoffs {
            allow_below,
            block_at,
        })
    }

    #[test]
    fn cutoff_edits_are_clamped_and_reach_the_apply_payload() {
        let mut state = loaded(READABLE);
        assert!(state.edit(cutoffs(0.95, 0.4)));
        let (_, update) = state.begin_save().unwrap();
        assert_eq!(
            (update.jev_allow_below, update.jev_block_at),
            (Some(0.4), Some(0.4))
        );
        let mut state = loaded(READABLE);
        state.edit(cutoffs(0.3, 0.75));
        assert!(state.targets()[0].dirty);
        let (_, update) = state.begin_save().unwrap();
        let body = serde_json::to_value(&update).unwrap();
        assert_eq!(
            body,
            serde_json::json!({"mode":"auto","jev_allow_below":0.3,"jev_block_at":0.75})
        );
        let mut state = loaded(READABLE);
        state.edit(cutoffs(0.3, 0.75));
        state.edit(cutoffs(0.2, 0.9));
        assert!(state.draft.is_none(), "back to stored is clean");
    }

    #[test]
    fn toggling_the_layer_moves_a_default_block_cutoff_with_it() {
        let mut state = loaded(&READABLE.replace("0.2}", "0.2,\"jev_block_at\":0.9}"));
        state.edit(ToolApprovalIntent::LayerEnabled(false));
        let (ticket, update) = state.begin_save().unwrap();
        assert_eq!(update.jev_block_at, Some(0.5));
        state.finish_save(ticket, Err("x".into()));
        let data = project(&state, &models(), &tiers(), 0);
        assert_eq!(data.cutoffs, JevCutoffs::defaults(false));
        assert!(state.edit(ToolApprovalIntent::LayerEnabled(true)));
        assert!(
            state.draft.is_none(),
            "toggling back restores stored cutoffs"
        );
        let custom = READABLE.replace("0.2}", "0.2,\"jev_block_at\":0.8}");
        let mut state = loaded(&custom);
        state.edit(ToolApprovalIntent::LayerEnabled(false));
        assert_eq!(state.begin_save().unwrap().1.jev_block_at, None);
    }

    #[test]
    fn discard_forgets_cutoffs_remembered_from_a_toggle() {
        let mut state = loaded(&READABLE.replace("0.2}", "0.2,\"jev_block_at\":0.9}"));
        state.edit(cutoffs(0.4, 0.9));
        state.edit(ToolApprovalIntent::LayerEnabled(false));
        assert!(state.discard());
        state.edit(ToolApprovalIntent::LayerEnabled(false));
        assert_eq!(
            state.current().unwrap().cutoffs,
            JevCutoffs::defaults(false)
        );
        let (_, update) = state.begin_save().unwrap();
        assert_eq!(
            (update.jev_allow_below, update.jev_block_at),
            (None, Some(0.5))
        );
    }

    #[test]
    fn without_a_jev_key_toggling_the_layer_leaves_cutoffs_alone() {
        let mut state = loaded(&READABLE.replace("0.2}", "0.2,\"jev_block_at\":0.9}"));
        state.jev_key = false;
        state.edit(ToolApprovalIntent::LayerEnabled(false));
        let (_, update) = state.begin_save().unwrap();
        assert_eq!(
            serde_json::to_value(&update).unwrap(),
            serde_json::json!({"mode":"auto","second_layer":{"enabled":false,"model":"cheap"}})
        );
    }

    #[test]
    fn an_untouched_stored_cutoff_is_never_rewritten() {
        let mut state = loaded(&READABLE.replace("0.2}", "0.333,\"jev_block_at\":0.9}"));
        state.edit(ToolApprovalIntent::Mode("off".into()));
        let (_, update) = state.begin_save().unwrap();
        assert_eq!(
            serde_json::to_value(&update).unwrap(),
            serde_json::json!({"mode":"off"})
        );
    }

    #[test]
    fn an_allow_cutoff_above_the_solo_block_saves_with_the_layer_off() {
        let mut state = loaded(&READABLE.replace("0.2}", "0.7,\"jev_block_at\":0.9}"));
        state.edit(ToolApprovalIntent::LayerEnabled(false));
        let (_, update) = state.begin_save().expect("saves");
        assert_eq!(update.jev_block_at, Some(0.5));
        assert_eq!(update.jev_allow_below, Some(0.5));
    }

    #[test]
    fn unreadable_sections_refuse_edits_and_are_never_sent() {
        let mut state = loaded(
            r#"{"mode":"auto","rules":null,"second_layer":null,"jev_allow_below":0,"rules_error":"bad rules","second_layer_error":"bad layer"}"#,
        );
        assert!(!state.edit(ToolApprovalIntent::RuleAdd(RuleList::Allow)));
        assert!(!state.edit(ToolApprovalIntent::LayerEnabled(false)));
        assert!(!state.edit(cutoffs(0.3, 0.9)));
        assert!(state.edit(ToolApprovalIntent::Mode("off".into())));
        let (_, update) = state.begin_save().unwrap();
        assert_eq!(
            serde_json::to_value(&update).unwrap(),
            serde_json::json!({"mode":"off"})
        );
        let data = project(&state, &models(), &tiers(), 0);
        assert!(data.rules.is_none());
        assert!(data.rules_note.unwrap().contains("bad rules"));
        assert!(data.layer_note.unwrap().contains("bad layer"));
    }

    #[test]
    fn projection_covers_jev_key_cheap_tier_unroutable_pin_and_decisions() {
        let mut state = loaded(
            r#"{"mode":"auto","second_layer":{"enabled":true,"model":"openai::gone"},"second_layer_unroutable":"gone"}"#,
        );
        state.jev_key = false;
        state.decisions = Some(Ok(serde_json::from_str(
            r#"[{"id":"d","agent_id":"a","tool":"bash","summary":"s","decision":"block","reason":"r","source":"classifier","stage":"jev","jev_p":0.834,"created_at":100}]"#,
        )
        .unwrap()));
        let data = project(&state, &models(), &tiers(), 400);
        assert!(data.loaded && !data.jev_key);
        assert_eq!(data.cheap_label, "Haiku");
        assert_eq!(data.pinned_missing.as_deref(), Some("openai::gone"));
        assert_eq!(data.unroutable.as_deref(), Some("gone"));
        assert_eq!(data.cutoffs, JevCutoffs::defaults(true));
        assert!(data.summary.unwrap().contains("No Jev key"));
        assert_eq!(data.models[0].1[0].0, "haiku");
        let DecisionsView::Ready(rows) = data.decisions else {
            panic!("decisions should be ready");
        };
        assert!(rows[0].blocked);
        assert_eq!(rows[0].detail, "jev · p=0.83 · 5m ago");
        state.jev_key = true;
        state.edit(ToolApprovalIntent::LayerEnabled(false));
        let data = project(&state, &models(), &tiers(), 0);
        assert!(data.summary.unwrap().contains("Jev alone"));
        assert!(data.status.dirty);
    }

    fn render(data: ToolApprovalData) -> String {
        use saturn_app_client::surfaces::settings::tool_approval::ToolApprovalView;
        let mut dom = VirtualDom::new_with_props(
            |data: ToolApprovalData| rsx! { ToolApprovalView { data, on_intent: |_| {} } },
            data,
        );
        dom.rebuild_in_place();
        dioxus_ssr::render(&dom)
    }

    #[test]
    fn staged_rule_edits_survive_collapsing_and_reopening_rules() {
        use saturn_app_client::surfaces::settings::tool_approval::section;
        let mut state = loaded(READABLE);
        state.edit(ToolApprovalIntent::RuleAdd(RuleList::Deny));
        state.edit(ToolApprovalIntent::RuleEdit(
            RuleList::Deny,
            1,
            "sudo".into(),
        ));
        for open in [true, false, true] {
            saturn_app_client::ui::store_open(section::RULES, open);
            let html = render(project(&state, &models(), &tiers(), 0));
            let at = html.find("id=\"settings-tool-approval-rules\"").unwrap();
            let tag =
                &html[html[..at].rfind("<details").unwrap()..at + html[at..].find('>').unwrap()];
            assert_eq!(tag.contains("open=true"), open);
            assert!(html.contains("value=\"sudo\""));
            assert!(html.contains("1 allow · 0 MCP tools · 2 deny"));
        }
        assert!(state.targets()[0].dirty);
    }

    #[test]
    fn the_view_exposes_both_cutoffs_and_hides_allow_with_the_layer_off() {
        let mut state = loaded(READABLE);
        state.jev_key = true;
        state.edit(cutoffs(0.3, 0.75));
        let html = render(project(&state, &models(), &tiers(), 0));
        assert!(html.contains("id=\"jev-allow-below\""));
        assert!(html.contains("id=\"jev-block-at\""));
        assert!(html.contains("Allow below 0.3"));
        assert!(html.contains("Block at 0.75 or above"));
        assert!(html.contains("Reset to defaults"));
        let toggle = |html: &str| -> bool {
            let (_, attributes) = html
                .split_once("id=\"tool-approval-second-layer\"")
                .unwrap();
            attributes
                .split_once('>')
                .unwrap()
                .0
                .contains("checked=true")
        };
        assert!(toggle(&html));
        assert!(!html.contains("id=\"jev-llm-toggle\""));
        state.edit(ToolApprovalIntent::LayerEnabled(false));
        let html = render(project(&state, &models(), &tiers(), 0));
        assert!(!html.contains("jev-allow-below"));
        assert!(!html.contains("jev-allow-range"));
        assert!(html.contains("id=\"jev-block-at\""));
        assert!(!toggle(&html));
    }

    #[test]
    fn cold_and_failed_loads_render_no_editor() {
        let state = State {
            load_error: Some("Could not load".into()),
            decisions: Some(Err(())),
            ..Default::default()
        };
        let data = project(&state, &models(), &tiers(), 0);
        assert!(!data.loaded);
        assert_eq!(data.error.as_deref(), Some("Could not load"));
        assert_eq!(data.decisions, DecisionsView::Failed);
    }
}
